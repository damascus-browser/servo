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
use script_bindings::reflector::reflect_weak_referenceable_dom_object_with_proto;
use script_bindings::trace::RootedTraceableBox;
use servo_media::codec::{
    AudioCodec, AudioDecoderConfig as BackendAudioDecoderConfig, CodecConfig, CodecInput,
    CodecOutput, EncodedChunk,
};

use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::callback::ExceptionHandling;
use crate::dom::bindings::codegen::Bindings::AudioDataBinding::AudioSampleFormat;
use crate::dom::bindings::codegen::Bindings::AudioDecoderBinding::{
    AudioDataOutputCallback, AudioDecoderConfig, AudioDecoderInit, AudioDecoderMethods,
    AudioDecoderSupport,
};
use crate::dom::bindings::codegen::Bindings::VideoDecoderBinding::{
    CodecState, WebCodecsErrorCallback,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::domexception::DOMException;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};
use crate::dom::webcodecs::audiodata::{AudioBufferResource, AudioData};
use crate::dom::webcodecs::codec::{self, CodecCore, CodecHost, PendingInput, parse_audio_codec};
use crate::dom::webcodecs::encodedaudiochunk::EncodedAudioChunk;
use crate::dom::webcodecs::videodecoder::new_array_buffer;

/// The largest sample rate that decoded audio is converted to.
pub(crate) const MAX_SAMPLE_RATE: u32 = 384_000;

/// Whether `description` is an Opus identification header that the decoder can be set up
/// with: one that uses channel mapping family 0, which is mono or stereo.
/// <https://www.rfc-editor.org/rfc/rfc7845#section-5.1>
fn is_supported_opus_identification_header(description: &[u8]) -> bool {
    description.len() >= 19 &&
        description.starts_with(b"OpusHead") &&
        matches!(description[9], 1 | 2) &&
        description[18] == 0
}

/// <https://w3c.github.io/webcodecs/#audiodecoder-interface>
#[dom_struct]
pub(crate) struct AudioDecoder {
    eventtarget: EventTarget,
    core: CodecCore,
    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-output-callback-slot>
    #[ignore_malloc_size_of = "callback"]
    output_callback: TracedCallback<AudioDataOutputCallback>,
    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-error-callback-slot>
    #[ignore_malloc_size_of = "callback"]
    error_callback: TracedCallback<WebCodecsErrorCallback>,
    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-key-chunk-required-slot>
    key_chunk_required: Cell<bool>,
}

impl AudioDecoder {
    /// <https://w3c.github.io/webcodecs/#valid-audiodecoderconfig>, followed by the mapping
    /// of the configuration to a configuration of the media backend, which is `None` if the
    /// User Agent can not provide a codec for the configuration.
    fn parse_config(
        cx: &mut JSContext,
        config: &AudioDecoderConfig,
    ) -> Fallible<Option<BackendAudioDecoderConfig>> {
        // Step 1. If codec is empty after stripping leading and trailing ASCII whitespace,
        // return false.
        let codec = config.codec.to_string();
        if codec.trim().is_empty() {
            return Err(Error::Type(c"codec must not be empty".to_owned()));
        }
        // Step 2. If description is [detached], return false.
        let description = config
            .description
            .as_ref()
            .map(|description| get_buffer_source_slice(description, cx.no_gc()).to_vec())
            .filter(|description| !description.is_empty());
        // Step 3. If sampleRate or numberOfChannels are equal to zero, return false.
        if config.sampleRate == 0 || config.numberOfChannels == 0 {
            return Err(Error::Type(
                c"sampleRate and numberOfChannels must not be zero".to_owned(),
            ));
        }

        // <https://w3c.github.io/webcodecs/#check-configuration-support>
        let Some(codec) = parse_audio_codec(&codec) else {
            return Ok(None);
        };
        if config.sampleRate > MAX_SAMPLE_RATE {
            return Ok(None);
        }
        match codec {
            // <https://w3c.github.io/webcodecs/opus_codec_registration.html#audiodecoderconfig-description>
            AudioCodec::Opus => match description.as_ref() {
                Some(description) => {
                    if !is_supported_opus_identification_header(description) {
                        return Ok(None);
                    }
                },
                // Without a description the stream uses channel mapping family 0.
                None => {
                    if config.numberOfChannels > 2 {
                        return Ok(None);
                    }
                },
            },
        }
        // Only mono and stereo audio is produced.
        if config.numberOfChannels > 2 {
            return Ok(None);
        }
        Ok(Some(BackendAudioDecoderConfig {
            codec,
            sample_rate: config.sampleRate,
            channels: config.numberOfChannels,
            description,
        }))
    }

    /// <https://w3c.github.io/webcodecs/#clone-configuration>
    fn clone_config(cx: &mut JSContext, config: &AudioDecoderConfig) -> AudioDecoderConfig {
        let description = config.description.as_ref().and_then(|description| {
            let bytes = get_buffer_source_slice(description, cx.no_gc()).to_vec();
            new_array_buffer(cx, &bytes)
        });
        AudioDecoderConfig {
            codec: config.codec.clone(),
            description,
            numberOfChannels: config.numberOfChannels,
            sampleRate: config.sampleRate,
        }
    }
}

impl CodecHost for AudioDecoder {
    fn core(&self) -> &CodecCore {
        &self.core
    }

