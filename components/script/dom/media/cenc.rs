/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! ISO/IEC 23001-7 Common Encryption (`cenc` scheme, AES-128-CTR) depackager for fragmented
//! MP4 byte streams appended through Media Source Extensions.
//!
//! Initialization segments: `encv`/`enca` sample entries are rewritten to their original
//! format (from `frma`) and the protection boxes (`sinf`, `pssh`) are renamed to `free`, so
//! the downstream GStreamer demuxer sees a clear stream. The `pssh` boxes are returned as the
//! `cenc` initialization data for the `encrypted` event.
//!
//! Media segments: per-sample IVs and subsample maps are read from `senc`, sample byte ranges
//! from `tfhd`/`trun`, and each protected sample is decrypted in place with the key for the
//! track's default KID (from `tenc`). Box sizes never change, so all offsets stay valid.
//!
//! Hardened against untrusted/malformed ISO-BMFF inputs: all box size additions, 64-bit sizes,
//! signed `trun` data offsets, sample counts, and slice accesses are checked and bounded.
//!
//! Known limitations: only the `cenc` scheme (no `cbcs`/`cens`/`cbc1` pattern encryption),
//! `seig` sample-group key rotation is ignored, and each `moof` must be appended together with
//! its `mdat`.

use std::collections::HashMap;

use super::clearkey::decrypt_cenc_sample;

/// Maximum number of ISO-BMFF sibling boxes parsed at any single level.
const MAX_BOXES_PER_LEVEL: usize = 65_536;
/// Maximum number of samples accepted in a single `trun` box.
const MAX_TRUN_SAMPLES: usize = 1_000_000;

/// Protection parameters of one encrypted track, taken from its `tenc` box.
#[derive(Clone, Debug)]
pub(crate) struct TrackProtection {
    pub(crate) default_kid: [u8; 16],
    pub(crate) default_is_protected: bool,
    pub(crate) per_sample_iv_size: u8,
    pub(crate) constant_iv: Option<Vec<u8>>,
}

/// Encryption state of one `SourceBuffer` byte stream (per track ID).
#[derive(Debug, Default)]
pub(crate) struct CencStreamState {
    tracks: HashMap<u32, TrackProtection>,
}

impl CencStreamState {
    pub(crate) fn is_encrypted(&self) -> bool {
        !self.tracks.is_empty()
    }
}

/// Result of running an appended byte chunk through the depackager.
#[derive(Debug, PartialEq)]
pub(crate) enum CencOutcome {
    /// The chunk contains no protected data; it was not modified.
    Clear,
    /// An initialization segment with protected tracks was rewritten in place.
    /// `init_data` holds the raw `pssh` boxes (empty if none were present).
    ProtectedInit { init_data: Vec<u8> },
    /// All protected samples were decrypted in place.
    Decrypted { samples: usize },
    /// A key is not yet available. The chunk was left untouched.
    NeedKey { kid: [u8; 16] },
    /// The chunk uses an unsupported protection scheme or is malformed.
    Unsupported(String),
}

struct BoxRef {
    start: usize,
    header: usize,
    end: usize,
    kind: [u8; 4],
}

impl BoxRef {
    fn body(&self) -> std::ops::Range<usize> {
        let body_start = self.start.saturating_add(self.header).min(self.end);
        body_start..self.end
    }
}

fn read_u16(b: &[u8], at: usize) -> Option<u16> {
    let end = at.checked_add(2)?;
    Some(u16::from_be_bytes(b.get(at..end)?.try_into().ok()?))
}

fn read_u32(b: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_be_bytes(b.get(at..end)?.try_into().ok()?))
}

fn read_u64(b: &[u8], at: usize) -> Option<u64> {
    let end = at.checked_add(8)?;
    Some(u64::from_be_bytes(b.get(at..end)?.try_into().ok()?))
}

