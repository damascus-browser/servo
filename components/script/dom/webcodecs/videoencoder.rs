/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::HandleObject;
use script_bindings::callback::TracedCallback;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_weak_referenceable_dom_object_with_proto;
use script_bindings::trace::RootedTraceableBox;
use servo_media::codec::{
    CodecConfig, CodecInput, CodecOutput, H264Format, MAX_VIDEO_DIMENSION, RawColorInfo,
    RawColorMatrix, RawVideoFormat, RawVideoFrame, VideoCodec,
    VideoEncoderConfig as BackendVideoEncoderConfig,
};

use crate::dom::bindings::callback::ExceptionHandling;
use crate::dom::bindings::codegen::Bindings::EncodedVideoChunkBinding::EncodedVideoChunkType;
use crate::dom::bindings::codegen::Bindings::VideoColorSpaceBinding::VideoMatrixCoefficients;
use crate::dom::bindings::codegen::Bindings::VideoDecoderBinding::{
    CodecState, HardwareAcceleration, VideoDecoderConfig, WebCodecsErrorCallback,
};
use crate::dom::bindings::codegen::Bindings::VideoEncoderBinding::{
    AvcBitstreamFormat, AvcEncoderConfig, EncodedVideoChunkMetadata,
    EncodedVideoChunkOutputCallback, LatencyMode, VideoEncoderBitrateMode, VideoEncoderConfig,
    VideoEncoderEncodeOptions, VideoEncoderInit, VideoEncoderMethods, VideoEncoderSupport,
};
use crate::dom::bindings::codegen::Bindings::VideoFrameBinding::{AlphaOption, VideoPixelFormat};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::domexception::DOMException;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};
use crate::dom::webcodecs::codec::{self, CodecCore, CodecHost, PendingInput, parse_video_codec};
use crate::dom::webcodecs::encodedvideochunk::EncodedVideoChunk;
use crate::dom::webcodecs::videodecoder::new_array_buffer;
use crate::dom::webcodecs::videoframe::{VideoFrame, VideoFrameBuffer};

/// The largest bitrate, in bits per second, that the encoders are asked for.
const MAX_BITRATE: u64 = 1_000_000_000;

/// What is needed of a `VideoEncoderConfig` to describe the chunks that are encoded with it.
#[derive(Clone)]
struct OutputConfig {
    codec: String,
    width: u32,
    height: u32,
    display_width: Option<u32>,
    display_height: Option<u32>,
}

/// <https://w3c.github.io/webcodecs/#videoencoder-interface>
#[dom_struct]
pub(crate) struct VideoEncoder {
    eventtarget: EventTarget,
    core: CodecCore,
    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-output-callback-slot>
    #[ignore_malloc_size_of = "callback"]
    output_callback: TracedCallback<EncodedVideoChunkOutputCallback>,
    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-error-callback-slot>
    #[ignore_malloc_size_of = "callback"]
    error_callback: TracedCallback<WebCodecsErrorCallback>,
    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-active-encoder-config-slot>
    ///
    /// The configurations that outputs can still be produced for, with their identifiers:
    /// the last one is the active encoder configuration.
    #[no_trace]
    #[ignore_malloc_size_of = "plain data"]
    encoder_configs: DomRefCell<Vec<(u64, OutputConfig)>>,
    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-active-output-config-slot>
    ///
    /// The identifier of the configuration that was last reported to the output callback.
    active_output_config: Cell<Option<u64>>,
    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-active-orientation-slot>
    ///
    /// The `[[rotation]]` and `[[flip]]` of the first frame that was given to `encode()`.
    active_orientation: Cell<Option<(f64, bool)>>,
}

