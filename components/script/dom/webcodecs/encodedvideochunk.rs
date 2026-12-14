/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto};

use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::EncodedVideoChunkBinding::{
    EncodedVideoChunkInit, EncodedVideoChunkMethods, EncodedVideoChunkType,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, ErrorResult};
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;
use crate::dom::webcodecs::{buffer_source_byte_length, with_buffer_source_bytes_mut};

/// <https://w3c.github.io/webcodecs/#encodedvideochunk-interface>
#[dom_struct]
pub(crate) struct EncodedVideoChunk {
    reflector_: Reflector,
    /// <https://w3c.github.io/webcodecs/#dom-encodedvideochunk-internal-data-slot>
    #[no_trace]
    #[conditional_malloc_size_of]
    data: Arc<Vec<u8>>,
    /// <https://w3c.github.io/webcodecs/#dom-encodedvideochunk-type-slot>
    type_: EncodedVideoChunkType,
    /// <https://w3c.github.io/webcodecs/#dom-encodedvideochunk-timestamp-slot>
    timestamp: i64,
    /// <https://w3c.github.io/webcodecs/#dom-encodedvideochunk-duration-slot>
    duration: Option<u64>,
}

impl EncodedVideoChunk {
    fn new_inherited(
        type_: EncodedVideoChunkType,
        timestamp: i64,
        duration: Option<u64>,
        data: Arc<Vec<u8>>,
    ) -> Self {
        Self {
            reflector_: Reflector::new(),
            data,
            type_,
            timestamp,
            duration,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        type_: EncodedVideoChunkType,
        timestamp: i64,
        duration: Option<u64>,
        data: Arc<Vec<u8>>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(type_, timestamp, duration, data)),
            global,
            proto,
        )
    }

    pub(crate) fn data(&self) -> Arc<Vec<u8>> {
        self.data.clone()
    }

    pub(crate) fn is_key(&self) -> bool {
        self.type_ == EncodedVideoChunkType::Key
    }

    pub(crate) fn timestamp(&self) -> i64 {
        self.timestamp
    }

    pub(crate) fn duration(&self) -> Option<u64> {
        self.duration
    }
}

impl EncodedVideoChunkMethods<crate::DomTypeHolder> for EncodedVideoChunk {
    /// <https://w3c.github.io/webcodecs/#dom-encodedvideochunk-encodedvideochunk>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        init: &EncodedVideoChunkInit,
    ) -> DomRoot<Self> {
        // Step 3. Let chunk be a new EncodedVideoChunk object, initialized with a copy of
        // init.data, init.type, init.timestamp and init.duration.
        let data = get_buffer_source_slice(&init.data, cx.no_gc()).to_vec();
        Self::new(
            cx,
            global,
            proto,
            init.type_,
            init.timestamp,
            init.duration,
            Arc::new(data),
        )
    }

    /// <https://w3c.github.io/webcodecs/#dom-encodedvideochunk-type>
    fn Type(&self) -> EncodedVideoChunkType {
        self.type_
    }

    /// <https://w3c.github.io/webcodecs/#dom-encodedvideochunk-timestamp>
    fn Timestamp(&self) -> i64 {
        self.timestamp
    }

    /// <https://w3c.github.io/webcodecs/#dom-encodedvideochunk-duration>
    fn GetDuration(&self) -> Option<u64> {
        self.duration
    }

    /// <https://w3c.github.io/webcodecs/#dom-encodedvideochunk-bytelength>
    fn ByteLength(&self) -> u32 {
        self.data.len() as u32
    }

    /// <https://w3c.github.io/webcodecs/#dom-encodedvideochunk-copyto>
    fn CopyTo(
        &self,
        cx: &mut JSContext,
        mut destination: ArrayBufferViewOrArrayBuffer,
    ) -> ErrorResult {
        // Step 1. If the [[byte length]] of this EncodedVideoChunk is greater than in
        // destination, throw a TypeError.
        if self.data.len() > buffer_source_byte_length(&destination) {
            return Err(Error::Type(
                c"destination is smaller than the chunk's byteLength".to_owned(),
            ));
        }
        // Step 2. Copy the [[internal data]] into destination.
        with_buffer_source_bytes_mut(&mut destination, cx.no_gc(), |bytes| {
            bytes[..self.data.len()].copy_from_slice(&self.data);
        });
        Ok(())
    }
}