/// Iterate the ISO-BMFF boxes in `bytes[range]` with checked arithmetic so malformed/64-bit
/// sizes can never wrap, loop backwards, or OOM.
fn boxes(bytes: &[u8], range: std::ops::Range<usize>) -> Vec<BoxRef> {
    let mut out = Vec::new();
    let end_limit = range.end.min(bytes.len());
    let mut off = range.start.min(end_limit);
    while out.len() < MAX_BOXES_PER_LEVEL {
        let Some(hdr_end) = off.checked_add(8) else {
            break;
        };
        if hdr_end > end_limit {
            break;
        }
        let Some(size32) = read_u32(bytes, off) else {
            break;
        };
        let Some(kind_slice) = bytes.get(off + 4..hdr_end) else {
            break;
        };
        let mut kind = [0u8; 4];
        kind.copy_from_slice(kind_slice);
        let (size, header) = match size32 {
            0 => (end_limit - off, 8usize),
            1 => match read_u64(bytes, hdr_end).and_then(|s| usize::try_from(s).ok()) {
                Some(s) => (s, 16usize),
                None => break,
            },
            s => (s as usize, 8usize),
        };
        if size < header {
            break;
        }
        let Some(box_end) = off.checked_add(size) else {
            break;
        };
        if box_end > end_limit {
            break;
        }
        out.push(BoxRef {
            start: off,
            header,
            end: box_end,
            kind,
        });
        off = box_end;
    }
    out
}

fn find<'a>(list: &'a [BoxRef], kind: &[u8; 4]) -> Option<&'a BoxRef> {
    list.iter().find(|b| &b.kind == kind)
}

fn rename(bytes: &mut [u8], b: &BoxRef, kind: &[u8; 4]) {
    if let Some(start) = b.start.checked_add(4) {
        if let Some(end) = start.checked_add(4) {
            if let Some(slot) = bytes.get_mut(start..end) {
                slot.copy_from_slice(kind);
            }
        }
    }
}

/// Run one appended chunk through the depackager, decrypting in place when keys allow.
pub(crate) fn process_chunk(
    bytes: &mut [u8],
    state: &mut CencStreamState,
    key_for: &dyn Fn(&[u8; 16]) -> Option<[u8; 16]>,
) -> CencOutcome {
    let top = boxes(bytes, 0..bytes.len());
    if let Some(moov) = find(&top, b"moov") {
        return process_init(bytes, moov.body(), state);
    }
    if !state.is_encrypted() || find(&top, b"moof").is_none() {
        return CencOutcome::Clear;
    }

    // First pass: make sure every protected track fragment has its key, without mutating.
    let mut plans = Vec::new();
    for (index, moof) in top.iter().enumerate().filter(|(_, b)| &b.kind == b"moof") {
        match plan_fragment(bytes, &top, index, moof, state) {
            Ok(mut fragment_plans) => plans.append(&mut fragment_plans),
            Err(reason) => return CencOutcome::Unsupported(reason),
        }
    }
    for plan in &plans {
        if key_for(&plan.kid).is_none() {
            return CencOutcome::NeedKey { kid: plan.kid };
        }
    }

    // Second pass: decrypt every protected sample in place and hide the auxiliary boxes.
    let mut samples = 0;
    for plan in plans {
        let Some(key) = key_for(&plan.kid) else {
            return CencOutcome::NeedKey { kid: plan.kid };
        };
        for sample in &plan.samples {
            decrypt_sample_in_place(bytes, &key, sample);
            samples += 1;
        }
        for aux in plan.aux_boxes {
            if let Some(slot) = aux
                .checked_add(4)
                .and_then(|s| s.checked_add(4).map(|e| s..e))
                .and_then(|r| bytes.get_mut(r))
            {
                slot.copy_from_slice(b"free");
            }
        }
    }
    CencOutcome::Decrypted { samples }
}

