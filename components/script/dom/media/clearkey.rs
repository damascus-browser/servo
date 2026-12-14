/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust W3C Encrypted Media Extensions (EME) ClearKey CDM implementation.
//!
//! Implements:
//! - Key system negotiation (`org.w3.clearkey` canonical + `org.w3c.clearkey` alias)
//! - Codec & container validation against `servo_media::ServoMedia`
//! - Initialization data parsing (`keyids` JSON, ISO/IEC 23001-7 `cenc` PSSH v0/v1, `webm`)
//! - W3C ClearKey license request JSON synthesis (`{"kids":[...],"type":"temporary"}`)
//! - W3C ClearKey JWK Set license parsing & validation (`kty: "oct"`, 16-byte AES-128 key)
//! - FIPS-197 AES-128-CTR CENC sample decryption (`decrypt_cenc_sample`)

use std::collections::HashMap;

use servo_media::ServoMedia;

use crate::dom::bindings::codegen::Bindings::MediaKeySystemAccessBinding::{
    MediaKeySystemConfiguration, MediaKeySystemMediaCapability, MediaKeysRequirement,
};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::str::DOMString;

/// Returns `true` if `key_system` identifies the W3C ClearKey CDM.
///
/// Accepts both the W3C EME specification identifier (`org.w3.clearkey`) and the
/// widely used `org.w3c.clearkey` alias.
pub(crate) fn is_clearkey_system(key_system: &str) -> bool {
    key_system == "org.w3.clearkey" || key_system == "org.w3c.clearkey"
}

