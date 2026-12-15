/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_weak_referenceable_dom_object_with_proto;
use servo_media::{ServoMedia, SupportsMediaType};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{
    EndOfStreamError, MediaSourceMethods, ReadyState,
};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::htmlmediaelement::HTMLMediaElement;
use crate::dom::media::managedmediasource::ManagedMediaSource;
use crate::dom::media::sourcebuffer::SourceBuffer;
use crate::dom::media::sourcebufferlist::SourceBufferList;
use crate::dom::timeranges::TimeRangesContainer;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct MediaSource {
    eventtarget: EventTarget,
    source_buffers: Dom<SourceBufferList>,
    active_source_buffers: Dom<SourceBufferList>,
    ready_state: Cell<ReadyState>,
    duration: Cell<f64>,
    live_seekable_start: Cell<Option<f64>>,
    live_seekable_end: Cell<Option<f64>>,
    media_element: MutNullableDom<HTMLMediaElement>,
}

impl MediaSource {
    /// The lists are created by the caller, which keeps them rooted until the new object
    /// has its reflector: creating a reflector can trigger a collection, and until then
    /// nothing traces the members of the new object.
    pub(crate) fn new_inherited(
        source_buffers: &SourceBufferList,
        active_source_buffers: &SourceBufferList,
    ) -> Self {
        Self {
            eventtarget: EventTarget::new_inherited(),
            source_buffers: Dom::from_ref(source_buffers),
            active_source_buffers: Dom::from_ref(active_source_buffers),
            ready_state: Cell::new(ReadyState::Closed),
            duration: Cell::new(f64::NAN),
            live_seekable_start: Cell::new(None),
            live_seekable_end: Cell::new(None),
            media_element: MutNullableDom::new(None),
        }
    }

    pub(crate) fn is_mime_supported(raw_mime: &str) -> bool {
        let trimmed = raw_mime.trim();
        if trimmed.is_empty() {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        let essence = lower.split(';').next().unwrap_or("").trim();
        if !essence.starts_with("video/") && !essence.starts_with("audio/") {
            return false;
        }
        ServoMedia::get().can_play_type(trimmed) != SupportsMediaType::No
    }

    pub(crate) fn ready_state(&self) -> ReadyState {
        self.ready_state.get()
    }

    pub(crate) fn duration_value(&self) -> f64 {
        self.duration.get()
    }

    pub(crate) fn attach_to_media_element(&self, media_element: &HTMLMediaElement) -> bool {
        if self.ready_state.get() != ReadyState::Closed || self.media_element.get().is_some() {
            return false;
        }
        self.media_element.set(Some(media_element));
        self.ready_state.set(ReadyState::Open);

        if let Some(managed) = self.downcast::<ManagedMediaSource>() {
            managed.set_streaming_state(true);
        }

        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(mse_source_open: move |cx| {
                let this = this.root();
                if this.ready_state.get() == ReadyState::Open {
                    this.upcast::<EventTarget>()
                        .fire_event(cx, Atom::from("sourceopen"));
                }
            }));
        true
    }