fn process_init(
    bytes: &mut [u8],
    moov: std::ops::Range<usize>,
    state: &mut CencStreamState,
) -> CencOutcome {
    let children = boxes(bytes, moov);
    let mut init_data = Vec::new();
    for pssh in children.iter().filter(|b| &b.kind == b"pssh") {
        if let Some(slice) = bytes.get(pssh.start..pssh.end) {
            init_data.extend_from_slice(slice);
        }
    }

    let mut protected_tracks = 0;
    for trak in children.iter().filter(|b| &b.kind == b"trak") {
        let trak_children = boxes(bytes, trak.body());
        let Some(track_id) = find(&trak_children, b"tkhd").and_then(|tkhd| {
            let body = tkhd.body();
            let version = *bytes.get(body.start)?;
            let offset = if version == 1 { 20usize } else { 12usize };
            let at = body.start.checked_add(offset)?;
            if at.checked_add(4)? > body.end {
                return None;
            }
            read_u32(bytes, at)
        }) else {
            continue;
        };
        let Some(stsd) = find(&trak_children, b"mdia")
            .map(|b| boxes(bytes, b.body()))
            .and_then(|mdia| find(&mdia, b"minf").map(|b| boxes(bytes, b.body())))
            .and_then(|minf| find(&minf, b"stbl").map(|b| boxes(bytes, b.body())))
            .and_then(|stbl| find(&stbl, b"stsd").map(|b| b.body()))
        else {
            continue;
        };
        // stsd: FullBox header (4) + entry_count (4).
        let Some(entries_start) = stsd.start.checked_add(8) else {
            continue;
        };
        if entries_start > stsd.end {
            continue;
        }
        for entry in boxes(bytes, entries_start..stsd.end) {
            let child_offset = match &entry.kind {
                b"encv" => 8 + 70,
                b"enca" => 8 + 20,
                _ => continue,
            };
            let Some(children_start) = entry.body().start.checked_add(child_offset) else {
                return CencOutcome::Unsupported("malformed encrypted sample entry".into());
            };
            if children_start > entry.end {
                return CencOutcome::Unsupported("truncated encrypted sample entry".into());
            }
            let entry_children = boxes(bytes, children_start..entry.end);
            let Some(sinf) = find(&entry_children, b"sinf") else {
                return CencOutcome::Unsupported("encrypted sample entry without sinf".into());
            };
            let sinf_children = boxes(bytes, sinf.body());
            let Some(frma) = find(&sinf_children, b"frma") else {
                return CencOutcome::Unsupported("sinf without frma".into());
            };
            let frma_body = frma.body();
            let Some(orig_slice) = frma_body
                .start
                .checked_add(4)
                .filter(|&e| e <= frma_body.end)
                .and_then(|e| bytes.get(frma_body.start..e))
            else {
                return CencOutcome::Unsupported("truncated frma box".into());
            };
            let mut original = [0u8; 4];
            original.copy_from_slice(orig_slice);

            if let Some(schm) = find(&sinf_children, b"schm") {
                let schm_body = schm.body();
                let Some(scheme) = schm_body
                    .start
                    .checked_add(4)
                    .and_then(|s| s.checked_add(4).filter(|&e| e <= schm_body.end).map(|e| s..e))
                    .and_then(|r| bytes.get(r))
                else {
                    return CencOutcome::Unsupported("truncated schm box".into());
                };
                if scheme != b"cenc" {
                    return CencOutcome::Unsupported(format!(
                        "unsupported protection scheme '{}'",
                        String::from_utf8_lossy(scheme)
                    ));
                }
            }
            let Some(tenc) = find(&sinf_children, b"schi")
                .map(|schi| boxes(bytes, schi.body()))
                .and_then(|schi| find(&schi, b"tenc").map(|b| b.body()))
            else {
                return CencOutcome::Unsupported("sinf without schi/tenc".into());
            };
            let Some(protection) = parse_tenc(bytes, tenc) else {
                return CencOutcome::Unsupported("malformed tenc".into());
            };
            state.tracks.insert(track_id, protection);
            rename(bytes, &entry, &original);
            rename(bytes, sinf, b"free");
            protected_tracks += 1;
        }
    }

    for pssh in children.iter().filter(|b| &b.kind == b"pssh") {
        rename(bytes, pssh, b"free");
    }

    if protected_tracks == 0 && init_data.is_empty() {
        CencOutcome::Clear
    } else {
        CencOutcome::ProtectedInit { init_data }
    }
}