/// Selected configuration returned by `MediaKeySystemAccess.getConfiguration()`.
#[derive(Clone, Debug, Default)]
pub(crate) struct SelectedConfiguration {
    pub(crate) label: String,
    pub(crate) init_data_types: Vec<String>,
    pub(crate) audio_capabilities: Vec<SelectedMediaCapability>,
    pub(crate) video_capabilities: Vec<SelectedMediaCapability>,
    pub(crate) distinctive_identifier: MediaKeysRequirement,
    pub(crate) persistent_state: MediaKeysRequirement,
    pub(crate) session_types: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct SelectedMediaCapability {
    pub(crate) content_type: String,
    pub(crate) encryption_scheme: Option<String>,
    pub(crate) robustness: String,
}

impl SelectedConfiguration {
    pub(crate) fn to_webidl(&self) -> MediaKeySystemConfiguration {
        MediaKeySystemConfiguration {
            label: DOMString::from(self.label.as_str()),
            initDataTypes: self
                .init_data_types
                .iter()
                .map(|s| DOMString::from(s.as_str()))
                .collect(),
            audioCapabilities: self
                .audio_capabilities
                .iter()
                .map(|c| MediaKeySystemMediaCapability {
                    contentType: DOMString::from(c.content_type.as_str()),
                    encryptionScheme: c
                        .encryption_scheme
                        .as_deref()
                        .map(DOMString::from),
                    robustness: DOMString::from(c.robustness.as_str()),
                })
                .collect(),
            videoCapabilities: self
                .video_capabilities
                .iter()
                .map(|c| MediaKeySystemMediaCapability {
                    contentType: DOMString::from(c.content_type.as_str()),
                    encryptionScheme: c
                        .encryption_scheme
                        .as_deref()
                        .map(DOMString::from),
                    robustness: DOMString::from(c.robustness.as_str()),
                })
                .collect(),
            distinctiveIdentifier: self.distinctive_identifier,
            persistentState: self.persistent_state,
            sessionTypes: Some(
                self.session_types
                    .iter()
                    .map(|s| DOMString::from(s.as_str()))
                    .collect(),
            ),
        }
    }
}

fn is_supported_init_data_type(ty: &str) -> bool {
    matches!(ty, "keyids" | "cenc" | "webm")
}

fn is_supported_encryption_scheme(scheme: Option<&str>) -> bool {
    match scheme {
        None | Some("") | Some("cenc") | Some("cbcs") | Some("cbcs-1-9") => true,
        Some(_) => false,
    }
}

fn can_play_capability(content_type: &str) -> bool {
    let trimmed = content_type.trim();
    if trimmed.is_empty() {
        return false;
    }
    let media = ServoMedia::get();
    if media.can_play_type(trimmed) != servo_media::SupportsMediaType::No {
        return true;
    }
    // Fall back to base MIME container check for ClearKey test codecs supported by GStreamer.
    let lower = trimmed.to_ascii_lowercase();
    let mime = lower.split(';').next().unwrap_or("").trim();
    matches!(
        mime,
        "video/mp4" | "audio/mp4" | "video/webm" | "audio/webm"
    )
}

/// Evaluate `requestMediaKeySystemAccess(keySystem, supportedConfigurations)` per W3C EME §3.1.
pub(crate) fn select_clearkey_configuration(
    key_system: &str,
    configs: &[MediaKeySystemConfiguration],
) -> Result<SelectedConfiguration, Error> {
    if key_system.is_empty() {
        return Err(Error::Type(c"keySystem must not be empty".to_owned()));
    }
    if configs.is_empty() {
        return Err(Error::Type(
            c"supportedConfigurations must not be empty".to_owned(),
        ));
    }
    if !is_clearkey_system(key_system) {
        return Err(Error::NotSupported(Some(format!(
            "Unsupported key system: {key_system}"
        ))));
    }

    for cfg in configs {
        // ClearKey does not support distinctive identifiers or persistent state.
        if cfg.distinctiveIdentifier == MediaKeysRequirement::Required ||
            cfg.persistentState == MediaKeysRequirement::Required
        {
            continue;
        }

        // Session types: default is ["temporary"]; ClearKey supports "temporary".
        let requested_sessions: Vec<String> = match &cfg.sessionTypes {
            Some(list) if !list.is_empty() => list.iter().map(|s| s.to_string()).collect(),
            _ => vec!["temporary".to_owned()],
        };
        if !requested_sessions.iter().all(|s| s == "temporary") {
            continue;
        }

        // Init data types: if specified, keep supported ones; if none match, reject config.
        let init_data_types: Vec<String> = if cfg.initDataTypes.is_empty() {
            vec!["keyids".to_owned(), "cenc".to_owned(), "webm".to_owned()]
        } else {
            let matched: Vec<String> = cfg
                .initDataTypes
                .iter()
                .map(|s| s.to_string())
                .filter(|s| is_supported_init_data_type(s))
                .collect();
            if matched.is_empty() {
                continue;
            }
            matched
        };

        // Capabilities: per spec, if both audioCapabilities and videoCapabilities are empty,
        // configuration is not supported.
        if cfg.audioCapabilities.is_empty() && cfg.videoCapabilities.is_empty() {
            continue;
        }

        let mut selected_audio = Vec::new();
        for cap in &cfg.audioCapabilities {
            let ct = cap.contentType.to_string();
            let enc = cap.encryptionScheme.as_ref().map(|s| s.to_string());
            let rob = cap.robustness.to_string();
            if rob.is_empty() &&
                is_supported_encryption_scheme(enc.as_deref()) &&
                can_play_capability(&ct)
            {
                selected_audio.push(SelectedMediaCapability {
                    content_type: ct,
                    encryption_scheme: enc,
                    robustness: rob,
                });
            }
        }
        if !cfg.audioCapabilities.is_empty() && selected_audio.is_empty() {
            continue;
        }

        let mut selected_video = Vec::new();
        for cap in &cfg.videoCapabilities {
            let ct = cap.contentType.to_string();
            let enc = cap.encryptionScheme.as_ref().map(|s| s.to_string());
            let rob = cap.robustness.to_string();
            if rob.is_empty() &&
                is_supported_encryption_scheme(enc.as_deref()) &&
                can_play_capability(&ct)
            {
                selected_video.push(SelectedMediaCapability {
                    content_type: ct,
                    encryption_scheme: enc,
                    robustness: rob,
                });
            }
        }
        if !cfg.videoCapabilities.is_empty() && selected_video.is_empty() {
            continue;
        }

        return Ok(SelectedConfiguration {
            label: cfg.label.to_string(),
            init_data_types,
            audio_capabilities: selected_audio,
            video_capabilities: selected_video,
            distinctive_identifier: MediaKeysRequirement::Not_allowed,
            persistent_state: MediaKeysRequirement::Not_allowed,
            session_types: requested_sessions,
        });
    }

    Err(Error::NotSupported(Some(
        "None of the requested MediaKeySystemConfigurations are supported".to_owned(),
    )))
}

/// Base64url encode without padding (RFC 4648 §5) as mandated by W3C EME ClearKey.
pub(crate) fn base64url_encode_nopad(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
    }
    out
}

