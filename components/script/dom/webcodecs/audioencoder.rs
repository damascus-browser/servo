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
    AudioCodec, AudioEncoderConfig as BackendAudioEncoderConfig, CodecConfig, CodecInput,
    CodecOutput, RawAudioData,
};

use crate::dom::bindings::callback::ExceptionHandling;
use crate::dom::bindings::codegen::Bindings::AudioDecoderBinding::AudioDecoderConfig;
use crate::dom::bindings::codegen::Bindings::AudioEncoderBinding::{
    AudioEncoderBitrateMode, AudioEncoderConfig, AudioEncoderInit, AudioEncoderMethods,
    AudioEncoderSupport, EncodedAudioChunkMetadata, EncodedAudioChunkOutputCallback,
    OpusBitstreamFormat, OpusEncoderConfig,
};
use crate::dom::bindings::codegen::Bindings::EncodedAudioChunkBinding::EncodedAudioChunkType;
use crate::dom::bindings::codegen::Bindings::VideoDecoderBinding::{
    CodecState, WebCodecsErrorCallback,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::domexception::DOMException;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};
use crate::dom::webcodecs::audiodata::AudioData;
use crate::dom::webcodecs::audiodecoder::MAX_SAMPLE_RATE;
use crate::dom::webcodecs::codec::{self, CodecCore, CodecHost, PendingInput, parse_audio_codec};
use crate::dom::webcodecs::encodedaudiochunk::EncodedAudioChunk;
use crate::dom::webcodecs::videodecoder::new_array_buffer;

/// The range of bitrates, in bits per second, that the Opus encoder accepts.
const OPUS_BITRATES: std::ops::RangeInclusive<u64> = 6_000..=510_000;

/// What is needed of an `AudioEncoderConfig` to describe the chunks that are encoded
/// with it.
#[derive(Clone)]
struct OutputConfig {
    codec: String,
    sample_rate: u32,
    number_of_channels: u32,
    /// Whether the chunks are described by a description.
    with_description: bool,
}

/// <https://w3c.github.io/webcodecs/#audioencoder-interface>
#[dom_struct]
pub(crate) struct AudioEncoder {
    eventtarget: EventTarget,
    core: CodecCore,
    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-output-callback-slot>
    #[ignore_malloc_size_of = "callback"]
    output_callback: TracedCallback<EncodedAudioChunkOutputCallback>,
    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-error-callback-slot>
    #[ignore_malloc_size_of = "callback"]
    error_callback: TracedCallback<WebCodecsErrorCallback>,
    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-active-encoder-config-slot>
    ///
    /// The configurations that outputs can still be produced for, with their identifiers:
    /// the last one is the active encoder configuration.
    #[no_trace]
    #[ignore_malloc_size_of = "plain data"]
    encoder_configs: DomRefCell<Vec<(u64, OutputConfig)>>,
    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-active-output-config-slot>
    ///
    /// The identifier of the configuration that was last reported to the output callback.
    active_output_config: Cell<Option<u64>>,
}