fn parse_tenc(bytes: &[u8], body: std::ops::Range<usize>) -> Option<TrackProtection> {
    // FullBox (4) + reserved (1) + reserved/pattern (1) + isProtected (1) + ivSize (1) + KID (16)
    let b = body.start;
    let end = body.end.min(bytes.len());
    if b.checked_add(24)? > end {
        return None;
    }
    let default_is_protected = *bytes.get(b + 6)? != 0;
    let per_sample_iv_size = *bytes.get(b + 7)?;
    let mut default_kid = [0u8; 16];
    default_kid.copy_from_slice(bytes.get(b + 8..b + 24)?);
    let constant_iv = if default_is_protected && per_sample_iv_size == 0 {
        let iv_len_off = b.checked_add(24)?;
        if iv_len_off >= end {
            return None;
        }
        let len = *bytes.get(iv_len_off)? as usize;
        let iv_start = b.checked_add(25)?;
        let iv_end = iv_start.checked_add(len)?;
        if iv_end > end {
            return None;
        }
        Some(bytes.get(iv_start..iv_end)?.to_vec())
    } else {
        None
    };
    if per_sample_iv_size != 0 && per_sample_iv_size != 8 && per_sample_iv_size != 16 {
        return None;
    }
    Some(TrackProtection {
        default_kid,
        default_is_protected,
        per_sample_iv_size,
        constant_iv,
    })
}

struct SamplePlan {
    iv: Vec<u8>,
    /// Absolute byte ranges of the protected parts of the sample, in order.
    protected: Vec<std::ops::Range<usize>>,
}

struct TrafPlan {
    kid: [u8; 16],
    samples: Vec<SamplePlan>,
    aux_boxes: Vec<usize>,
}