    pub(crate) fn detach_from_media_element(&self) {
        if self.ready_state.get() == ReadyState::Closed && self.media_element.get().is_none() {
            return;
        }
        self.media_element.set(None);
        self.ready_state.set(ReadyState::Closed);
        self.duration.set(f64::NAN);

        for sb in self.source_buffers.snapshot() {
            sb.mark_removed();
        }
        self.active_source_buffers.clear();
        self.source_buffers.clear();

        if let Some(managed) = self.downcast::<ManagedMediaSource>() {
            managed.set_streaming_state(false);
        }

        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(mse_source_close: move |cx| {
                let this = this.root();
                this.upcast::<EventTarget>()
                    .fire_event(cx, Atom::from("sourceclose"));
            }));
    }

    pub(crate) fn reopen_for_append(&self) {
        if self.ready_state.get() != ReadyState::Ended {
            return;
        }
        self.ready_state.set(ReadyState::Open);
        if let Some(managed) = self.downcast::<ManagedMediaSource>() {
            managed.set_streaming_state(true);
        }
        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(mse_reopen: move |cx| {
                let this = this.root();
                if this.ready_state.get() == ReadyState::Open {
                    this.upcast::<EventTarget>()
                        .fire_event(cx, Atom::from("sourceopen"));
                }
            }));
    }

    pub(crate) fn push_bytes_to_media_element(&self, bytes: Vec<u8>) {
        if let Some(el) = self.media_element.get() {
            el.push_mse_data(bytes);
        }
    }

    pub(crate) fn media_element(&self) -> Option<DomRoot<HTMLMediaElement>> {
        self.media_element.get()
    }

    /// Whether any SourceBuffer holds media segments that are waiting for a content key.
    pub(crate) fn has_pending_encrypted(&self) -> bool {
        self.source_buffers
            .snapshot()
            .iter()
            .any(|sb| sb.has_pending_encrypted())
    }

    /// Retry decrypting segments that were waiting for a content key.
    pub(crate) fn retry_pending_encrypted(&self) {
        for sb in self.source_buffers.snapshot() {
            sb.retry_pending_encrypted();
        }
    }

    pub(crate) fn player_buffered_ranges(&self) -> Option<Vec<(f64, f64)>> {
        self.media_element
            .get()
            .and_then(|el| el.player_buffered_time_ranges())
    }

    pub(crate) fn maybe_update_duration_from_segment(
        &self,
        segment_end: f64,
        container_duration: Option<f64>,
    ) {
        let cur = self.duration.get();
        if let Some(dur) = container_duration &&
            dur.is_finite() &&
            dur > 0.0 &&
            (cur.is_nan() || dur > cur)
        {
            self.duration.set(dur);
        }
        let cur = self.duration.get();
        if segment_end.is_finite() && segment_end > 0.0 && (cur.is_nan() || segment_end > cur) {
            self.duration.set(segment_end);
        }
    }

    pub(crate) fn combined_buffered(&self) -> TimeRangesContainer {
        let mut out = TimeRangesContainer::default();
        for sb in self.active_source_buffers.snapshot() {
            let snap = sb.buffered_snapshot();
            for (start, end) in snap.iter() {
                let _ = out.add(start, end);
            }
        }
        out
    }

    fn has_updating_source_buffer(&self) -> bool {
        self.source_buffers
            .snapshot()
            .iter()
            .any(|sb| sb.is_updating())
    }
}

