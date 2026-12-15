/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::JSObject;
use js::realm::CurrentRealm;
use js::rust::HandleObject;
use js::typedarray::ArrayBufferU8;
use script_bindings::callback::TracedCallback;
use script_bindings::reflector::reflect_weak_referenceable_dom_object_with_proto;
use script_bindings::trace::RootedTraceableBox;
use servo_media::codec::{
    CodecConfig, CodecInput, CodecOutput, EncodedChunk, MAX_VIDEO_DIMENSION, RawColorMatrix,
    RawVideoFormat, VideoDecoderConfig as BackendVideoDecoderConfig,
};

use crate::dom::bindings::buffer_source::{create_buffer_source, get_buffer_source_slice};
use crate::dom::bindings::callback::ExceptionHandling;
use crate::dom::bindings::codegen::Bindings::VideoColorSpaceBinding::{
    VideoColorPrimaries, VideoMatrixCoefficients, VideoTransferCharacteristics,
};
use crate::dom::bindings::codegen::Bindings::VideoDecoderBinding::{
    CodecState, VideoDecoderConfig, VideoDecoderInit, VideoDecoderMethods, VideoDecoderSupport,
    VideoFrameOutputCallback, WebCodecsErrorCallback,
};
use crate::dom::bindings::codegen::Bindings::VideoFrameBinding::VideoPixelFormat;
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::domexception::DOMException;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};
use crate::dom::webcodecs::codec::{self, CodecCore, CodecHost, PendingInput, parse_video_codec};
use crate::dom::webcodecs::encodedvideochunk::EncodedVideoChunk;
use crate::dom::webcodecs::videocolorspace::ColorSpace;
use crate::dom::webcodecs::videoframe::{VideoFrame, VideoFrameBuffer};

/// <https://w3c.github.io/webcodecs/#videodecoder-interface>
#[dom_struct]
pub(crate) struct VideoDecoder {
    eventtarget: EventTarget,
    core: CodecCore,
    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-output-callback-slot>
    #[ignore_malloc_size_of = "callback"]
    output_callback: TracedCallback<VideoFrameOutputCallback>,
    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-error-callback-slot>
    #[ignore_malloc_size_of = "callback"]
    error_callback: TracedCallback<WebCodecsErrorCallback>,
    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-key-chunk-required-slot>
    key_chunk_required: Cell<bool>,
    /// The colour space of the active configuration, which overrides the colour space that
    /// is detected in the bitstream.
    #[no_trace]
    #[ignore_malloc_size_of = "plain data"]
    color_space_override: Cell<Option<ColorSpace>>,
}

/// The result of checking a `VideoDecoderConfig`.
struct ParsedConfig {
    /// `None` if the User Agent can not provide a codec for the configuration.
    backend: Option<BackendVideoDecoderConfig>,
    color_space: Option<ColorSpace>,
}

impl VideoDecoder {
    /// <https://w3c.github.io/webcodecs/#valid-videodecoderconfig>, followed by the mapping
    /// of the configuration to a configuration of the media backend.
    fn parse_config(cx: &mut JSContext, config: &VideoDecoderConfig) -> Fallible<ParsedConfig> {
        // Step 1. If codec is empty after stripping leading and trailing ASCII whitespace,
        // return false.
        let codec = config.codec.to_string();
        if codec.trim().is_empty() {
            return Err(Error::Type(c"codec must not be empty".to_owned()));
        }
        // Step 2. If one of codedWidth or codedHeight is provided but the other isn't,
        // return false.
        // Step 3. If codedWidth = 0 or codedHeight = 0, return false.
        match (config.codedWidth, config.codedHeight) {
            (None, None) => {},
            (Some(width), Some(height)) if width > 0 && height > 0 => {},
            _ => {
                return Err(Error::Type(
                    c"codedWidth and codedHeight must be given together and not be zero".to_owned(),
                ));
            },
        }
        // Step 4. If one of displayAspectWidth or displayAspectHeight is provided but the
        // other isn't, return false.
        // Step 5. If displayAspectWidth = 0 or displayAspectHeight = 0, return false.
        match (config.displayAspectWidth, config.displayAspectHeight) {
            (None, None) => {},
            (Some(width), Some(height)) if width > 0 && height > 0 => {},
            _ => {
                return Err(Error::Type(
                    c"displayAspectWidth and displayAspectHeight must be given together and \
                      not be zero"
                        .to_owned(),
                ));
            },
        }
        // Step 6. If description is [detached], return false.
        let description = config
            .description
            .as_ref()
            .map(|description| get_buffer_source_slice(description, cx.no_gc()).to_vec());
        let color_space = config
            .colorSpace
            .as_ref()
            .map(ColorSpace::try_from)
            .transpose()?;

        // <https://w3c.github.io/webcodecs/#check-configuration-support>
        // Frames beyond a size are not decoded.
        let has_supported_size = config
            .codedWidth
            .is_none_or(|width| width <= MAX_VIDEO_DIMENSION) &&
            config
                .codedHeight
                .is_none_or(|height| height <= MAX_VIDEO_DIMENSION);
        let backend = parse_video_codec(&codec)
            .filter(|_| has_supported_size)
            .map(|parsed| BackendVideoDecoderConfig {
                codec: parsed.codec,
                coded_width: config.codedWidth,
                coded_height: config.codedHeight,
                description: description.filter(|description| !description.is_empty()),
            });
        Ok(ParsedConfig {
            backend,
            color_space,
        })
    }

