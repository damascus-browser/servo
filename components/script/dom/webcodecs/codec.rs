/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The parts of the [codec processing model](https://w3c.github.io/webcodecs/#codec-processing-model)
//! that are shared by `AudioDecoder`, `VideoDecoder`, `AudioEncoder` and `VideoEncoder`.
//!
//! The work of a codec is done by a [`MediaCodec`] of the media backend, which handles its
//! messages in order on a thread of its own: it plays the role of the codec work queue of
//! the specification. Its events are delivered to the interface as tasks.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::Mutex;

use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::cell::DomRefCell;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::DomObject;
use servo_media::ServoMedia;
use servo_media::codec::{
    AudioCodec, CodecConfig, CodecError, CodecEvent, CodecEventSink, CodecInput, CodecOutput,
    MediaCodec, VideoCodec,
};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::VideoDecoderBinding::CodecState;
use crate::dom::bindings::conversions::DerivedFrom;
use crate::dom::bindings::error::{Error, ErrorResult, create_dom_exception};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::domexception::DOMException;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};

/// A video codec string that an implementation of the codec exists for.
/// <https://w3c.github.io/webcodecs/codec_registry.html#video-codec-registry>
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ParsedVideoCodec {
    pub(crate) codec: VideoCodec,
    /// The `profile_idc` of an AVC codec string.
    pub(crate) h264_profile: Option<u8>,
    /// The profile of a VP9 codec string.
    pub(crate) vp9_profile: Option<u8>,
}

/// Parses a video codec string. Returns `None` for strings that are not fully qualified
/// codec strings of a codec that there is an implementation for.
pub(crate) fn parse_video_codec(codec: &str) -> Option<ParsedVideoCodec> {
    let parsed = |codec| ParsedVideoCodec {
        codec,
        h264_profile: None,
        vp9_profile: None,
    };
    if codec == "vp8" {
        return Some(parsed(VideoCodec::Vp8));
    }
    // <https://www.webmproject.org/vp9/mp4/#codecs-parameter-string>:
    // vp09.<profile>.<level>.<bitDepth>, optionally followed by
    // .<chromaSubsampling>.<colourPrimaries>.<transferCharacteristics>.<matrixCoefficients>
    // .<videoFullRangeFlag>
    if let Some(parameters) = codec.strip_prefix("vp09.") {
        let fields: Vec<&str> = parameters.split('.').collect();
        let two_digits =
            |field: &&str| field.len() == 2 && field.bytes().all(|b| b.is_ascii_digit());
        if !(fields.len() == 3 || fields.len() == 8) ||
            !fields.iter().take(7).all(two_digits) ||
            fields
                .get(7)
                .is_some_and(|flag| !matches!(*flag, "00" | "01"))
        {
            return None;
        }
        let profile: u8 = fields[0].parse().ok()?;
        if profile > 3 || !matches!(fields[2], "08" | "10" | "12") {
            return None;
        }
        return Some(ParsedVideoCodec {
            vp9_profile: Some(profile),
            ..parsed(VideoCodec::Vp9)
        });
    }
    // <https://www.rfc-editor.org/rfc/rfc6381#section-3.3>: avc1.PPCCLL or avc3.PPCCLL, where
    // PP is profile_idc, CC the constraint flags and LL level_idc, in hexadecimal.
    if let Some(parameters) = codec
        .strip_prefix("avc1.")
        .or_else(|| codec.strip_prefix("avc3."))
    {
        if parameters.len() != 6 || !parameters.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let profile = u8::from_str_radix(&parameters[0..2], 16).ok()?;
        return Some(ParsedVideoCodec {
            h264_profile: Some(profile),
            ..parsed(VideoCodec::H264)
        });
    }
    None
}

/// Parses an audio codec string.
/// <https://w3c.github.io/webcodecs/codec_registry.html#audio-codec-registry>
pub(crate) fn parse_audio_codec(codec: &str) -> Option<AudioCodec> {
    match codec {
        "opus" => Some(AudioCodec::Opus),
        _ => None,
    }
}

/// Whether the media backend has the elements that are needed for `config`.
pub(crate) fn backend_supports(config: &CodecConfig) -> bool {
    ServoMedia::get().is_codec_config_supported(config)
}

/// The number of codec implementations that the codecs of one global can have at the same
/// time. Every implementation has a thread and a media pipeline, and keeps its interface
/// alive until its work is done.
const MAX_LIVE_CODECS: usize = 32;