impl MediaSourceMethods<crate::DomTypeHolder> for MediaSource {
    /// <https://w3c.github.io/media-source/#dom-mediasource-constructor>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        let global = window.upcast::<GlobalScope>();
        let source_buffers = SourceBufferList::new(cx, global);
        let active_source_buffers = SourceBufferList::new(cx, global);
        reflect_weak_referenceable_dom_object_with_proto(
            cx,
            Rc::new(Self::new_inherited(&source_buffers, &active_source_buffers)),
            window,
            proto,
        )
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-sourcebuffers>
    fn SourceBuffers(&self) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&*self.source_buffers)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-activesourcebuffers>
    fn ActiveSourceBuffers(&self) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&*self.active_source_buffers)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-readystate>
    fn ReadyState(&self) -> ReadyState {
        self.ready_state.get()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn Duration(&self) -> f64 {
        if self.ready_state.get() == ReadyState::Closed {
            return f64::NAN;
        }
        self.duration.get()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn SetDuration(&self, value: f64) -> Fallible<()> {
        if value < 0.0 || value.is_nan() {
            return Err(Error::Type(
                c"MediaSource duration must be non-negative and not NaN".to_owned(),
            ));
        }
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(Some(
                "MediaSource readyState must be 'open' to set duration".into(),
            )));
        }
        if self.has_updating_source_buffer() {
            return Err(Error::InvalidState(Some(
                "Cannot change MediaSource duration while a SourceBuffer is updating".into(),
            )));
        }
        self.duration.set(value);
        Ok(())
    }

    event_handler!(sourceopen, GetOnsourceopen, SetOnsourceopen);
    event_handler!(sourceended, GetOnsourceended, SetOnsourceended);
    event_handler!(sourceclose, GetOnsourceclose, SetOnsourceclose);

    /// <https://w3c.github.io/media-source/#dom-mediasource-canconstructindedicatedworker>
    fn CanConstructInDedicatedWorker(_window: &Window) -> bool {
        false
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-addsourcebuffer>
    fn AddSourceBuffer(
        &self,
        cx: &mut JSContext,
        type_: DOMString,
    ) -> Fallible<DomRoot<SourceBuffer>> {
        let mime = type_.str();
        if mime.trim().is_empty() {
            return Err(Error::Type(c"MIME type must not be empty".to_owned()));
        }
        if !Self::is_mime_supported(&mime) {
            return Err(Error::NotSupported(Some(format!(
                "Unsupported MIME type for SourceBuffer: {}",
                mime.as_ref()
            ))));
        }
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(Some(
                "MediaSource readyState must be 'open' to add a SourceBuffer".into(),
            )));
        }
        let sb = SourceBuffer::new(cx, &self.global(), self, mime.to_owned());
        self.source_buffers.add(&sb);
        self.active_source_buffers.add(&sb);
        Ok(sb)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-removesourcebuffer>
    fn RemoveSourceBuffer(&self, source_buffer: &SourceBuffer) -> Fallible<()> {
        if !self.source_buffers.contains(source_buffer) {
            return Err(Error::NotFound(Some(
                "SourceBuffer does not belong to this MediaSource".into(),
            )));
        }
        source_buffer.mark_removed();
        self.active_source_buffers.remove(source_buffer);
        self.source_buffers.remove(source_buffer);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-endofstream>
    fn EndOfStream(&self, error: Option<EndOfStreamError>) -> Fallible<()> {
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(Some(
                "MediaSource readyState must be 'open' to call endOfStream()".into(),
            )));
        }
        if self.has_updating_source_buffer() {
            return Err(Error::InvalidState(Some(
                "Cannot call endOfStream() while a SourceBuffer is updating".into(),
            )));
        }
        self.ready_state.set(ReadyState::Ended);

        if let Some(managed) = self.downcast::<ManagedMediaSource>() {
            managed.set_streaming_state(false);
        }

        if let Some(el) = self.media_element.get() {
            if error.is_none() {
                el.end_mse_stream();
            }
        }

        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(mse_source_ended: move |cx| {
                let this = this.root();
                this.upcast::<EventTarget>()
                    .fire_event(cx, Atom::from("sourceended"));
            }));
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-setliveseekablerange>
    fn SetLiveSeekableRange(&self, start: Finite<f64>, end: Finite<f64>) -> Fallible<()> {
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(Some(
                "MediaSource readyState must be 'open'".into(),
            )));
        }
        let s = *start;
        let e = *end;
        if s < 0.0 || s > e {
            return Err(Error::Type(
                c"live seekable range requires 0 <= start <= end".to_owned(),
            ));
        }
        self.live_seekable_start.set(Some(s));
        self.live_seekable_end.set(Some(e));
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-clearliveseekablerange>
    fn ClearLiveSeekableRange(&self) -> Fallible<()> {
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(Some(
                "MediaSource readyState must be 'open'".into(),
            )));
        }
        self.live_seekable_start.set(None);
        self.live_seekable_end.set(None);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-istypesupported>
    fn IsTypeSupported(_window: &Window, type_: DOMString) -> bool {
        Self::is_mime_supported(&type_.str())
    }
}

/// Incremental ISO-BMFF (fMP4) and EBML/WebM container timing parser used by [`SourceBuffer`]
/// to compute accurate buffered `TimeRanges` as initialization and media segments are appended.
#[derive(Default, MallocSizeOf)]
pub(crate) struct SegmentTimingParser {
    /// Track timescale from `mdhd` / `mvhd` (ticks per second, e.g. 90000 or 48000).
    mp4_timescale: Option<u32>,
    /// Default sample duration from `trex` / `tfhd`.
    mp4_default_sample_duration: Option<u32>,
    /// Movie duration from `mvhd` if present.
    mp4_movie_duration: Option<f64>,
    /// WebM TimecodeScale in nanoseconds (default 1_000_000 = 1ms per tick).
    webm_timecode_scale_ns: Option<u64>,
    /// WebM segment duration in seconds if present in Info.
    webm_duration: Option<f64>,
}