fn plan_fragment(
    bytes: &[u8],
    top: &[BoxRef],
    moof_index: usize,
    moof: &BoxRef,
    state: &CencStreamState,
) -> Result<Vec<TrafPlan>, String> {
    let mdat = top
        .get(moof_index.saturating_add(1)..)
        .and_then(|tail| tail.iter().find(|b| &b.kind == b"mdat"))
        .ok_or("moof appended without its mdat")?;
    let mdat_body = mdat.body();
    let mut plans = Vec::new();
    for traf in boxes(bytes, moof.body())
        .into_iter()
        .filter(|b| &b.kind == b"traf")
    {
        let children = boxes(bytes, traf.body());
        let tfhd = find(&children, b"tfhd").ok_or("traf without tfhd")?;
        let tfhd_body = tfhd.body();
        let t = tfhd_body.start;
        if t.checked_add(8).is_none_or(|e| e > tfhd_body.end) {
            return Err("short tfhd".into());
        }
        let tf_flags = read_u32(bytes, t).ok_or("short tfhd")? & 0x00ff_ffff;
        let track_id = read_u32(bytes, t + 4).ok_or("short tfhd")?;
        let Some(protection) = state.tracks.get(&track_id) else {
            continue;
        };
        if !protection.default_is_protected {
            continue;
        }
        let mut cursor = t + 8;
        // An explicit base-data-offset is relative to the start of the whole file, which is
        // unknown for an MSE append; CMAF/DASH segments use default-base-is-moof instead.
        if tf_flags & 0x1 != 0 {
            return Err("tfhd base-data-offset is not supported for MSE appends".into());
        }
        let base_data_offset = moof.start;
        if tf_flags & 0x2 != 0 {
            cursor = cursor.checked_add(4).ok_or("tfhd overflow")?;
        }
        if tf_flags & 0x8 != 0 {
            cursor = cursor.checked_add(4).ok_or("tfhd overflow")?;
        }
        let default_sample_size = if tf_flags & 0x10 != 0 {
            if cursor.checked_add(4).is_none_or(|e| e > tfhd_body.end) {
                return Err("short tfhd".into());
            }
            read_u32(bytes, cursor)
        } else {
            None
        };

        // trun: sample sizes and data offset.
        let mut sample_ranges: Vec<std::ops::Range<usize>> = Vec::new();
        for trun in children.iter().filter(|b| &b.kind == b"trun") {
            let trun_body = trun.body();
            let r = trun_body.start;
            if r.checked_add(8).is_none_or(|e| e > trun_body.end) {
                return Err("short trun".into());
            }
            let flags = read_u32(bytes, r).ok_or("short trun")? & 0x00ff_ffff;
            let count = read_u32(bytes, r + 4).ok_or("short trun")? as usize;
            if count > MAX_TRUN_SAMPLES {
                return Err("trun sample count exceeds safety limit".into());
            }
            let mut c = r + 8;
            let mut data_start = base_data_offset;
            if flags & 0x1 != 0 {
                if c.checked_add(4).is_none_or(|e| e > trun_body.end) {
                    return Err("short trun".into());
                }
                let off = read_u32(bytes, c).ok_or("short trun")? as i32;
                data_start = base_data_offset
                    .checked_add_signed(off as isize)
                    .ok_or("negative or overflowing trun data_offset")?;
                c += 4;
            } else if let Some(last) = sample_ranges.last() {
                data_start = last.end;
            }
            if flags & 0x4 != 0 {
                c = c.checked_add(4).ok_or("trun overflow")?;
                if c > trun_body.end {
                    return Err("short trun".into());
                }
            }
            // Bound `count` against remaining `trun` bytes (when per-sample fields exist) and
            // against `mdat` size before allocating.
            let per_sample_bytes = (usize::from(flags & 0x100 != 0)
                + usize::from(flags & 0x200 != 0)
                + usize::from(flags & 0x400 != 0)
                + usize::from(flags & 0x800 != 0))
                * 4;
            let remaining_trun = trun_body.end.saturating_sub(c);
            if per_sample_bytes > 0 && count > remaining_trun / per_sample_bytes {
                return Err("trun sample count exceeds box length".into());
            }
            if flags & 0x200 == 0 {
                let def_sz = default_sample_size.ok_or("trun without sample sizes")? as usize;
                if def_sz > 0 && count > mdat_body.len() / def_sz {
                    return Err("trun default sample sizes exceed mdat length".into());
                }
                if def_sz == 0 && count > 1024 {
                    return Err("excessive zero-length trun samples".into());
                }
            }
            if sample_ranges.len().saturating_add(count) > MAX_TRUN_SAMPLES {
                return Err("total traf sample count exceeds safety limit".into());
            }

            let mut pos = data_start;
            for _ in 0..count {
                if flags & 0x100 != 0 {
                    c = c.checked_add(4).ok_or("trun overflow")?;
                }
                let size = if flags & 0x200 != 0 {
                    let s = read_u32(bytes, c).ok_or("short trun")?;
                    c = c.checked_add(4).ok_or("trun overflow")?;
                    s
                } else {
                    default_sample_size.ok_or("trun without sample sizes")?
                } as usize;
                if flags & 0x400 != 0 {
                    c = c.checked_add(4).ok_or("trun overflow")?;
                }
                if flags & 0x800 != 0 {
                    c = c.checked_add(4).ok_or("trun overflow")?;
                }
                if c > trun_body.end {
                    return Err("short trun".into());
                }
                let sample_end = pos.checked_add(size).ok_or("sample range overflow")?;
                sample_ranges.push(pos..sample_end);
                pos = sample_end;
            }
        }
        for range in &sample_ranges {
            if range.start < mdat_body.start || range.end > mdat_body.end {
                return Err("sample data lies outside the appended mdat".into());
            }
        }

        // senc: per-sample IVs and subsample maps.
        let mut aux_boxes = Vec::new();
        let senc = find(&children, b"senc");
        let mut samples = Vec::with_capacity(sample_ranges.len());
        match senc {
            Some(senc) => {
                aux_boxes.push(senc.start);
                let senc_body = senc.body();
                let s = senc_body.start;
                if s.checked_add(8).is_none_or(|e| e > senc_body.end) {
                    return Err("short senc".into());
                }
                let flags = read_u32(bytes, s).ok_or("short senc")? & 0x00ff_ffff;
                let count = read_u32(bytes, s + 4).ok_or("short senc")? as usize;
                if count != sample_ranges.len() {
                    return Err("senc sample count does not match trun".into());
                }
                let iv_size = protection.per_sample_iv_size as usize;
                let mut c = s + 8;
                for range in &sample_ranges {
                    let iv = if iv_size > 0 {
                        let iv_end = c.checked_add(iv_size).ok_or("senc overflow")?;
                        if iv_end > senc_body.end {
                            return Err("short senc".into());
                        }
                        let iv = bytes.get(c..iv_end).ok_or("short senc")?.to_vec();
                        c = iv_end;
                        iv
                    } else {
                        protection.constant_iv.clone().ok_or("no IV available")?
                    };
                    let mut protected = Vec::new();
                    if flags & 0x2 != 0 {
                        if c.checked_add(2).is_none_or(|e| e > senc_body.end) {
                            return Err("short senc".into());
                        }
                        let entries = read_u16(bytes, c).ok_or("short senc")? as usize;
                        c += 2;
                        if entries > senc_body.end.saturating_sub(c) / 6 {
                            return Err("senc subsample count exceeds box length".into());
                        }
                        let mut pos = range.start;
                        for _ in 0..entries {
                            let clear = read_u16(bytes, c).ok_or("short senc")? as usize;
                            let enc = read_u32(bytes, c + 2).ok_or("short senc")? as usize;
                            c += 6;
                            pos = pos.checked_add(clear).ok_or("subsample overflow")?;
                            let enc_end = pos.checked_add(enc).ok_or("subsample overflow")?;
                            if enc_end > range.end {
                                return Err("subsample map exceeds sample size".into());
                            }
                            protected.push(pos..enc_end);
                            pos = enc_end;
                        }
                    } else {
                        protected.push(range.clone());
                    }
                    samples.push(SamplePlan { iv, protected });
                }
            },
            None => {
                let iv = protection
                    .constant_iv
                    .clone()
                    .ok_or("encrypted traf without senc or constant IV")?;
                for range in &sample_ranges {
                    samples.push(SamplePlan {
                        iv: iv.clone(),
                        protected: vec![range.clone()],
                    });
                }
            },
        }
        for kind in [b"saiz", b"saio"] {
            for b in children.iter().filter(|b| &b.kind == kind) {
                aux_boxes.push(b.start);
            }
        }
        plans.push(TrafPlan {
            kid: protection.default_kid,
            samples,
            aux_boxes,
        });
    }
    Ok(plans)
}

