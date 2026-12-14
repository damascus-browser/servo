/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! <https://w3c.github.io/webcodecs/>

use js::context::NoGC;

use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;

pub(crate) mod audiodata;
pub(crate) mod audiodecoder;
pub(crate) mod audioencoder;
pub(crate) mod codec;
pub(crate) mod encodedaudiochunk;
pub(crate) mod encodedvideochunk;
pub(crate) mod imagedecoder;
pub(crate) mod imagetrack;
pub(crate) mod imagetracklist;
pub(crate) mod videocolorspace;
pub(crate) mod videodecoder;
pub(crate) mod videoencoder;
pub(crate) mod videoframe;

/// The length in bytes of a `BufferSource`.
pub(crate) fn buffer_source_byte_length(source: &ArrayBufferViewOrArrayBuffer) -> usize {
    match source {
        ArrayBufferViewOrArrayBuffer::ArrayBufferView(view) => view.len(),
        ArrayBufferViewOrArrayBuffer::ArrayBuffer(buffer) => buffer.len(),
    }
}

/// Runs `f` with the bytes referenced by a destination `BufferSource`.
pub(crate) fn with_buffer_source_bytes_mut<R>(
    destination: &mut ArrayBufferViewOrArrayBuffer,
    no_gc: &NoGC,
    f: impl FnOnce(&mut [u8]) -> R,
) -> R {
    let bytes = match destination {
        ArrayBufferViewOrArrayBuffer::ArrayBufferView(view) => view.as_mut_slice_safe(no_gc),
        ArrayBufferViewOrArrayBuffer::ArrayBuffer(buffer) => buffer.as_mut_slice_safe(no_gc),
    };
    f(bytes.unwrap_or(&mut []))
}