/// The same, including the implementations that the codecs let go of and that have not
/// released their thread and pipeline yet. That normally takes next to no time, and is not
/// waited for.
const MAX_LIVE_AND_ENDING_CODECS: usize = 4 * MAX_LIVE_CODECS;

/// The number of inputs that a codec implementation is given before it reported that it
/// processed earlier ones. With that many inputs in flight the codec is saturated.
const MAX_INPUTS_IN_FLIGHT: usize = 8;

/// The size in bytes of the inputs in flight from which on the codec is saturated as well.
/// (One input is always accepted, however large it is.)
const MAX_BYTES_IN_FLIGHT: usize = 32 * 1024 * 1024;

/// <https://w3c.github.io/webcodecs/#dom-videodecoder-codec-implementation-slot>
type CodecSlot = RefCell<Option<Box<dyn MediaCodec>>>;

thread_local! {
    /// The codec implementations of the globals of this thread, by the address of the
    /// global: where each of them is kept, and what tells whether it still holds resources.
    /// An implementation that was let go of can take a while to release its thread and
    /// pipeline, and counts until it has.
    static LIVE_CODECS: RefCell<HashMap<usize, Vec<(Weak<CodecSlot>, std::sync::Weak<()>)>>> =
        RefCell::default();
}

fn global_key(global: &GlobalScope) -> usize {
    std::ptr::from_ref(global) as usize
}

/// Releases the codec implementations of the codecs of `global`, which makes them stop
/// their threads and pipelines and let go of their interfaces, without waiting for that.
/// This is done when the global goes away: codecs with unfinished work would otherwise stay
/// around for as long as the thread.
pub(crate) fn release_codecs_of_global(global: &GlobalScope) {
    let slots = LIVE_CODECS.with_borrow_mut(|codecs| codecs.remove(&global_key(global)));
    for (slot, _) in slots.into_iter().flatten() {
        let codec = slot.upgrade().and_then(|slot| slot.borrow_mut().take());
        drop(codec);
    }
}

/// An input for a codec that has not been handed to its implementation yet.
pub(crate) struct PendingInput {
    /// The number of bytes that the input takes up once it is handed over.
    pub(crate) size: usize,
    /// Creates the input from the (immutable, shared) media resource that it refers to.
    /// This is only done when the implementation is ready for the input, so that inputs
    /// that wait do not take up memory of their own. Returns `None` if that fails.
    pub(crate) create: Box<dyn FnOnce() -> Option<CodecInput>>,
}

/// <https://w3c.github.io/webcodecs/#control-message>
enum ControlMessage {
    /// Configure the codec. The configuration is `None` if it is not supported.
    Configure(u64, Option<CodecConfig>),
    /// Decode a chunk, or encode a frame or audio data.
    Input(PendingInput),
    /// Flush the codec, and then resolve the promise with the given identifier.
    Flush(u64),
}

/// The internal slots that all codec interfaces have in common.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct CodecCore {
    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-state-slot>
    state: Cell<CodecState>,
    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-decodequeuesize-slot>
    queue_size: Cell<u32>,
    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-dequeue-event-scheduled-slot>
    dequeue_event_scheduled: Cell<bool>,
    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-pending-flush-promises-slot>
    ///
    /// Every promise is stored with the identifier of its flush.
    #[ignore_malloc_size_of = "Promise"]
    pending_flush_promises: DomRefCell<Vec<(u64, TracedPromise)>>,
    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-control-message-queue-slot>
    #[no_trace]
    #[ignore_malloc_size_of = "refers to shared media resources"]
    control_messages: DomRefCell<VecDeque<ControlMessage>>,
    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-codec-saturated-slot>
    ///
    /// The sizes of the inputs that were handed to the codec implementation, and that it
    /// did not report as processed yet. The codec is saturated while there are too many.
    in_flight: DomRefCell<VecDeque<usize>>,
    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-codec-implementation-slot>
    ///
    /// The codec only exists while it has work to do: it keeps the interface alive.
    #[no_trace]
    #[ignore_malloc_size_of = "owned by the media backend"]
    codec: Rc<CodecSlot>,
    /// The configuration that the codec implementation was configured with last, with its
    /// identifier. It is `None` if that configuration is not supported.
    #[no_trace]
    #[ignore_malloc_size_of = "defined in servo-media"]
    config: DomRefCell<Option<(u64, CodecConfig)>>,
    /// Incremented whenever the codec is reset. Events of codecs from before the last reset
    /// are ignored.
    epoch: Cell<u64>,
    /// The source of the identifiers of configurations and flushes.
    next_id: Cell<u64>,
}