impl VideoEncoder {
    /// <https://w3c.github.io/webcodecs/#valid-videoencoderconfig>, followed by the mapping
    /// of the configuration to a configuration of the media backend, which is `None` if the
    /// User Agent can not provide a codec for the configuration.
    fn parse_config(
        config: &VideoEncoderConfig,
    ) -> Fallible<(Option<BackendVideoEncoderConfig>, OutputConfig)> {
        // Step 1. If codec is empty after stripping leading and trailing ASCII whitespace,
        // return false.
        let codec_string = config.codec.to_string();
        if codec_string.trim().is_empty() {
            return Err(Error::Type(c"codec must not be empty".to_owned()));
        }
        // Step 2. If width = 0 or height = 0, return false.
        if config.width == 0 || config.height == 0 {
            return Err(Error::Type(c"width and height must not be zero".to_owned()));
        }
        // Step 3. If displayWidth = 0 or displayHeight = 0, return false.
        if config.displayWidth == Some(0) || config.displayHeight == Some(0) {
            return Err(Error::Type(
                c"displayWidth and displayHeight must not be zero".to_owned(),
            ));
        }
        // Step 4. If bitrate = 0, return false.
        if config.bitrate == Some(0) {
            return Err(Error::Type(c"bitrate must not be zero".to_owned()));
        }

        let output_config = OutputConfig {
            codec: codec_string.clone(),
            width: config.width,
            height: config.height,
            display_width: config.displayWidth,
            display_height: config.displayHeight,
        };

        // <https://w3c.github.io/webcodecs/#check-configuration-support>
        let framerate = config.framerate.map(|framerate| *framerate);
        let scalability_mode = config
            .scalabilityMode
            .as_ref()
            .map(|scalability_mode| scalability_mode.to_string());
        let supported = config.width <= MAX_VIDEO_DIMENSION &&
            config.height <= MAX_VIDEO_DIMENSION &&
            config.bitrate.is_none_or(|bitrate| bitrate <= MAX_BITRATE) &&
            // The alpha channel can not be encoded.
            config.alpha == AlphaOption::Discard &&
            // Neither can more than one spatial or temporal layer,
            scalability_mode
                .as_deref()
                .is_none_or(|scalability_mode| scalability_mode == "L1T1") &&
            // nor frames with a quantizer that is chosen for every frame.
            config.bitrateMode != VideoEncoderBitrateMode::Quantizer &&
            framerate.is_none_or(|framerate| framerate > 0.0);
        let backend = parse_video_codec(&codec_string)
            .filter(|_| supported)
            // The encoders produce 8 bit 4:2:0 video, which is profile 0 of VP9, and one of
            // the Constrained Baseline, Main and High profiles of H.264.
            .filter(|parsed| match parsed.codec {
                VideoCodec::Vp8 => true,
                VideoCodec::Vp9 => parsed.vp9_profile == Some(0),
                VideoCodec::H264 => matches!(parsed.h264_profile, Some(66 | 77 | 100)),
            })
            // The AVC extension only applies to H.264.
            .filter(|parsed| config.avc.is_none() || parsed.codec == VideoCodec::H264)
            .map(|parsed| BackendVideoEncoderConfig {
                codec: parsed.codec,
                width: config.width,
                height: config.height,
                bitrate: config.bitrate,
                framerate,
                realtime: config.latencyMode == LatencyMode::Realtime,
                constant_bitrate: config.bitrateMode == VideoEncoderBitrateMode::Constant,
                h264_profile: parsed.h264_profile,
                h264_format: match config.avc.as_ref().map(|avc| avc.format) {
                    Some(AvcBitstreamFormat::Annexb) => H264Format::AnnexB,
                    Some(AvcBitstreamFormat::Avc) | None => H264Format::Avc,
                },
            });
        Ok((backend, output_config))
    }

    /// <https://w3c.github.io/webcodecs/#clone-configuration>
    fn clone_config(config: &VideoEncoderConfig) -> VideoEncoderConfig {
        VideoEncoderConfig {
            alpha: config.alpha,
            avc: config
                .avc
                .as_ref()
                .map(|avc| AvcEncoderConfig { format: avc.format }),
            bitrate: config.bitrate,
            bitrateMode: config.bitrateMode,
            codec: config.codec.clone(),
            contentHint: config.contentHint.clone(),
            displayHeight: config.displayHeight,
            displayWidth: config.displayWidth,
            framerate: config.framerate,
            hardwareAcceleration: config.hardwareAcceleration,
            height: config.height,
            latencyMode: config.latencyMode,
            scalabilityMode: config.scalabilityMode.clone(),
            width: config.width,
        }
    }
}

fn raw_video_format(format: VideoPixelFormat) -> RawVideoFormat {
    match format {
        VideoPixelFormat::I420 => RawVideoFormat::I420,
        VideoPixelFormat::I420A => RawVideoFormat::I420A,
        VideoPixelFormat::I422 => RawVideoFormat::I422,
        VideoPixelFormat::I444 => RawVideoFormat::I444,
        VideoPixelFormat::NV12 => RawVideoFormat::Nv12,
        VideoPixelFormat::RGBA => RawVideoFormat::Rgba,
        VideoPixelFormat::RGBX => RawVideoFormat::Rgbx,
        VideoPixelFormat::BGRA => RawVideoFormat::Bgra,
        VideoPixelFormat::BGRX => RawVideoFormat::Bgrx,
    }
}

impl CodecHost for VideoEncoder {
    fn core(&self) -> &CodecCore {
        &self.core
    }

    fn report_error(&self, cx: &mut JSContext, exception: &DOMException) {
        let _ = self
            .error_callback
            .root(cx)
            .Call__(cx, exception, ExceptionHandling::Report);
    }