/// Base64url (or standard base64) decode, ignoring optional `=` padding.
pub(crate) fn base64url_decode(input: &str) -> Result<Vec<u8>, Error> {
    let trimmed = input.trim_end_matches('=');
    let mut vals = Vec::with_capacity(trimmed.len());
    for b in trimmed.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => {
                return Err(Error::Type(
                    c"Invalid base64url character in ClearKey payload".to_owned(),
                ));
            },
        };
        vals.push(v);
    }
    if vals.len() % 4 == 1 {
        return Err(Error::Type(
            c"Invalid base64url length in ClearKey payload".to_owned(),
        ));
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut i = 0;
    while i + 4 <= vals.len() {
        let n = ((vals[i] as u32) << 18) |
            ((vals[i + 1] as u32) << 12) |
            ((vals[i + 2] as u32) << 6) |
            (vals[i + 3] as u32);
        out.push(((n >> 16) & 0xFF) as u8);
        out.push(((n >> 8) & 0xFF) as u8);
        out.push((n & 0xFF) as u8);
        i += 4;
    }
    let rem = vals.len() - i;
    if rem == 2 {
        let n = ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12);
        out.push(((n >> 16) & 0xFF) as u8);
    } else if rem == 3 {
        let n = ((vals[i] as u32) << 18) |
            ((vals[i + 1] as u32) << 12) |
            ((vals[i + 2] as u32) << 6);
        out.push(((n >> 16) & 0xFF) as u8);
        out.push(((n >> 8) & 0xFF) as u8);
    }
    Ok(out)
}

/// Parse EME initialization data (`keyids`, `cenc`, `webm`) into raw key IDs.
pub(crate) fn parse_init_data(init_data_type: &str, init_data: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    if init_data.is_empty() {
        return Err(Error::Type(c"initData must not be empty".to_owned()));
    }
    match init_data_type {
        "keyids" => {
            let text = std::str::from_utf8(init_data)
                .map_err(|_| Error::Type(c"keyids initData must be valid UTF-8 JSON".to_owned()))?;
            let val: serde_json::Value = serde_json::from_str(text)
                .map_err(|_| Error::Type(c"keyids initData is not valid JSON".to_owned()))?;
            let kids_arr = val
                .get("kids")
                .and_then(|v| v.as_array())
                .ok_or_else(|| Error::Type(c"keyids JSON missing 'kids' array".to_owned()))?;
            if kids_arr.is_empty() {
                return Err(Error::Type(
                    c"keyids JSON 'kids' array must not be empty".to_owned(),
                ));
            }
            let mut kids = Vec::with_capacity(kids_arr.len());
            for item in kids_arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| Error::Type(c"kid entry must be a string".to_owned()))?;
                let decoded = base64url_decode(s)?;
                if decoded.is_empty() {
                    return Err(Error::Type(c"kid entry must not be empty".to_owned()));
                }
                kids.push(decoded);
            }
            Ok(kids)
        },
        "cenc" => parse_cenc_pssh(init_data),
        "webm" => {
            if init_data.len() > 64 {
                return Err(Error::Type(c"webm key ID exceeds 64 bytes".to_owned()));
            }
            Ok(vec![init_data.to_vec()])
        },
        _ => Err(Error::NotSupported(Some(format!(
            "Unsupported initDataType: {init_data_type}"
        )))),
    }
}