impl CodecCore {
    pub(crate) fn new() -> Self {
        Self {
            state: Cell::new(CodecState::Unconfigured),
            queue_size: Cell::new(0),
            dequeue_event_scheduled: Cell::new(false),
            pending_flush_promises: DomRefCell::new(Vec::new()),
            control_messages: DomRefCell::new(VecDeque::new()),
            in_flight: DomRefCell::new(VecDeque::new()),
            codec: Rc::new(RefCell::new(None)),
            config: DomRefCell::new(None),
            epoch: Cell::new(0),
            next_id: Cell::new(1),
        }
    }

    pub(crate) fn state(&self) -> CodecState {
        self.state.get()
    }

    pub(crate) fn queue_size(&self) -> u32 {
        self.queue_size.get()
    }

    fn next_id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        id
    }

    /// <https://w3c.github.io/webcodecs/#dom-videodecoder-codec-saturated-slot>
    fn is_saturated(&self) -> bool {
        let in_flight = self.in_flight.borrow();
        in_flight.len() >= MAX_INPUTS_IN_FLIGHT ||
            in_flight.iter().sum::<usize>() >= MAX_BYTES_IN_FLIGHT
    }
}

/// Implemented by the four codec interfaces.
pub(crate) trait CodecHost:
    DomObject + DomGlobal + Castable + DerivedFrom<EventTarget>
{
    fn core(&self) -> &CodecCore;

    /// Invokes the `[[error callback]]` with `exception`.
    fn report_error(&self, cx: &mut JSContext, exception: &DOMException);

    /// Converts an output of the codec implementation, and invokes the `[[output callback]]`
    /// with it.
    fn handle_output(&self, cx: &mut JSContext, output: CodecOutput);

    /// Clears the internal slots of the interface that the "Reset" algorithm clears in
    /// addition to the ones in [`CodecCore`].
    fn clear_configuration(&self) {}
}

/// A sink that turns the events of a codec implementation into tasks for `host`.
fn event_sink<T: CodecHost + 'static>(host: &T) -> CodecEventSink {
    let epoch = host.core().epoch.get();
    let task_source = host
        .global()
        .task_manager()
        .media_element_task_source()
        .to_sendable();
    let state = Mutex::new((Trusted::new(host), task_source));
    Box::new(move |event| {
        let state = state.lock().unwrap();
        let host = state.0.clone();
        state.1.queue(task!(webcodecs_codec_event: move |cx| {
            let host = host.root();
            handle_event(cx, &*host, epoch, event);
        }));
    })
}

/// Makes sure that `host` has a codec implementation, set up with the active configuration.
fn ensure_codec<T: CodecHost + 'static>(host: &T) -> Result<(), Error> {
    let core = host.core();
    if core.codec.borrow().is_some() {
        return Ok(());
    }
    // A page can not have more codec implementations than a generous number: each of them
    // takes a thread and a pipeline.
    let key = global_key(&host.global());
    let has_room = LIVE_CODECS.with_borrow_mut(|codecs| {
        let codecs = codecs.entry(key).or_default();
        codecs.retain(|(_, resources)| resources.strong_count() > 0);
        let in_use = codecs
            .iter()
            .filter(|(slot, resources)| {
                slot.upgrade().is_some_and(|slot| {
                    slot.borrow()
                        .as_ref()
                        .is_some_and(|codec| codec.resources().ptr_eq(resources))
                })
            })
            .count();
        in_use < MAX_LIVE_CODECS && codecs.len() < MAX_LIVE_AND_ENDING_CODECS
    });
    if !has_room {
        return Err(Error::QuotaExceeded {
            quota: None,
            requested: None,
        });
    }
    let codec = ServoMedia::get()
        .create_codec(event_sink(host))
        .map_err(|error| match error {
            CodecError::TooManyCodecs => Error::QuotaExceeded {
                quota: None,
                requested: None,
            },
            error => Error::NotSupported(Some(format!("{error:?}"))),
        })?;
    if let Some((config_id, config)) = core.config.borrow().as_ref() {
        codec.configure(*config_id, config.clone());
    }
    let resources = codec.resources();
    *core.codec.borrow_mut() = Some(codec);
    LIVE_CODECS.with_borrow_mut(|codecs| {
        codecs
            .entry(key)
            .or_default()
            .push((Rc::downgrade(&core.codec), resources))
    });
    Ok(())
}