fn decrypt_sample_in_place(bytes: &mut [u8], key: &[u8; 16], sample: &SamplePlan) {
    // AES-128-CTR keystream is continuous across all protected subsamples of a sample.
    let total: usize = sample.protected.iter().map(|r| r.len()).sum();
    if total == 0 {
        return;
    }
    if sample.protected.len() == 1 {
        let range = sample.protected[0].clone();
        if let Some(slice) = bytes.get_mut(range) {
            let clear = decrypt_cenc_sample(key, &sample.iv, slice);
            slice.copy_from_slice(&clear);
        }
        return;
    }
    let mut joined = Vec::with_capacity(total);
    for r in &sample.protected {
        if let Some(slice) = bytes.get(r.clone()) {
            joined.extend_from_slice(slice);
        }
    }
    let clear = decrypt_cenc_sample(key, &sample.iv, &joined);
    let mut off = 0;
    for r in &sample.protected {
        let len = r.len();
        if let Some(dst) = bytes.get_mut(r.clone()) {
            if let Some(src) = clear.get(off..off + len) {
                dst.copy_from_slice(src);
            }
        }
        off += len;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_box(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn adversarial_64bit_box_size_wrap_does_not_hang_or_oom() {
        // 64-bit box size = u64::MAX (would wrap `off + size` in release builds without checked_add).
        let mut buf = Vec::new();
        buf.extend_from_slice(&1u32.to_be_bytes());
        buf.extend_from_slice(b"moov");
        buf.extend_from_slice(&u64::MAX.to_be_bytes());
        buf.extend_from_slice(&[0u8; 32]);
        let mut state = CencStreamState::default();
        assert_eq!(process_chunk(&mut buf, &mut state, &|_| None), CencOutcome::Clear);
    }

    #[test]
    fn adversarial_truncated_tkhd_frma_schm_do_not_panic() {
        // Empty `tkhd` + truncated `frma` (2 bytes) inside `encv` -> must return Unsupported/Clear, never panic.
        let tkhd = mk_box(b"tkhd", &[]);
        let frma = mk_box(b"frma", b"av");
        let schm = mk_box(b"schm", b"\0\0");
        let mut sinf_b = Vec::new();
        sinf_b.extend_from_slice(&frma);
        sinf_b.extend_from_slice(&schm);
        let sinf = mk_box(b"sinf", &sinf_b);
        let mut encv_b = vec![0u8; 78];
        encv_b.extend_from_slice(&sinf);
        let encv = mk_box(b"encv", &encv_b);
        let mut stsd_b = vec![0u8; 8];
        stsd_b.extend_from_slice(&encv);
        let stsd = mk_box(b"stsd", &stsd_b);
        let stbl = mk_box(b"stbl", &stsd);
        let minf = mk_box(b"minf", &stbl);
        let mdia = mk_box(b"mdia", &minf);
        let mut trak_b = Vec::new();
        trak_b.extend_from_slice(&tkhd);
        trak_b.extend_from_slice(&mdia);
        let trak = mk_box(b"trak", &trak_b);
        let mut moov = mk_box(b"moov", &trak);
        let mut state = CencStreamState::default();
        let _ = process_chunk(&mut moov, &mut state, &|_| None);
    }

    #[test]
    fn adversarial_trun_max_sample_count_and_negative_offset_rejected() {
        let mut state = CencStreamState::default();
        state.tracks.insert(
            1,
            TrackProtection {
                default_kid: [1u8; 16],
                default_is_protected: true,
                per_sample_iv_size: 8,
                constant_iv: None,
            },
        );
        // tfhd: flags = 0x10 (default_sample_size=16), track_id=1
        let mut tfhd_b = Vec::new();
        tfhd_b.extend_from_slice(&0x0000_0010u32.to_be_bytes());
        tfhd_b.extend_from_slice(&1u32.to_be_bytes());
        tfhd_b.extend_from_slice(&16u32.to_be_bytes());
        let tfhd = mk_box(b"tfhd", &tfhd_b);

        // Case 1: trun sample_count = u32::MAX (must fail fast without OOM).
        let mut trun_b = Vec::new();
        trun_b.extend_from_slice(&0u32.to_be_bytes());
        trun_b.extend_from_slice(&u32::MAX.to_be_bytes());
        let trun = mk_box(b"trun", &trun_b);
        let mut traf_b = tfhd.clone();
        traf_b.extend_from_slice(&trun);
        let moof = mk_box(b"moof", &mk_box(b"traf", &traf_b));
        let mdat = mk_box(b"mdat", &[0u8; 32]);
        let mut seg = [moof, mdat].concat();
        assert!(matches!(
            process_chunk(&mut seg, &mut state, &|_| Some([0u8; 16])),
            CencOutcome::Unsupported(_)
        ));

        // Case 2: trun negative data_offset (-100) must fail cleanly.
        let mut trun_neg = Vec::new();
        trun_neg.extend_from_slice(&1u32.to_be_bytes()); // data_offset_present
        trun_neg.extend_from_slice(&1u32.to_be_bytes()); // count = 1
        trun_neg.extend_from_slice(&(-100i32).to_be_bytes());
        let mut traf_b2 = tfhd;
        traf_b2.extend_from_slice(&mk_box(b"trun", &trun_neg));
        let moof2 = mk_box(b"moof", &mk_box(b"traf", &traf_b2));
        let mdat2 = mk_box(b"mdat", &[0u8; 32]);
        let mut seg2 = [moof2, mdat2].concat();
        assert!(matches!(
            process_chunk(&mut seg2, &mut state, &|_| Some([0u8; 16])),
            CencOutcome::Unsupported(_)
        ));
    }
}