    /// <https://w3c.github.io/webcodecs/#videoencoder-output-encodedvideochunks>
    fn handle_output(&self, cx: &mut JSContext, output: CodecOutput) {
        let CodecOutput::Chunk {
            chunk,
            config_id,
            description,
            ..
        } = output
        else {
            return;
        };
        let global = self.global();
        // Steps 1.1 and 1.2. Let chunk be a new EncodedVideoChunk constructed with the
        // data, type, timestamp and duration of output.
        let encoded_chunk = EncodedVideoChunk::new(
            cx,
            &global,
            None,
            if chunk.key {
                EncodedVideoChunkType::Key
            } else {
                EncodedVideoChunkType::Delta
            },
            chunk.timestamp,
            chunk.duration,
            Arc::new(chunk.data),
        );

        // Steps 1.3 to 1.5. Let outputConfig be a VideoDecoderConfig that describes output.
        // Step 1.6. If outputConfig and [[active output config]] are not equal
        // dictionaries, assign outputConfig to chunkMetadata.decoderConfig and to
        // [[active output config]].
        //
        // The metadata is rooted from the start, so that the configuration is never held
        // outside of it. Steps 1.7 and 1.8: neither temporal layers nor alpha are encoded.
        let mut metadata = RootedTraceableBox::new(EncodedVideoChunkMetadata {
            alphaSideData: None,
            decoderConfig: None,
            svc: None,
        });
        if self.active_output_config.get() != Some(config_id) {
            let output_config = {
                let mut configs = self.encoder_configs.borrow_mut();
                // No more outputs are produced for the configurations before this one.
                configs.retain(|(id, _)| *id >= config_id);
                configs
                    .iter()
                    .find(|(id, _)| *id == config_id)
                    .map(|(_, config)| config.clone())
            };
            if let Some(output_config) = output_config {
                let (rotation, flip) = self.active_orientation.get().unwrap_or((0.0, false));
                let description =
                    description.and_then(|description| new_array_buffer(cx, &description));
                metadata.decoderConfig = Some(VideoDecoderConfig {
                    codec: DOMString::from(output_config.codec),
                    codedHeight: Some(output_config.height),
                    codedWidth: Some(output_config.width),
                    colorSpace: None,
                    description,
                    displayAspectHeight: output_config.display_height,
                    displayAspectWidth: output_config.display_width,
                    flip,
                    hardwareAcceleration: HardwareAcceleration::No_preference,
                    optimizeForLatency: None,
                    rotation: Finite::wrap(rotation),
                });
                self.active_output_config.set(Some(config_id));
            }
        }
        // Step 1.9. Invoke [[output callback]] with chunk and chunkMetadata.
        let _ = self.output_callback.root(cx).Call__(
            cx,
            &encoded_chunk,
            &metadata,
            ExceptionHandling::Report,
        );
    }

    fn clear_configuration(&self) {
        // Set [[active encoder config]] to null.
        self.encoder_configs.borrow_mut().clear();
        // Set [[active output config]] to null.
        self.active_output_config.set(None);
        self.active_orientation.set(None);
    }
}