/// Queues a task that runs the "Close" algorithm of the codec with `error`, unless the codec
/// is reset before the task runs.
fn queue_close<T: CodecHost + 'static>(host: &T, error: Error) {
    let epoch = host.core().epoch.get();
    let trusted = Trusted::new(host);
    host.global()
        .task_manager()
        .media_element_task_source()
        .queue(task!(webcodecs_close_codec: move |cx| {
            let host = trusted.root();
            if host.core().epoch.get() == epoch && host.core().state() != CodecState::Closed {
                close(cx, &*host, error);
            }
        }));
}

/// <https://w3c.github.io/webcodecs/#control-message-queue>
///
/// Runs the control messages, in order, until the queue is empty or a message can not be
/// processed because the codec is saturated.
fn process_control_messages<T: CodecHost + 'static>(host: &T) {
    let core = host.core();
    loop {
        let Some(message) = ({
            let mut messages = core.control_messages.borrow_mut();
            // If [[codec saturated]] equals true, return "not processed".
            if matches!(messages.front(), Some(ControlMessage::Input(_))) && core.is_saturated() {
                return;
            }
            messages.pop_front()
        }) else {
            return;
        };
        match message {
            // Running a control message to configure the codec.
            ControlMessage::Configure(config_id, Some(config)) => {
                if let Some(codec) = core.codec.borrow().as_ref() {
                    codec.configure(config_id, config.clone());
                }
                *core.config.borrow_mut() = Some((config_id, config));
            },
            // If supported is false, queue a task to run the Close algorithm with
            // NotSupportedError.
            ControlMessage::Configure(_, None) => {
                core.config.borrow_mut().take();
                queue_close(
                    host,
                    Error::NotSupported(Some(
                        "The codec configuration is not supported".to_owned(),
                    )),
                );
            },
            // Running a control message to decode a chunk, or to encode a frame.
            ControlMessage::Input(input) => {
                // Decrement [[decodeQueueSize]] and run the Schedule Dequeue Event
                // algorithm.
                core.queue_size.set(core.queue_size.get().saturating_sub(1));
                schedule_dequeue_event(host);
                if core.config.borrow().is_none() {
                    // The configuration is not supported: the codec is about to be closed.
                    continue;
                }
                if let Err(error) = ensure_codec(host) {
                    queue_close(host, error);
                    core.config.borrow_mut().take();
                    continue;
                }
                let Some(codec_input) = (input.create)() else {
                    queue_close(
                        host,
                        Error::Encoding(Some("Could not read the media resource".to_owned())),
                    );
                    core.config.borrow_mut().take();
                    continue;
                };
                core.in_flight.borrow_mut().push_back(input.size);
                if let Some(codec) = core.codec.borrow().as_ref() {
                    codec.process(codec_input);
                }
            },
            // Running a control message to flush the codec.
            ControlMessage::Flush(flush_id) => match core.codec.borrow().as_ref() {
                Some(codec) => codec.flush(flush_id),
                None => {
                    // There is no work to complete: all that is left of the control message
                    // is to queue the task that resolves the promise.
                    let epoch = core.epoch.get();
                    let trusted = Trusted::new(host);
                    host.global()
                        .task_manager()
                        .media_element_task_source()
                        .queue(task!(webcodecs_empty_flush: move |cx| {
                            let host = trusted.root();
                            handle_event(cx, &*host, epoch, CodecEvent::FlushDone(flush_id));
                        }));
                },
            },
        }
    }
}