/// Parse one or more ISO/IEC 23001-7 `pssh` boxes from `cenc` initData.
fn parse_cenc_pssh(data: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    let mut offset = 0usize;
    let mut kids = Vec::new();
    while offset + 8 <= data.len() {
        let size = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        let box_type = &data[offset + 4..offset + 8];
        if box_type != b"pssh" || size < 32 || offset + size > data.len() {
            return Err(Error::Type(
                c"Invalid ISO BMFF pssh box in cenc initData".to_owned(),
            ));
        }
        let version = data[offset + 8];
        let mut cursor = offset + 12;
        // Skip 16-byte SystemID
        cursor += 16;
        if version == 1 {
            if cursor + 4 > offset + size {
                return Err(Error::Type(c"Truncated pssh v1 KID_count".to_owned()));
            }
            let kid_count = u32::from_be_bytes([
                data[cursor],
                data[cursor + 1],
                data[cursor + 2],
                data[cursor + 3],
            ]) as usize;
            cursor += 4;
            if cursor + kid_count.saturating_mul(16) > offset + size {
                return Err(Error::Type(c"Truncated pssh v1 KID list".to_owned()));
            }
            for _ in 0..kid_count {
                kids.push(data[cursor..cursor + 16].to_vec());
                cursor += 16;
            }
        } else if version == 0 {
            if cursor + 4 > offset + size {
                return Err(Error::Type(c"Truncated pssh v0 DataSize".to_owned()));
            }
            let data_size = u32::from_be_bytes([
                data[cursor],
                data[cursor + 1],
                data[cursor + 2],
                data[cursor + 3],
            ]) as usize;
            cursor += 4;
            if cursor + data_size > offset + size {
                return Err(Error::Type(c"Truncated pssh v0 Data".to_owned()));
            }
            if data_size >= 16 {
                kids.push(data[cursor..cursor + 16].to_vec());
            } else {
                // Fall back to SystemID if v0 payload has no KID bytes
                kids.push(data[offset + 12..offset + 28].to_vec());
            }
        } else {
            return Err(Error::Type(c"Unsupported pssh box version".to_owned()));
        }
        offset += size;
    }
    if offset != data.len() || kids.is_empty() {
        return Err(Error::Type(
            c"cenc initData did not contain valid pssh boxes".to_owned(),
        ));
    }
    Ok(kids)
}

/// Build the W3C ClearKey JSON license request payload (`{"kids":[...],"type":"temporary"}`).
pub(crate) fn build_license_request(kids: &[Vec<u8>], session_type: &str) -> Vec<u8> {
    let encoded_kids: Vec<serde_json::Value> = kids
        .iter()
        .map(|kid| serde_json::Value::String(base64url_encode_nopad(kid)))
        .collect();
    let payload = serde_json::json!({
        "kids": encoded_kids,
        "type": session_type,
    });
    payload.to_string().into_bytes()
}

/// Parse a W3C ClearKey JWK Set response (`update(response)`), returning `kid -> 16-byte AES-128 key`.
pub(crate) fn parse_clearkey_jwk_set(response: &[u8]) -> Result<HashMap<Vec<u8>, [u8; 16]>, Error> {
    if response.is_empty() {
        return Err(Error::Type(c"ClearKey response must not be empty".to_owned()));
    }
    let text = std::str::from_utf8(response)
        .map_err(|_| Error::Type(c"ClearKey response must be valid UTF-8 JSON".to_owned()))?;
    let val: serde_json::Value = serde_json::from_str(text)
        .map_err(|_| Error::Type(c"ClearKey response is not valid JSON".to_owned()))?;
    let keys_arr = val
        .get("keys")
        .and_then(|v| v.as_array())
        .ok_or_else(|| Error::Type(c"ClearKey JWK Set missing 'keys' array".to_owned()))?;
    if keys_arr.is_empty() {
        return Err(Error::Type(
            c"ClearKey JWK Set 'keys' array must not be empty".to_owned(),
        ));
    }

    let mut map = HashMap::with_capacity(keys_arr.len());
    for entry in keys_arr {
        let kty = entry
            .get("kty")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::Type(c"ClearKey JWK missing 'kty'".to_owned()))?;
        if kty != "oct" {
            return Err(Error::Type(
                c"ClearKey JWK 'kty' must be 'oct'".to_owned(),
            ));
        }
        let kid_str = entry
            .get("kid")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::Type(c"ClearKey JWK missing 'kid'".to_owned()))?;
        let k_str = entry
            .get("k")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::Type(c"ClearKey JWK missing 'k'".to_owned()))?;

        let kid = base64url_decode(kid_str)?;
        let key_bytes = base64url_decode(k_str)?;
        if kid.is_empty() {
            return Err(Error::Type(c"ClearKey JWK 'kid' must not be empty".to_owned()));
        }
        if key_bytes.len() != 16 {
            return Err(Error::Type(
                c"ClearKey JWK 'k' must be exactly 16 bytes (AES-128)".to_owned(),
            ));
        }
        let mut key = [0u8; 16];
        key.copy_from_slice(&key_bytes);
        map.insert(kid, key);
    }

    Ok(map)
}