impl AudioEncoder {
    /// <https://w3c.github.io/webcodecs/#valid-audioencoderconfig>, followed by the mapping
    /// of the configuration to a configuration of the media backend, which is `None` if the
    /// User Agent can not provide a codec for the configuration.
    fn parse_config(
        config: &AudioEncoderConfig,
    ) -> Fallible<(Option<BackendAudioEncoderConfig>, OutputConfig)> {
        // Step 1. If codec is empty after stripping leading and trailing ASCII whitespace,
        // return false.
        let codec_string = config.codec.to_string();
        if codec_string.trim().is_empty() {
            return Err(Error::Type(c"codec must not be empty".to_owned()));
        }
        // Step 2. If the AudioEncoderConfig has a codec-specific extension and the
        // corresponding registration defines steps to check whether the extension is a
        // valid extension, return the result of running those steps.
        // <https://w3c.github.io/webcodecs/opus_codec_registration.html#valid-opusencoderconfig>
        if let Some(opus) = config.opus.as_ref() {
            // If frameDuration is not a valid frame duration, which is described by
            // section 2.1.4 of RFC 6716, return false.
            if !matches!(
                opus.frameDuration,
                2_500 | 5_000 | 10_000 | 20_000 | 40_000 | 60_000
            ) {
                return Err(Error::Type(
                    c"opus.frameDuration is not a valid Opus frame duration".to_owned(),
                ));
            }
            // If complexity is specified and not within the range of 0 and 10 inclusively,
            // return false.
            if opus.complexity.is_some_and(|complexity| complexity > 10) {
                return Err(Error::Type(
                    c"opus.complexity must be between 0 and 10".to_owned(),
                ));
            }
            // If packetlossperc is specified and not within the range of 0 and 100
            // inclusively, return false.
            if opus.packetlossperc > 100 {
                return Err(Error::Type(
                    c"opus.packetlossperc must be between 0 and 100".to_owned(),
                ));
            }
        }
        // Step 3. If sampleRate or numberOfChannels are equal to zero, return false.
        if config.sampleRate == 0 || config.numberOfChannels == 0 {
            return Err(Error::Type(
                c"sampleRate and numberOfChannels must not be zero".to_owned(),
            ));
        }

        let opus = config.opus.as_ref();
        let output_config = OutputConfig {
            codec: codec_string.clone(),
            sample_rate: config.sampleRate,
            number_of_channels: config.numberOfChannels,
            with_description: opus.is_some_and(|opus| opus.format == OpusBitstreamFormat::Ogg),
        };

        // <https://w3c.github.io/webcodecs/#check-configuration-support>
        let backend = parse_audio_codec(&codec_string)
            .filter(|codec| match codec {
                // Only the mono and stereo layouts of channel mapping family 0 are encoded.
                AudioCodec::Opus => {
                    config.numberOfChannels <= 2 &&
                        config.sampleRate <= MAX_SAMPLE_RATE &&
                        config
                            .bitrate
                            .is_none_or(|bitrate| OPUS_BITRATES.contains(&bitrate))
                },
            })
            .map(|codec| BackendAudioEncoderConfig {
                codec,
                sample_rate: config.sampleRate,
                channels: config.numberOfChannels,
                bitrate: config.bitrate,
                constant_bitrate: config.bitrateMode == AudioEncoderBitrateMode::Constant,
                frame_duration: opus.map(|opus| opus.frameDuration),
                complexity: opus.and_then(|opus| opus.complexity),
                packet_loss_percentage: opus.map_or(0, |opus| opus.packetlossperc),
                inband_fec: opus.is_some_and(|opus| opus.useinbandfec),
                dtx: opus.is_some_and(|opus| opus.usedtx),
            });
        Ok((backend, output_config))
    }

    /// <https://w3c.github.io/webcodecs/#clone-configuration>
    fn clone_config(config: &AudioEncoderConfig) -> AudioEncoderConfig {
        AudioEncoderConfig {
            bitrate: config.bitrate,
            bitrateMode: config.bitrateMode,
            codec: config.codec.clone(),
            numberOfChannels: config.numberOfChannels,
            opus: config.opus.as_ref().map(|opus| OpusEncoderConfig {
                complexity: opus.complexity,
                format: opus.format,
                frameDuration: opus.frameDuration,
                packetlossperc: opus.packetlossperc,
                usedtx: opus.usedtx,
                useinbandfec: opus.useinbandfec,
            }),
            sampleRate: config.sampleRate,
        }
    }
}

impl CodecHost for AudioEncoder {
    fn core(&self) -> &CodecCore {
        &self.core
    }

    fn report_error(&self, cx: &mut JSContext, exception: &DOMException) {
        let _ = self
            .error_callback
            .root(cx)
            .Call__(cx, exception, ExceptionHandling::Report);
    }

    /// <https://w3c.github.io/webcodecs/#audioencoder-output-encodedaudiochunks>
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
        // Steps 1.1 and 1.2. Let chunk be a new EncodedAudioChunk constructed with the
        // data, type, timestamp and duration of output.
        let encoded_chunk = EncodedAudioChunk::new(
            cx,
            &global,
            None,
            if chunk.key {
                EncodedAudioChunkType::Key
            } else {
                EncodedAudioChunkType::Delta
            },
            chunk.timestamp,
            chunk.duration,
            Arc::new(chunk.data),
        );

        // Steps 1.3 to 1.5. Let outputConfig be a new AudioDecoderConfig that describes
        // output.
        // Step 1.6. If outputConfig and [[active output config]] are not equal
        // dictionaries, assign outputConfig to chunkMetadata.decoderConfig and to
        // [[active output config]].
        //
        // The metadata is rooted from the start, so that the configuration is never held
        // outside of it.
        let mut metadata = RootedTraceableBox::new(EncodedAudioChunkMetadata {
            decoderConfig: None,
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
                let description = description
                    .filter(|_| output_config.with_description)
                    .and_then(|description| new_array_buffer(cx, &description));
                metadata.decoderConfig = Some(AudioDecoderConfig {
                    codec: DOMString::from(output_config.codec),
                    description,
                    numberOfChannels: output_config.number_of_channels,
                    sampleRate: output_config.sample_rate,
                });
                self.active_output_config.set(Some(config_id));
            }
        }
        // Step 1.7. Invoke [[output callback]] with chunk and chunkMetadata.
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
    }
}