/// The steps that the `configure()` methods have in common, after the validation of the
/// configuration. `config` is `None` if the User Agent can not support the configuration.
///
/// Returns the identifier of the new configuration.
/// <https://w3c.github.io/webcodecs/#dom-videodecoder-configure>
pub(crate) fn configure<T: CodecHost + 'static>(
    host: &T,
    config: Option<CodecConfig>,
) -> Result<u64, Error> {
    let core = host.core();
    // Step 2. If [[state]] is "closed", throw an InvalidStateError DOMException.
    if core.state() == CodecState::Closed {
        return Err(Error::InvalidState(Some("The codec is closed".to_owned())));
    }
    // Step 3. Set [[state]] to "configured".
    core.state.set(CodecState::Configured);

    // Step 5. Queue a control message to configure the codec with config. Running the
    // control message means: let supported be the result of running the Check Configuration
    // Support algorithm with config; if supported is false, queue a task to run the Close
    // algorithm with NotSupportedError.
    let config_id = core.next_id();
    core.control_messages
        .borrow_mut()
        .push_back(ControlMessage::Configure(
            config_id,
            config.filter(backend_supports),
        ));
    // Step 6. Process the control message queue.
    process_control_messages(host);
    Ok(config_id)
}

/// The steps that the `decode()` and `encode()` methods have in common, after their checks.
/// <https://w3c.github.io/webcodecs/#dom-videodecoder-decode>
pub(crate) fn enqueue<T: CodecHost + 'static>(host: &T, input: PendingInput) {
    let core = host.core();
    // Increment [[decodeQueueSize]].
    core.queue_size.set(core.queue_size.get().saturating_add(1));
    // Queue a control message to decode the chunk.
    core.control_messages
        .borrow_mut()
        .push_back(ControlMessage::Input(input));
    // Process the control message queue.
    process_control_messages(host);
}

/// <https://w3c.github.io/webcodecs/#dom-videodecoder-flush>
pub(crate) fn flush<T: CodecHost + 'static>(host: &T, cx: &mut CurrentRealm) -> RootedPromise {
    let core = host.core();
    let promise = Promise::new_in_realm(cx);
    // Step 1. If [[state]] is not "configured", return a promise rejected with
    // InvalidStateError DOMException.
    if core.state() != CodecState::Configured {
        promise.reject_error(
            cx,
            Error::InvalidState(Some("The codec is not configured".to_owned())),
        );
        return promise;
    }
    // Step 3. Let promise be a new Promise.
    // Step 4. Append promise to [[pending flush promises]].
    let flush_id = core.next_id();
    core.pending_flush_promises
        .borrow_mut()
        .push((flush_id, promise.to_traced()));
    // Step 5. Queue a control message to flush the codec with promise.
    core.control_messages
        .borrow_mut()
        .push_back(ControlMessage::Flush(flush_id));
    // Step 6. Process the control message queue.
    process_control_messages(host);
    // Step 7. Return promise.
    promise
}

/// <https://w3c.github.io/webcodecs/#videodecoder-reset-videodecoder>
pub(crate) fn reset<T: CodecHost + 'static>(
    cx: &mut JSContext,
    host: &T,
    error: Error,
) -> ErrorResult {
    let core = host.core();
    // Step 1. If [[state]] is "closed", throw an InvalidStateError DOMException.
    if core.state() == CodecState::Closed {
        return Err(Error::InvalidState(Some("The codec is closed".to_owned())));
    }
    // Step 2. Set [[state]] to "unconfigured".
    core.state.set(CodecState::Unconfigured);
    // Step 3. Signal [[codec implementation]] to cease producing output for the previous
    // configuration.
    let codec = core.codec.borrow_mut().take();
    drop(codec);
    core.config.borrow_mut().take();
    core.epoch.set(core.epoch.get() + 1);
    core.in_flight.borrow_mut().clear();
    host.clear_configuration();
    // Step 4. Remove all control messages from the [[control message queue]].
    core.control_messages.borrow_mut().clear();
    // Step 5. If [[decodeQueueSize]] is greater than zero: set [[decodeQueueSize]] to zero,
    // and run the Schedule Dequeue Event algorithm.
    if core.queue_size.get() > 0 {
        core.queue_size.set(0);
        schedule_dequeue_event(host);
    }
    // Step 6. For each promise in [[pending flush promises]]: reject promise with exception,
    // and remove promise from [[pending flush promises]].
    //
    // The promises are rooted before they leave the traced list: rejecting one creates an
    // exception object, which can trigger a collection, and nothing else may refer to the
    // promises that are still to be rejected.
    let pending: Vec<RootedPromise> = core
        .pending_flush_promises
        .borrow()
        .iter()
        .map(|(_, promise)| promise.root(cx))
        .collect();
    core.pending_flush_promises.borrow_mut().clear();
    for promise in pending {
        promise.reject_error(cx, error.clone());
    }
    Ok(())
}