    /// <https://w3c.github.io/webcodecs/#clone-configuration>
    fn clone_config(cx: &mut JSContext, config: &VideoDecoderConfig) -> VideoDecoderConfig {
        let description = config.description.as_ref().and_then(|description| {
            let bytes = get_buffer_source_slice(description, cx.no_gc()).to_vec();
            new_array_buffer(cx, &bytes)
        });
        VideoDecoderConfig {
            codec: config.codec.clone(),
            codedHeight: config.codedHeight,
            codedWidth: config.codedWidth,
            colorSpace: config.colorSpace.as_ref().and_then(|color_space| {
                ColorSpace::try_from(color_space)
                    .ok()
                    .map(ColorSpace::to_init)
            }),
            description,
            displayAspectHeight: config.displayAspectHeight,
            displayAspectWidth: config.displayAspectWidth,
            flip: config.flip,
            hardwareAcceleration: config.hardwareAcceleration,
            optimizeForLatency: config.optimizeForLatency,
            rotation: config.rotation,
        }
    }
}

/// Creates an `ArrayBuffer` with a copy of `bytes`, as a `BufferSource`.
pub(crate) fn new_array_buffer(
    cx: &mut JSContext,
    bytes: &[u8],
) -> Option<ArrayBufferViewOrArrayBuffer> {
    rooted!(&in(cx) let mut object = ptr::null_mut::<JSObject>());
    create_buffer_source::<ArrayBufferU8>(cx, bytes, object.handle_mut())
        .ok()
        .map(ArrayBufferViewOrArrayBuffer::ArrayBuffer)
}

impl CodecHost for VideoDecoder {
    fn core(&self) -> &CodecCore {
        &self.core
    }

    fn report_error(&self, cx: &mut JSContext, exception: &DOMException) {
        let _ = self
            .error_callback
            .root(cx)
            .Call__(cx, exception, ExceptionHandling::Report);
    }

    /// <https://w3c.github.io/webcodecs/#videodecoder-output-videoframes>
    fn handle_output(&self, cx: &mut JSContext, output: CodecOutput) {
        let CodecOutput::VideoFrame(frame) = output else {
            return;
        };
        if frame.format != RawVideoFormat::I420 ||
            frame.data.len() !=
                VideoFrameBuffer::byte_length(
                    VideoPixelFormat::I420,
                    frame.width,
                    frame.height,
                )
        {
            return;
        }
        // Step 1.1. Let colorSpace be the VideoColorSpace for output as detected by the
        // codec implementation. If no such VideoColorSpace is detected, let colorSpace be
        // undefined.
        // Step 1.2. If the colorSpace of the active decoder config is given, it overrides
        // the detected colour space.
        let detected = frame.color.map(|color| {
            let (primaries, transfer, matrix) = match color.matrix {
                RawColorMatrix::Rgb => (
                    VideoColorPrimaries::Bt709,
                    VideoTransferCharacteristics::Iec61966_2_1,
                    VideoMatrixCoefficients::Rgb,
                ),
                RawColorMatrix::Bt709 => (
                    VideoColorPrimaries::Bt709,
                    VideoTransferCharacteristics::Bt709,
                    VideoMatrixCoefficients::Bt709,
                ),
                RawColorMatrix::Bt601 => (
                    VideoColorPrimaries::Smpte170m,
                    VideoTransferCharacteristics::Smpte170m,
                    VideoMatrixCoefficients::Smpte170m,
                ),
                RawColorMatrix::Bt2020 => (
                    VideoColorPrimaries::Bt2020,
                    VideoTransferCharacteristics::Bt709,
                    VideoMatrixCoefficients::Bt2020_ncl,
                ),
            };
            ColorSpace {
                primaries: Some(primaries),
                transfer: Some(transfer),
                matrix: Some(matrix),
                full_range: Some(color.full_range),
            }
        });
        let color_space = self.color_space_override.get().or(detected);

        // Step 1.4 and 1.5. Let frame be the result of running the Create a VideoFrame
        // algorithm with output, timestamp, duration and colorSpace.
        let resource = Arc::new(VideoFrameBuffer {
            format: VideoPixelFormat::I420,
            coded_width: frame.width,
            coded_height: frame.height,
            data: frame.data,
        });
        let video_frame = VideoFrame::new_from_resource(
            cx,
            &self.global(),
            resource,
            frame.timestamp,
            frame.duration,
            color_space,
        );
        // Step 1.6. Invoke [[output callback]] with frame.
        let _ = self
            .output_callback
            .root(cx)
            .Call__(cx, &video_frame, ExceptionHandling::Report);
    }
}