impl AudioEncoderMethods<crate::DomTypeHolder> for AudioEncoder {
    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-audioencoder>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        init: &AudioEncoderInit,
    ) -> DomRoot<Self> {
        // Steps 1 to 10. Let e be a new AudioEncoder object, with its internal slots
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
            }),
            global,
            proto,
        )
    }

    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-state>
    fn State(&self) -> CodecState {
        self.core.state()
    }

    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-encodequeuesize>
    fn EncodeQueueSize(&self) -> u32 {
        self.core.queue_size()
    }

    // https://w3c.github.io/webcodecs/#dom-audioencoder-ondequeue
    event_handler!(dequeue, GetOndequeue, SetOndequeue);

    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-configure>
    fn Configure(&self, cx: &mut JSContext, config: &AudioEncoderConfig) -> ErrorResult {
        // Step 1. If config is not a valid AudioEncoderConfig, throw a TypeError.
        let (backend, output_config) = Self::parse_config(config)?;
        // Step 2. If [[state]] is "closed", throw an InvalidStateError DOMException.
        // Step 3. Set [[state]] to "configured".
        // Step 4. Queue a control message to configure the encoder using config.
        let config_id = codec::configure(cx, self, backend.map(CodecConfig::AudioEncoder))?;
        // Assign config to [[active encoder config]].
        self.encoder_configs
            .borrow_mut()
            .push((config_id, output_config));
        Ok(())
    }

    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-encode>
    fn Encode(&self, cx: &mut JSContext, data: &AudioData) -> ErrorResult {
        // Step 1. If the value of data's [[Detached]] internal slot is true, throw a
        // TypeError.
        let Some(resource) = data.resource() else {
            return Err(Error::Type(c"The AudioData is closed".to_owned()));
        };
        // Step 2. If [[state]] is not "configured", throw an InvalidStateError.
        if self.core.state() != CodecState::Configured {
            return Err(Error::InvalidState(Some(
                "AudioEncoder is not configured".to_owned(),
            )));
        }
        // Step 3. Let dataClone hold the result of running the Clone AudioData algorithm
        // with data. The media resource is immutable, so that referencing it is enough.
        // Step 4. Increment [[encodeQueueSize]].
        // Step 5. Queue a control message to encode dataClone.
        let timestamp = data.timestamp();
        codec::enqueue(
            cx,
            self,
            PendingInput {
                size: resource.number_of_frames as usize *
                    resource.number_of_channels as usize *
                    std::mem::size_of::<f32>(),
                create: Box::new(move || {
                    Some(CodecInput::AudioData(RawAudioData {
                        sample_rate: resource.sample_rate.round() as u32,
                        channels: resource.number_of_channels,
                        samples: resource.to_interleaved_f32(),
                        timestamp,
                    }))
                }),
            },
        );
        Ok(())
    }

    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-flush>
    fn Flush(&self, cx: &mut CurrentRealm) -> RootedPromise {
        codec::flush(self, cx)
    }

    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-reset>
    fn Reset(&self, cx: &mut JSContext) -> ErrorResult {
        // Step 1. If [[state]] is "closed", throw an InvalidStateError DOMException.
        // Step 2. Run the Reset AudioEncoder algorithm with an AbortError DOMException.
        codec::reset(cx, self, Error::Abort(None))
    }

    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-close>
    fn Close(&self, cx: &mut JSContext) -> ErrorResult {
        codec::close_method(cx, self)
    }

    /// <https://w3c.github.io/webcodecs/#dom-audioencoder-isconfigsupported>
    fn IsConfigSupported(
        cx: &mut CurrentRealm,
        _global: &GlobalScope,
        config: &AudioEncoderConfig,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        // Step 1. If config is not a valid AudioEncoderConfig, return a promise rejected
        // with TypeError.
        let backend = match Self::parse_config(config) {
            Ok((backend, _)) => backend,
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };
        // Steps 3 and 4. Let supported be the result of running the Check Configuration
        // Support algorithm with config, and resolve the promise with an
        // AudioEncoderSupport.
        let supported = backend
            .is_some_and(|config| codec::backend_supports(&CodecConfig::AudioEncoder(config)));
        let support = AudioEncoderSupport {
            config: Some(Self::clone_config(config)),
            supported: Some(supported),
        };
        promise.resolve_native(cx, &support);
        promise
    }
}