impl SegmentTimingParser {
    /// Ingests an appended chunk (init segment and/or media segment) and returns
    /// `Some((start_secs, end_secs, optional_total_duration_secs))` when a media segment is parsed.
    pub(crate) fn ingest(&mut self, data: &[u8]) -> Option<(f64, f64, Option<f64>)> {
        if let Some(res) = self.try_parse_isobmff(data) {
            return Some(res);
        }
        self.try_parse_ebml_webm(data)
    }

    fn try_parse_isobmff(&mut self, data: &[u8]) -> Option<(f64, f64, Option<f64>)> {
        let mut offset = 0usize;
        let mut saw_box = false;
        let mut best_range: Option<(f64, f64)> = None;

        while offset + 8 <= data.len() {
            let size32 = u32::from_be_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ]);
            let box_type = &data[offset + 4..offset + 8];
            if !box_type.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
                break;
            }
            let (box_size, header_len) = if size32 == 0 {
                (data.len() - offset, 8)
            } else if size32 == 1 {
                if offset + 16 > data.len() {
                    break;
                }
                let size64 = u64::from_be_bytes([
                    data[offset + 8],
                    data[offset + 9],
                    data[offset + 10],
                    data[offset + 11],
                    data[offset + 12],
                    data[offset + 13],
                    data[offset + 14],
                    data[offset + 15],
                ]) as usize;
                (size64, 16)
            } else {
                (size32 as usize, 8)
            };
            if box_size < header_len || offset + box_size > data.len() {
                break;
            }
            saw_box = true;
            let body = &data[offset + header_len..offset + box_size];
            match box_type {
                b"moov" => self.parse_moov(body),
                b"moof" => {
                    if let Some((s, e)) = self.parse_moof(body) {
                        best_range = Some(match best_range {
                            Some((prev_s, prev_e)) => (prev_s.min(s), prev_e.max(e)),
                            None => (s, e),
                        });
                    }
                },
                _ => {},
            }
            offset += box_size;
        }

        if let Some((s, e)) = best_range {
            return Some((s, e, self.mp4_movie_duration));
        }
        // Single-file MP4 (`ftyp` + `moov` + `mdat` with non-zero duration)
        if saw_box && let Some(dur) = self.mp4_movie_duration && dur > 0.0 {
            return Some((0.0, dur, Some(dur)));
        }
        None
    }

    fn parse_moov(&mut self, data: &[u8]) {
        for_each_mp4_box(data, |ty, body| match ty {
            b"mvhd" => {
                if body.len() >= 20 {
                    let version = body[0];
                    if version == 0 && body.len() >= 20 {
                        let ts = u32::from_be_bytes([body[12], body[13], body[14], body[15]]);
                        let dur = u32::from_be_bytes([body[16], body[17], body[18], body[19]]);
                        if ts > 0 {
                            if self.mp4_timescale.is_none() {
                                self.mp4_timescale = Some(ts);
                            }
                            if dur > 0 && dur != u32::MAX {
                                self.mp4_movie_duration = Some(dur as f64 / ts as f64);
                            }
                        }
                    } else if version == 1 && body.len() >= 32 {
                        let ts = u32::from_be_bytes([body[20], body[21], body[22], body[23]]);
                        let dur = u64::from_be_bytes([
                            body[24], body[25], body[26], body[27], body[28], body[29], body[30],
                            body[31],
                        ]);
                        if ts > 0 {
                            if self.mp4_timescale.is_none() {
                                self.mp4_timescale = Some(ts);
                            }
                            if dur > 0 && dur != u64::MAX {
                                self.mp4_movie_duration = Some(dur as f64 / ts as f64);
                            }
                        }
                    }
                }
            },
            b"trak" | b"mdia" | b"mvex" => self.parse_moov(body),
            b"mdhd" => {
                if body.len() >= 20 {
                    let version = body[0];
                    let ts = if version == 0 {
                        u32::from_be_bytes([body[12], body[13], body[14], body[15]])
                    } else if version == 1 && body.len() >= 24 {
                        u32::from_be_bytes([body[20], body[21], body[22], body[23]])
                    } else {
                        0
                    };
                    if ts > 0 {
                        self.mp4_timescale = Some(ts);
                    }
                }
            },
            b"trex" => {
                if body.len() >= 20 {
                    let def_dur = u32::from_be_bytes([body[12], body[13], body[14], body[15]]);
                    if def_dur > 0 {
                        self.mp4_default_sample_duration = Some(def_dur);
                    }
                }
            },
            _ => {},
        });
    }

    fn parse_moof(&mut self, data: &[u8]) -> Option<(f64, f64)> {
        let mut base_decode_time: Option<u64> = None;
        let mut tfhd_default_dur: Option<u32> = None;
        let mut total_sample_ticks: u64 = 0;

        for_each_mp4_box(data, |ty, body| {
            if ty == b"traf" {
                for_each_mp4_box(body, |sub_ty, sub_body| match sub_ty {
                    b"tfhd" => {
                        if sub_body.len() >= 8 {
                            let flags = u32::from_be_bytes([0, sub_body[1], sub_body[2], sub_body[3]]);
                            let mut pos = 8usize;
                            if (flags & 0x000001) != 0 {
                                pos += 8; // base-data-offset
                            }
                            if (flags & 0x000002) != 0 {
                                pos += 4; // sample-description-index
                            }
                            if (flags & 0x000008) != 0 && pos + 4 <= sub_body.len() {
                                let d = u32::from_be_bytes([
                                    sub_body[pos],
                                    sub_body[pos + 1],
                                    sub_body[pos + 2],
                                    sub_body[pos + 3],
                                ]);
                                if d > 0 {
                                    tfhd_default_dur = Some(d);
                                }
                            }
                        }
                    },
                    b"tfdt" => {
                        if sub_body.len() >= 8 {
                            let version = sub_body[0];
                            if version == 0 {
                                base_decode_time = Some(u32::from_be_bytes([
                                    sub_body[4],
                                    sub_body[5],
                                    sub_body[6],
                                    sub_body[7],
                                ]) as u64);
                            } else if version == 1 && sub_body.len() >= 12 {
                                base_decode_time = Some(u64::from_be_bytes([
                                    sub_body[4],
                                    sub_body[5],
                                    sub_body[6],
                                    sub_body[7],
                                    sub_body[8],
                                    sub_body[9],
                                    sub_body[10],
                                    sub_body[11],
                                ]));
                            }
                        }
                    },
                    b"trun" => {
                        if sub_body.len() >= 8 {
                            let flags = u32::from_be_bytes([0, sub_body[1], sub_body[2], sub_body[3]]);
                            let sample_count = u32::from_be_bytes([
                                sub_body[4],
                                sub_body[5],
                                sub_body[6],
                                sub_body[7],
                            ]);
                            let mut pos = 8usize;
                            if (flags & 0x000001) != 0 {
                                pos += 4; // data-offset
                            }
                            if (flags & 0x000004) != 0 {
                                pos += 4; // first-sample-flags
                            }
                            let has_dur = (flags & 0x000100) != 0;
                            let has_size = (flags & 0x000200) != 0;
                            let has_flags = (flags & 0x000400) != 0;
                            let has_cto = (flags & 0x000800) != 0;
                            if has_dur {
                                let entry_len = 4
                                    + if has_size { 4 } else { 0 }
                                    + if has_flags { 4 } else { 0 }
                                    + if has_cto { 4 } else { 0 };
                                for _ in 0..sample_count {
                                    if pos + entry_len > sub_body.len() {
                                        break;
                                    }
                                    let d = u32::from_be_bytes([
                                        sub_body[pos],
                                        sub_body[pos + 1],
                                        sub_body[pos + 2],
                                        sub_body[pos + 3],
                                    ]);
                                    total_sample_ticks = total_sample_ticks.saturating_add(d as u64);
                                    pos += entry_len;
                                }
                            } else if let Some(def_dur) =
                                tfhd_default_dur.or(self.mp4_default_sample_duration)
                            {
                                total_sample_ticks = total_sample_ticks
                                    .saturating_add(sample_count as u64 * def_dur as u64);
                            }
                        }
                    },
                    _ => {},
                });
            }
        });

        let ts = self.mp4_timescale.unwrap_or(1000).max(1) as f64;
        let start = base_decode_time.unwrap_or(0) as f64 / ts;
        let dur = if total_sample_ticks > 0 {
            total_sample_ticks as f64 / ts
        } else {
            // Valid moof without explicit sample duration ticks: conservatively credit 1 frame (~1/30s).
            1.0 / 30.0
        };
        Some((start, start + dur))
    }

    fn try_parse_ebml_webm(&mut self, data: &[u8]) -> Option<(f64, f64, Option<f64>)> {
        let mut pos = 0usize;
        let mut cluster_min_ns: Option<u64> = None;
        let mut cluster_max_ns: Option<u64> = None;

        // Scan top-level / nested EBML elements for Info (TimecodeScale/Duration) and Cluster (Timecode).
        while pos < data.len() {
            let Some((id, id_len)) = read_ebml_id(&data[pos..]) else {
                break;
            };
            pos += id_len;
            let Some((size, size_len)) = read_ebml_vint(&data[pos..]) else {
                break;
            };
            pos += size_len;
            let end = if size == u64::MAX {
                data.len()
            } else {
                pos.saturating_add(size as usize).min(data.len())
            };

            match id {
                0x1853_8067 => {
                    // Segment: descend into its children directly.
                    continue;
                },
                0x1549_A966 => {
                    // Info
                    self.parse_webm_info(&data[pos..end]);
                    pos = end;
                },
                0x1F43_B675 => {
                    // Cluster
                    if let Some((s, e)) = self.parse_webm_cluster(&data[pos..end]) {
                        cluster_min_ns = Some(cluster_min_ns.map_or(s, |p| p.min(s)));
                        cluster_max_ns = Some(cluster_max_ns.map_or(e, |p| p.max(e)));
                    }
                    pos = end;
                },
                _ => {
                    pos = end;
                },
            }
        }

        if let (Some(min_ns), Some(max_ns)) = (cluster_min_ns, cluster_max_ns) {
            let start = min_ns as f64 / 1_000_000_000.0;
            let mut end = max_ns as f64 / 1_000_000_000.0;
            if end <= start {
                end = start + 1.0 / 30.0;
            }
            return Some((start, end, self.webm_duration));
        }
        None
    }

    fn parse_webm_info(&mut self, data: &[u8]) {
        let mut pos = 0usize;
        let mut raw_dur: Option<f64> = None;
        while pos < data.len() {
            let Some((id, id_len)) = read_ebml_id(&data[pos..]) else {
                break;
            };
            pos += id_len;
            let Some((size, size_len)) = read_ebml_vint(&data[pos..]) else {
                break;
            };
            pos += size_len;
            let end = pos.saturating_add(size as usize).min(data.len());
            let body = &data[pos..end];
            match id {
                0x2AD7B1 => {
                    // TimecodeScale
                    self.webm_timecode_scale_ns = Some(read_be_uint(body));
                },
                0x4489 => {
                    // Duration (f32 or f64)
                    if body.len() == 4 {
                        raw_dur = Some(f32::from_be_bytes([body[0], body[1], body[2], body[3]]) as f64);
                    } else if body.len() == 8 {
                        raw_dur = Some(f64::from_be_bytes([
                            body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
                        ]));
                    }
                },
                _ => {},
            }
            pos = end;
        }
        let scale_ns = self.webm_timecode_scale_ns.unwrap_or(1_000_000);
        if let Some(d) = raw_dur && d.is_finite() && d > 0.0 {
            self.webm_duration = Some(d * (scale_ns as f64) / 1_000_000_000.0);
        }
    }

    fn parse_webm_cluster(&self, data: &[u8]) -> Option<(u64, u64)> {
        let scale_ns = self.webm_timecode_scale_ns.unwrap_or(1_000_000);
        let mut pos = 0usize;
        let mut base_tc: Option<u64> = None;
        let mut max_rel_tc: i64 = 0;
        let mut saw_block = false;

        while pos < data.len() {
            let Some((id, id_len)) = read_ebml_id(&data[pos..]) else {
                break;
            };
            pos += id_len;
            let Some((size, size_len)) = read_ebml_vint(&data[pos..]) else {
                break;
            };
            pos += size_len;
            let end = pos.saturating_add(size as usize).min(data.len());
            let body = &data[pos..end];
            match id {
                0xE7 => {
                    // Cluster Timecode
                    base_tc = Some(read_be_uint(body));
                },
                0xA3 => {
                    // SimpleBlock: track vint + i16 relative timecode
                    if let Some((_, track_len)) = read_ebml_vint(body) &&
                        track_len + 2 <= body.len()
                    {
                        let rel = i16::from_be_bytes([body[track_len], body[track_len + 1]]) as i64;
                        if rel > max_rel_tc {
                            max_rel_tc = rel;
                        }
                        saw_block = true;
                    }
                },
                _ => {},
            }
            pos = end;
        }

        let base = base_tc?;
        let start_ns = base.saturating_mul(scale_ns);
        let extra_ticks = if saw_block && max_rel_tc > 0 {
            max_rel_tc as u64
        } else {
            33
        };
        let end_ns = base.saturating_add(extra_ticks).saturating_mul(scale_ns);
        Some((start_ns, end_ns))
    }
}