impl VideoDecoderMethods<crate::DomTypeHolder> for VideoDecoder {
    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-videodecoder>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        init: &VideoDecoderInit,
    ) -> DomRoot<Self> {
        // Steps 1 to 10. Let d be a new VideoDecoder object, with its internal slots
        // initialized from init.
        reflect_weak_referenceable_dom_object_with_proto(
            cx,
            Rc::new(Self {
                eventtarget: EventTarget::new_inherited(),
                core: CodecCore::new(),
                output_callback: init.output.clone(),
                error_callback: init.error.clone(),
                key_chunk_required: Cell::new(false),
                color_space_override: Cell::new(None),
            }),
            global,
            proto,
        )
    }

    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-state>
    fn State(&self) -> CodecState {
        self.core.state()
    }

    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-decodequeuesize>
    fn DecodeQueueSize(&self) -> u32 {
        self.core.queue_size()
    }

    // https://w3c.github.io/webcodecs/#dom-videodecoder-ondequeue
    event_handler!(dequeue, GetOndequeue, SetOndequeue);

    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-configure>
    fn Configure(&self, cx: &mut JSContext, config: &VideoDecoderConfig) -> ErrorResult {
        // Step 1. If config is not a valid VideoDecoderConfig, throw a TypeError.
        let parsed = Self::parse_config(cx, config)?;
        // Step 2. If [[state]] is "closed", throw an InvalidStateError DOMException.
        // Step 3. Set [[state]] to "configured".
        // Step 5. Queue a control message to configure the decoder with config.
        codec::configure(cx, self, parsed.backend.map(CodecConfig::VideoDecoder))?;
        // Step 4. Set [[key chunk required]] to true.
        self.key_chunk_required.set(true);
        self.color_space_override.set(parsed.color_space);
        Ok(())
    }

    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-decode>
    fn Decode(&self, cx: &mut JSContext, chunk: &EncodedVideoChunk) -> ErrorResult {
        // Step 1. If [[state]] is not "configured", throw an InvalidStateError.
        if self.core.state() != CodecState::Configured {
            return Err(Error::InvalidState(Some(
                "VideoDecoder is not configured".to_owned(),
            )));
        }
        // Step 2. If [[key chunk required]] is true:
        if self.key_chunk_required.get() {
            // Step 2.1. If chunk.type is not key, throw a DataError.
            if !chunk.is_key() {
                return Err(Error::Data(Some(
                    "A key chunk is required after configure() and flush()".to_owned(),
                )));
            }
            // Step 2.3. Otherwise, assign false to [[key chunk required]].
            self.key_chunk_required.set(false);
        }
        // Step 3. Increment [[decodeQueueSize]].
        // Step 4. Queue a control message to decode the chunk.
        let data = chunk.data();
        let (key, timestamp, duration) = (chunk.is_key(), chunk.timestamp(), chunk.duration());
        codec::enqueue(
            cx,
            self,
            PendingInput {
                size: data.len(),
                create: Box::new(move || {
                    Some(CodecInput::Chunk(EncodedChunk {
                        data: data.to_vec(),
                        key,
                        timestamp,
                        duration,
                    }))
                }),
            },
        );
        Ok(())
    }

    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-flush>
    fn Flush(&self, cx: &mut CurrentRealm) -> RootedPromise {
        // Step 2. Set [[key chunk required]] to true.
        if self.core.state() == CodecState::Configured {
            self.key_chunk_required.set(true);
        }
        codec::flush(self, cx)
    }

    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-reset>
    fn Reset(&self, cx: &mut JSContext) -> ErrorResult {
        // Step 1. If [[state]] is "closed", throw an InvalidStateError DOMException.
        // Step 2. Run the Reset VideoDecoder algorithm with an AbortError DOMException.
        codec::reset(cx, self, Error::Abort(None))
    }

    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-close>
    fn Close(&self, cx: &mut JSContext) -> ErrorResult {
        codec::close_method(cx, self)
    }

    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-isconfigsupported>
    fn IsConfigSupported(
        cx: &mut CurrentRealm,
        _global: &GlobalScope,
        config: &VideoDecoderConfig,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        // Step 1. If config is not a valid VideoDecoderConfig, return a promise rejected
        // with TypeError.
        let parsed = match Self::parse_config(cx, config) {
            Ok(parsed) => parsed,
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };
        // Steps 3 and 4. Let supported be the result of running the Check Configuration
        // Support algorithm with config, and resolve the promise with a VideoDecoderSupport.
        let supported = parsed
            .backend
            .is_some_and(|config| codec::backend_supports(&CodecConfig::VideoDecoder(config)));
        let support = RootedTraceableBox::new(VideoDecoderSupport {
            config: Some(Self::clone_config(cx, config)),
            supported: Some(supported),
        });
        promise.resolve_native(cx, &support);
        promise
    }
}