/// <https://w3c.github.io/webcodecs/#videodecoder-close-videodecoder>
pub(crate) fn close<T: CodecHost + 'static>(cx: &mut JSContext, host: &T, error: Error) {
    // Step 1. Run the Reset algorithm with exception.
    let _ = reset(cx, host, error.clone());
    // Step 2. Set [[state]] to "closed".
    host.core().state.set(CodecState::Closed);
    // Step 3. Clear [[codec implementation]] and release associated system resources.
    // Step 4. If exception is not an AbortError DOMException, invoke the [[error callback]]
    // with exception.
    if !matches!(error, Error::Abort(_)) {
        if let Ok(exception) = create_dom_exception(cx, &host.global(), error) {
            host.report_error(cx, &exception);
        }
    }
}

/// The `close()` method of the codec interfaces.
/// <https://w3c.github.io/webcodecs/#dom-videodecoder-close>
pub(crate) fn close_method<T: CodecHost + 'static>(cx: &mut JSContext, host: &T) -> ErrorResult {
    // Step 1. If [[state]] is "closed", throw an InvalidStateError DOMException.
    if host.core().state() == CodecState::Closed {
        return Err(Error::InvalidState(Some("The codec is closed".to_owned())));
    }
    // Step 2. Run the Close algorithm with AbortError.
    close(cx, host, Error::Abort(None));
    Ok(())
}

/// <https://w3c.github.io/webcodecs/#videodecoder-schedule-dequeue-event>
fn schedule_dequeue_event<T: CodecHost + 'static>(host: &T) {
    let core = host.core();
    // Step 1. If [[dequeue event scheduled]] equals true, return.
    if core.dequeue_event_scheduled.get() {
        return;
    }
    // Step 2. Assign true to [[dequeue event scheduled]].
    core.dequeue_event_scheduled.set(true);
    // Step 3. Queue a task to run the following steps:
    let trusted = Trusted::new(host);
    host.global()
        .task_manager()
        .media_element_task_source()
        .queue(task!(webcodecs_dequeue_event: move |cx| {
            let host = trusted.root();
            // Step 3.1. Fire a simple event named dequeue at this.
            host.upcast::<EventTarget>().fire_event(cx, Atom::from("dequeue"));
            // Step 3.2. Assign false to [[dequeue event scheduled]].
            host.core().dequeue_event_scheduled.set(false);
        }));
}

/// Handles an event of the codec implementation.
fn handle_event<T: CodecHost + 'static>(
    cx: &mut JSContext,
    host: &T,
    epoch: u64,
    event: CodecEvent,
) {
    let core = host.core();
    // Events of a codec that was reset in the meantime are of no interest any more.
    if core.epoch.get() != epoch {
        return;
    }
    match event {
        // Queue a task to run the Output algorithm with the decoded or encoded outputs.
        CodecEvent::Output(output) => host.handle_output(cx, output),
        // If [[codec saturated]] equals true and [[codec implementation]] is no longer
        // saturated, queue a task to perform the following steps: assign false to
        // [[codec saturated]], and process the control message queue.
        CodecEvent::InputProcessed => {
            core.in_flight.borrow_mut().pop_front();
            process_control_messages(host);
        },
        // Queue a task to perform these steps: remove promise from
        // [[pending flush promises]], and resolve promise.
        CodecEvent::FlushDone(flush_id) => {
            // Root the promise before it is removed from the traced list.
            let promise = core
                .pending_flush_promises
                .borrow()
                .iter()
                .find(|(id, _)| *id == flush_id)
                .map(|(_, promise)| promise.root(cx));
            core.pending_flush_promises
                .borrow_mut()
                .retain(|(id, _)| *id != flush_id);
            if let Some(promise) = promise {
                promise.resolve_native(cx, &());
            }
            // After a flush the codec implementation is idle. Unless more work was queued
            // in the meantime, release it, so that it no longer keeps this object alive.
            if core.control_messages.borrow().is_empty() &&
                core.in_flight.borrow().is_empty() &&
                core.pending_flush_promises.borrow().is_empty()
            {
                let codec = core.codec.borrow_mut().take();
                drop(codec);
            }
        },
        // If decoding or encoding results in an error, queue a task to run the Close
        // algorithm with EncodingError.
        CodecEvent::Error(message) => close(cx, host, Error::Encoding(Some(message))),
    }
}