impl VideoEncoderMethods<crate::DomTypeHolder> for VideoEncoder {
    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-videoencoder>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        init: &VideoEncoderInit,
    ) -> DomRoot<Self> {
        // Steps 1 to 10. Let e be a new VideoEncoder object, with its internal slots
        // initialized from init.
        reflect_weak_referenceable_dom_object_with_proto(
            cx,
            Rc::new(Self {
                eventtarget: EventTarget::new_inherited(),
                core: CodecCore::new(),
                output_callback: init.output.clone(),
                error_callback: init.error.clone(),
                encoder_configs: DomRefCell::new(Vec::new()),
                active_output_config: Cell::new(None),
                active_orientation: Cell::new(None),
            }),
            global,
            proto,
        )
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-state>
    fn State(&self) -> CodecState {
        self.core.state()
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-encodequeuesize>
    fn EncodeQueueSize(&self) -> u32 {
        self.core.queue_size()
    }

    // https://w3c.github.io/webcodecs/#dom-videoencoder-ondequeue
    event_handler!(dequeue, GetOndequeue, SetOndequeue);

    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-configure>
    fn Configure(&self, cx: &mut JSContext, config: &VideoEncoderConfig) -> ErrorResult {
        // Step 1. If config is not a valid VideoEncoderConfig, throw a TypeError.
        let (backend, output_config) = Self::parse_config(config)?;
        // Step 2. If [[state]] is "closed", throw an InvalidStateError DOMException.
        // Step 3. Set [[state]] to "configured".
        // Step 5. Queue a control message to configure the encoder using config.
        let config_id = codec::configure(cx, self, backend.map(CodecConfig::VideoEncoder))?;
        // Step 4. Set [[active orientation]] to null.
        self.active_orientation.set(None);
        // Assign config to [[active encoder config]].
        self.encoder_configs
            .borrow_mut()
            .push((config_id, output_config));
        Ok(())
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-encode>
    fn Encode(
        &self,
        cx: &mut JSContext,
        frame: &VideoFrame,
        options: &VideoEncoderEncodeOptions,
    ) -> ErrorResult {
        // Step 1. If the value of frame's [[Detached]] internal slot is true, throw a
        // TypeError.
        let Some(resource) = frame.resource() else {
            return Err(Error::Type(c"The VideoFrame is closed".to_owned()));
        };
        // Step 2. If [[state]] is not "configured", throw an InvalidStateError.
        if self.core.state() != CodecState::Configured {
            return Err(Error::InvalidState(Some(
                "VideoEncoder is not configured".to_owned(),
            )));
        }
        let state = frame.state();
        // Step 3. If [[active orientation]] is not null and does not match frame's
        // [[rotation]] and [[flip]] throw a DataError.
        // Step 4. If [[active orientation]] is null, set it to frame's [[rotation]] and
        // [[flip]].
        let orientation = (state.rotation, state.flip);
        match self.active_orientation.get() {
            Some(active) if active != orientation => {
                return Err(Error::Data(Some(
                    "The orientation of the frame differs from the earlier frames".to_owned(),
                )));
            },
            Some(_) => {},
            None => self.active_orientation.set(Some(orientation)),
        }
        // Step 5. Let frameClone hold the result of running the Clone VideoFrame algorithm
        // with frame. The media resource is immutable, so that copying the visible part of
        // it is all that is needed of the clone.
        let is_rgb = matches!(
            state.format,
            VideoPixelFormat::RGBA |
                VideoPixelFormat::RGBX |
                VideoPixelFormat::BGRA |
                VideoPixelFormat::BGRX
        );
        let matrix = if is_rgb {
            Some(RawColorMatrix::Rgb)
        } else {
            match state.color_space.matrix {
                Some(VideoMatrixCoefficients::Bt709) => Some(RawColorMatrix::Bt709),
                Some(VideoMatrixCoefficients::Bt470bg | VideoMatrixCoefficients::Smpte170m) => {
                    Some(RawColorMatrix::Bt601)
                },
                Some(VideoMatrixCoefficients::Bt2020_ncl) => Some(RawColorMatrix::Bt2020),
                Some(VideoMatrixCoefficients::Rgb) | None => None,
            }
        };
        let color = matrix.map(|matrix| RawColorInfo {
            matrix,
            full_range: state.color_space.full_range.unwrap_or(is_rgb),
        });
        // Step 6. Increment [[encodeQueueSize]].
        // Step 7. Queue a control message to encode frameClone.
        let key_frame = options.keyFrame;
        codec::enqueue(
            cx,
            self,
            PendingInput {
                size: VideoFrameBuffer::byte_length(
                    state.format,
                    state.visible_rect.width,
                    state.visible_rect.height,
                ),
                create: Box::new(move || {
                    Some(CodecInput::VideoFrame {
                        frame: RawVideoFrame {
                            format: raw_video_format(state.format),
                            width: state.visible_rect.width,
                            height: state.visible_rect.height,
                            data: resource.cropped(state.visible_rect)?,
                            timestamp: state.timestamp,
                            duration: state.duration,
                            color,
                        },
                        key_frame,
                    })
                }),
            },
        );
        Ok(())
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-flush>
    fn Flush(&self, cx: &mut CurrentRealm) -> RootedPromise {
        codec::flush(self, cx)
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-reset>
    fn Reset(&self, cx: &mut JSContext) -> ErrorResult {
        // Step 1. If [[state]] is "closed", throw an InvalidStateError DOMException.
        // Step 2. Run the Reset VideoEncoder algorithm with an AbortError DOMException.
        codec::reset(cx, self, Error::Abort(None))
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-close>
    fn Close(&self, cx: &mut JSContext) -> ErrorResult {
        codec::close_method(cx, self)
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoencoder-isconfigsupported>
    fn IsConfigSupported(
        cx: &mut CurrentRealm,
        _global: &GlobalScope,
        config: &VideoEncoderConfig,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        // Step 1. If config is not a valid VideoEncoderConfig, return a promise rejected
        // with TypeError.
        let backend = match Self::parse_config(config) {
            Ok((backend, _)) => backend,
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };
        // Steps 3 and 4. Let supported be the result of running the Check Configuration
        // Support algorithm with config, and resolve the promise with a
        // VideoEncoderSupport.
        let supported = backend
            .is_some_and(|config| codec::backend_supports(&CodecConfig::VideoEncoder(config)));
        let support = VideoEncoderSupport {
            config: Some(Self::clone_config(config)),
            supported: Some(supported),
        };
        promise.resolve_native(cx, &support);
        promise
    }
}