// ============================================================================
// Pure-Rust FIPS-197 AES-128-CTR CENC Decryption
// ============================================================================

const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

#[inline]
fn xtime(x: u8) -> u8 {
    (x << 1) ^ if (x & 0x80) != 0 { 0x1b } else { 0 }
}

fn aes128_expand_key(key: &[u8; 16]) -> [[u8; 16]; 11] {
    let mut rk = [[0u8; 16]; 11];
    rk[0] = *key;
    for r in 1..=10 {
        let prev = rk[r - 1];
        let mut cur = [0u8; 16];
        cur[0] = prev[0] ^ SBOX[prev[13] as usize] ^ RCON[r - 1];
        cur[1] = prev[1] ^ SBOX[prev[14] as usize];
        cur[2] = prev[2] ^ SBOX[prev[15] as usize];
        cur[3] = prev[3] ^ SBOX[prev[12] as usize];
        for i in 4..16 {
            cur[i] = prev[i] ^ cur[i - 4];
        }
        rk[r] = cur;
    }
    rk
}

fn aes128_encrypt_block(rk: &[[u8; 16]; 11], input: &[u8; 16]) -> [u8; 16] {
    let mut s = *input;
    for i in 0..16 {
        s[i] ^= rk[0][i];
    }
    for round in 1..=10 {
        // SubBytes
        for b in &mut s {
            *b = SBOX[*b as usize];
        }
        // ShiftRows
        let t = s;
        s[1] = t[5];
        s[5] = t[9];
        s[9] = t[13];
        s[13] = t[1];

        s[2] = t[10];
        s[6] = t[14];
        s[10] = t[2];
        s[14] = t[6];

        s[3] = t[15];
        s[7] = t[3];
        s[11] = t[7];
        s[15] = t[11];

        // MixColumns (rounds 1..9)
        if round < 10 {
            for col in 0..4 {
                let c = col * 4;
                let a0 = s[c];
                let a1 = s[c + 1];
                let a2 = s[c + 2];
                let a3 = s[c + 3];
                let u = a0 ^ a1 ^ a2 ^ a3;
                s[c] ^= u ^ xtime(a0 ^ a1);
                s[c + 1] ^= u ^ xtime(a1 ^ a2);
                s[c + 2] ^= u ^ xtime(a2 ^ a3);
                s[c + 3] ^= u ^ xtime(a3 ^ a0);
            }
        }
        // AddRoundKey
        for i in 0..16 {
            s[i] ^= rk[round][i];
        }
    }
    s
}

/// Decrypt (or encrypt) a CENC AES-128-CTR sample using an 8-byte or 16-byte IV.
///
/// Follows ISO/IEC 23001-7: an 8-byte IV is placed in bytes `0..8` with an initial
/// 64-bit big-endian block counter of `0` in bytes `8..16`; a 16-byte IV is used directly.
pub fn decrypt_cenc_sample(key: &[u8; 16], iv: &[u8], data: &[u8]) -> Vec<u8> {
    let rk = aes128_expand_key(key);
    let mut counter = [0u8; 16];
    let copy_len = iv.len().min(16);
    counter[..copy_len].copy_from_slice(&iv[..copy_len]);

    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(16) {
        let keystream = aes128_encrypt_block(&rk, &counter);
        for (b, ks) in chunk.iter().zip(keystream.iter()) {
            out.push(b ^ ks);
        }
        // Increment big-endian 64-bit counter in bytes 8..16 (ISO/IEC 23001-7 §9.2)
        for i in (8..16).rev() {
            counter[i] = counter[i].wrapping_add(1);
            if counter[i] != 0 {
                break;
            }
        }
    }
    out
}