    fn report_error(&self, cx: &mut JSContext, exception: &DOMException) {
        let _ = self
            .error_callback
            .root(cx)
            .Call__(cx, exception, ExceptionHandling::Report);
    }

    /// <https://w3c.github.io/webcodecs/#audiodecoder-output-audiodata>
    ///
    /// The priming samples that the description asks to discard are already removed by the
    /// codec implementation.
    fn handle_output(&self, cx: &mut JSContext, output: CodecOutput) {
        let CodecOutput::AudioData(audio) = output else {
            return;
        };
        if audio.channels == 0 || audio.sample_rate == 0 {
            return;
        }
        // Step 1.4. If the number of frames of output is greater than 0:
        let number_of_frames = audio.samples.len() / audio.channels as usize;
        if number_of_frames == 0 {
            return;
        }
        // Step 1.4.1. Let data be an AudioData that references the media resource
        // described by output.
        let mut data = Vec::with_capacity(number_of_frames * audio.channels as usize * 4);
        for sample in &audio.samples[..number_of_frames * audio.channels as usize] {
            data.extend_from_slice(&sample.to_ne_bytes());
        }
        let resource = Arc::new(AudioBufferResource {
            format: AudioSampleFormat::F32,
            sample_rate: audio.sample_rate as f32,
            number_of_frames: number_of_frames as u32,
            number_of_channels: audio.channels,
            data,
        });
        let audio_data = AudioData::new(cx, &self.global(), None, resource, audio.timestamp);
        // Step 1.4.2. Invoke [[output callback]] with data.
        let _ = self
            .output_callback
            .root(cx)
            .Call__(cx, &audio_data, ExceptionHandling::Report);
    }
}

impl AudioDecoderMethods<crate::DomTypeHolder> for AudioDecoder {
    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-audiodecoder>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        init: &AudioDecoderInit,
    ) -> DomRoot<Self> {
        // Steps 1 to 10. Let d be a new AudioDecoder object, with its internal slots
        // initialized from init.
        reflect_weak_referenceable_dom_object_with_proto(
            cx,
            Rc::new(Self {
                eventtarget: EventTarget::new_inherited(),
                core: CodecCore::new(),
                output_callback: init.output.clone(),
                error_callback: init.error.clone(),
                key_chunk_required: Cell::new(false),
            }),
            global,
            proto,
        )
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-state>
    fn State(&self) -> CodecState {
        self.core.state()
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-decodequeuesize>
    fn DecodeQueueSize(&self) -> u32 {
        self.core.queue_size()
    }

    // https://w3c.github.io/webcodecs/#dom-audiodecoder-ondequeue
    event_handler!(dequeue, GetOndequeue, SetOndequeue);

    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-configure>
    fn Configure(&self, cx: &mut JSContext, config: &AudioDecoderConfig) -> ErrorResult {
        // Step 1. If config is not a valid AudioDecoderConfig, throw a TypeError.
        let backend = Self::parse_config(cx, config)?;
        // Step 2. If [[state]] is "closed", throw an InvalidStateError DOMException.
        // Step 3. Set [[state]] to "configured".
        // Step 5. Queue a control message to configure the decoder with config.
        codec::configure(cx, self, backend.map(CodecConfig::AudioDecoder))?;
        // Step 4. Set [[key chunk required]] to true.
        self.key_chunk_required.set(true);
        Ok(())
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-decode>
    fn Decode(&self, cx: &mut JSContext, chunk: &EncodedAudioChunk) -> ErrorResult {
        // Step 1. If [[state]] is not "configured", throw an InvalidStateError.
        if self.core.state() != CodecState::Configured {
            return Err(Error::InvalidState(Some(
                "AudioDecoder is not configured".to_owned(),
            )));
        }
        // Step 2. If [[key chunk required]] is true:
        if self.key_chunk_required.get() {
            // Step 2.1. If chunk.[[type]] is not key, throw a DataError.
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

    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-flush>
    fn Flush(&self, cx: &mut CurrentRealm) -> RootedPromise {
        // Step 2. Set [[key chunk required]] to true.
        if self.core.state() == CodecState::Configured {
            self.key_chunk_required.set(true);
        }
        codec::flush(self, cx)
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-reset>
    fn Reset(&self, cx: &mut JSContext) -> ErrorResult {
        // Step 1. If [[state]] is "closed", throw an InvalidStateError DOMException.
        // Step 2. Run the Reset AudioDecoder algorithm with an AbortError DOMException.
        codec::reset(cx, self, Error::Abort(None))
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-close>
    fn Close(&self, cx: &mut JSContext) -> ErrorResult {
        codec::close_method(cx, self)
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodecoder-isconfigsupported>
    fn IsConfigSupported(
        cx: &mut CurrentRealm,
        _global: &GlobalScope,
        config: &AudioDecoderConfig,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        // Step 1. If config is not a valid AudioDecoderConfig, return a promise rejected
        // with TypeError.
        let backend = match Self::parse_config(cx, config) {
            Ok(backend) => backend,
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };
        // Steps 3 and 4. Let supported be the result of running the Check Configuration
        // Support algorithm with config, and resolve the promise with an
        // AudioDecoderSupport.
        let supported = backend
            .is_some_and(|config| codec::backend_supports(&CodecConfig::AudioDecoder(config)));
        let support = RootedTraceableBox::new(AudioDecoderSupport {
            config: Some(Self::clone_config(cx, config)),
            supported: Some(supported),
        });
        promise.resolve_native(cx, &support);
        promise
    }
}