fn for_each_mp4_box<F: FnMut(&[u8; 4], &[u8])>(data: &[u8], mut f: F) {
    let mut offset = 0usize;
    while offset + 8 <= data.len() {
        let size32 = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        let ty: [u8; 4] = [
            data[offset + 4],
            data[offset + 5],
            data[offset + 6],
            data[offset + 7],
        ];
        let (box_size, header_len) = if size32 == 0 {
            (data.len() - offset, 8)
        } else if size32 == 1 {
            if offset + 16 > data.len() {
                break;
            }
            let size64 = u64::from_be_bytes([
                data[offset + 8],
                data[offset + 9],
                data[offset + 10],
                data[offset + 11],
                data[offset + 12],
                data[offset + 13],
                data[offset + 14],
                data[offset + 15],
            ]) as usize;
            (size64, 16)
        } else {
            (size32 as usize, 8)
        };
        if box_size < header_len || offset + box_size > data.len() {
            break;
        }
        f(&ty, &data[offset + header_len..offset + box_size]);
        offset += box_size;
    }
}

fn read_ebml_id(data: &[u8]) -> Option<(u32, usize)> {
    let first = *data.first()?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || len > data.len() {
        return None;
    }
    let mut val = 0u32;
    for &b in &data[..len] {
        val = (val << 8) | (b as u32);
    }
    Some((val, len))
}

fn read_ebml_vint(data: &[u8]) -> Option<(u64, usize)> {
    let first = *data.first()?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || len > data.len() {
        return None;
    }
    let mask = (1u8 << (8 - len)) - 1;
    let mut val = (first & mask) as u64;
    let mut all_ones = (first & mask) == mask;
    for &b in &data[1..len] {
        val = (val << 8) | (b as u64);
        if b != 0xFF {
            all_ones = false;
        }
    }
    if all_ones {
        Some((u64::MAX, len))
    } else {
        Some((val, len))
    }
}

fn read_be_uint(data: &[u8]) -> u64 {
    let mut val = 0u64;
    for &b in data.iter().take(8) {
        val = (val << 8) | (b as u64);
    }
    val
}
