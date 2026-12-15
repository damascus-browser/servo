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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use js::context::JSContext;
use js::jsapi::GCReason;
use js::realm::CurrentRealm;
use js::rust::wrappers2::JS_GC;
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
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::conversions::DerivedFrom;
use crate::dom::bindings::error::{Error, ErrorResult, create_dom_exception};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::weakref::{WeakRef, WeakReferenceable};
use crate::dom::domexception::DOMException;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::window::Window;
use crate::dom::workerglobalscope::WorkerGlobalScope;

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
/// time. Every implementation has a thread and a media pipeline.
const MAX_LIVE_CODECS: usize = 32;

/// The same, including the implementations that the codecs let go of and that have not
/// released their thread and pipeline yet. That normally takes next to no time, and is not
/// waited for.
const MAX_LIVE_AND_ENDING_CODECS: usize = 4 * MAX_LIVE_CODECS;

/// The number of codec implementations that the codecs of all globals of one thread can
/// have at the same time. It is well below what the media backend lets the process have,
/// and it is shared: see [`reclaim_codec_for`].
const MAX_LIVE_CODECS_OF_THREAD: usize = 4 * MAX_LIVE_CODECS;

/// How long a codec has been quiet when it counts as inactive: see
/// [`CodecCore::quiet_for`].
/// <https://w3c.github.io/webcodecs/#inactive-codec>
const INACTIVE_AFTER: Duration = Duration::from_secs(10);

/// How long a codec with an implementation stays alive after it was last active, whether
/// the page still refers to it or not.
///
/// The implementation reports an input as processed when its pipeline has taken it, and
/// reports the outputs for it afterwards. It can not tell when it has reported all of them:
/// codecs hold frames back, and some inputs have no output. What the page gets must not
/// depend on when the garbage collector runs, so a codec is only collected when no output
/// can reasonably be on its way any more. This is the time that the media backend itself
/// waits for the missing outputs of a pipeline that shows no sign of progress before it
/// gives up on them (`OUTPUT_TIMEOUT` of its codecs).
const OUTPUT_GRACE_PERIOD: Duration = Duration::from_secs(5);

/// How often a codec that is quiet has its quiet time added up.
const QUIET_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// How long a collection that did not make room for a codec is not repeated for.
const FUTILE_COLLECTION_PAUSE: Duration = Duration::from_secs(2);

/// The number of inputs that a codec implementation is given before it reported that it
/// processed earlier ones. With that many inputs in flight the codec is saturated.
const MAX_INPUTS_IN_FLIGHT: usize = 8;

/// The size in bytes of the inputs in flight from which on the codec is saturated as well.
/// (One input is always accepted, however large it is.)
const MAX_BYTES_IN_FLIGHT: usize = 32 * 1024 * 1024;

/// <https://w3c.github.io/webcodecs/#dom-videodecoder-codec-implementation-slot>
type CodecSlot = RefCell<Option<Box<dyn MediaCodec>>>;

/// What is known of a codec implementation of a global.
struct LiveCodec {
    /// Where the implementation is kept.
    slot: Weak<CodecSlot>,
    /// Tells whether the implementation still holds resources. An implementation that was
    /// let go of can take a while to release its thread and pipeline, and counts until it
    /// has.
    resources: std::sync::Weak<()>,
    /// The [`CodecCore::id`] of the interface.
    host: u64,
}

impl LiveCodec {
    /// Whether the implementation is still the one of its interface.
    fn is_in_use(&self) -> bool {
        self.slot.upgrade().is_some_and(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|codec| codec.resources().ptr_eq(&self.resources))
        })
    }
}

/// A codec that can be reclaimed: see [`reclaim_codec_for`].
#[derive(Clone, Copy)]
struct Reclaimable {
    /// Whether the document of the codec is not fully active.
    in_suspended_document: bool,
    /// When the codec was active last.
    last_active: Instant,
}

/// A codec interface, as the events of its implementation and the other codecs of the thread
/// get to it. It does not keep the interface alive.
trait LiveHost {
    fn handle_event(&self, cx: &mut JSContext, epoch: u64, event: CodecEvent);

    /// Whether the codec can be reclaimed, and how it compares to others that can.
    fn reclaimable(&self, now: Instant) -> Option<Reclaimable>;

    /// <https://w3c.github.io/webcodecs/#reclaim-a-codec>
    fn reclaim(&self);

    /// Makes the codec stop its work and let go of its interface, if its global is the one
    /// with `key`, which is going away.
    fn abandon_if_of(&self, key: usize);

    /// Adds up the quiet time of the codec: see [`CodecCore::quiet_for`].
    fn check_quiet(&self);
}

impl<T: CodecHost + WeakReferenceable + 'static> LiveHost for WeakRef<T> {
    fn handle_event(&self, cx: &mut JSContext, epoch: u64, event: CodecEvent) {
        if let Some(host) = self.root() {
            handle_event(cx, &*host, epoch, event);
        }
    }

    fn reclaimable(&self, now: Instant) -> Option<Reclaimable> {
        let host = self.root()?;
        let core = host.core();
        // The timers and the events of a codec wait while its document is not fully active:
        // neither its quiet time nor its unfinished work gets anywhere. Otherwise a codec
        // with unfinished work is active, however long that work takes.
        let in_suspended_document = is_suspended(&host.global());
        (in_suspended_document ||
            (!core.has_unfinished_work() && core.quiet_for(now) >= INACTIVE_AFTER))
            .then_some(Reclaimable {
                in_suspended_document,
                last_active: core.last_active.get(),
            })
    }

    fn reclaim(&self) {
        let Some(host) = self.root() else {
            return;
        };
        let core = host.core();
        // The system resources are released right away, for the codec that needs them.
        // Nothing that the implementation still reports is of interest, and the work that
        // is left is not going to be done. Pending flushes are rejected by the close
        // algorithm.
        let codec = core.codec.borrow_mut().take();
        drop(codec);
        core.epoch.set(core.epoch.get() + 1);
        core.in_flight.borrow_mut().clear();
        core.control_messages.borrow_mut().clear();
        // "To reclaim a codec, a User Agent MUST run the appropriate close algorithm with a
        // QuotaExceededError." If the document is not fully active, the task waits until it
        // is again, so that a page that is restored learns what happened to its codec.
        queue_close(
            &*host,
            Error::QuotaExceeded {
                quota: None,
                requested: None,
            },
        );
        update_keep_alive(&*host);
    }

    fn abandon_if_of(&self, key: usize) {
        let Some(host) = self.root() else {
            return;
        };
        if global_key(&host.global()) != key {
            return;
        }
        let core = host.core();
        let codec = core.codec.borrow_mut().take();
        drop(codec);
        core.epoch.set(core.epoch.get() + 1);
        core.in_flight.borrow_mut().clear();
        core.control_messages.borrow_mut().clear();
        core.keep_alive.borrow_mut().take();
    }

    fn check_quiet(&self) {
        let Some(host) = self.root() else {
            return;
        };
        let core = host.core();
        core.quiet_check_scheduled.set(false);
        let now = Instant::now();
        core.quiet_for.set(core.quiet_for(now));
        core.quiet_checked_at.set(now);
        update_keep_alive(&*host);
    }
}

#[derive(Default)]
struct LiveCodecs {
    /// The codec implementations of the globals of this thread, by the address of the
    /// global.
    by_global: HashMap<usize, Vec<LiveCodec>>,
    /// The codec interfaces of this thread that have had an implementation, by
    /// [`CodecCore::id`]. They are removed when they are finalized.
    hosts: HashMap<u64, Rc<dyn LiveHost>>,
    /// The source of [`CodecCore::id`].
    next_host: u64,
    /// When a garbage collection last failed to make room for a codec.
    futile_collection: Option<Instant>,
}

impl LiveCodecs {
    /// Forgets the implementations that have released their resources, and returns the
    /// number of implementations in use by the codecs of the global with `key`, and by the
    /// codecs of the thread.
    fn count(&mut self, key: usize) -> (usize, usize) {
        let mut of_thread = 0;
        let mut of_global = 0;
        self.by_global.retain(|global, codecs| {
            codecs.retain(|codec| codec.resources.strong_count() > 0);
            let in_use = codecs.iter().filter(|codec| codec.is_in_use()).count();
            of_thread += in_use;
            if *global == key {
                of_global = in_use;
            }
            !codecs.is_empty()
        });
        (of_global, of_thread)
    }

    /// Whether the global with `key` can have one more codec implementation.
    fn has_room(&mut self, key: usize) -> bool {
        let (of_global, of_thread) = self.count(key);
        of_global < MAX_LIVE_CODECS &&
            of_thread < MAX_LIVE_CODECS_OF_THREAD &&
            self.by_global.get(&key).map_or(0, Vec::len) < MAX_LIVE_AND_ENDING_CODECS
    }

    /// The codec that is reclaimed so that the global with `key` can have one more codec
    /// implementation: see [`reclaim_codec_for`].
    fn codec_to_reclaim_for(&mut self, key: usize) -> Option<Rc<dyn LiveHost>> {
        let (of_global, of_thread) = self.count(key);
        if of_global >= MAX_LIVE_CODECS || of_thread < MAX_LIVE_CODECS_OF_THREAD {
            return None;
        }
        let now = Instant::now();
        let mut best: Option<(bool, usize, Instant, &Rc<dyn LiveHost>)> = None;
        for (_, codecs) in self.by_global.iter().filter(|(global, _)| **global != key) {
            let in_use = codecs.iter().filter(|codec| codec.is_in_use()).count();
            for codec in codecs.iter().filter(|codec| codec.is_in_use()) {
                let Some(host) = self.hosts.get(&codec.host) else {
                    continue;
                };
                let Some(Reclaimable {
                    in_suspended_document,
                    last_active,
                }) = host.reclaimable(now)
                else {
                    continue;
                };
                if !in_suspended_document && in_use <= of_global {
                    continue;
                }
                // Codecs of suspended documents come first, then those of the global that
                // has most codecs, and then the one that was last active longest ago.
                let is_better = best.is_none_or(|(suspended, count, since, _)| {
                    (
                        in_suspended_document,
                        in_use,
                        std::cmp::Reverse(last_active),
                    ) > (suspended, count, std::cmp::Reverse(since))
                });
                if is_better {
                    best = Some((in_suspended_document, in_use, last_active, host));
                }
            }
        }
        best.map(|(_, _, _, host)| host.clone())
    }
}

thread_local! {
    static LIVE_CODECS: RefCell<LiveCodecs> = RefCell::default();
}

fn global_key(global: &GlobalScope) -> usize {
    std::ptr::from_ref(global) as usize
}

/// Whether `global` was torn down, or is about to be. Script of other globals can still get
/// at its codecs, such as the parent of a frame that was removed, but none of their tasks
/// run any more: no event of a codec implementation would ever be handled.
fn is_torn_down(global: &GlobalScope) -> bool {
    if let Some(window) = global.downcast::<Window>() {
        !window.is_alive()
    } else if let Some(worker) = global.downcast::<WorkerGlobalScope>() {
        worker.is_closing()
    } else {
        false
    }
}

/// Whether `global` is the window of a document that is not fully active, such as one that
/// was navigated away from and is kept in the session history. Its timers and tasks wait
/// until it is fully active again.
///
/// A worker does not know this of the documents that own it, and it keeps running. But it
/// has a thread, and so a limit, of its own, and no other global's codecs to make way for.
fn is_suspended(global: &GlobalScope) -> bool {
    global
        .downcast::<Window>()
        .is_some_and(|window| !window.Document().is_fully_active())
}

/// Releases the codec implementations of the codecs of `global`, which makes them stop
/// their threads and pipelines and let go of their interfaces, without waiting for that.
/// This is done when the global goes away: codecs with unfinished work would otherwise stay
/// around for as long as the thread.
pub(crate) fn release_codecs_of_global(global: &GlobalScope) {
    let key = global_key(global);
    let hosts: Vec<Rc<dyn LiveHost>> = LIVE_CODECS.with_borrow_mut(|live| {
        live.by_global.remove(&key);
        live.hosts.values().cloned().collect()
    });
    for host in hosts {
        host.abandon_if_of(key);
    }
}

/// Makes room for a codec implementation of the global with `key` when the codecs of the
/// thread have as many as they can have together, by reclaiming a codec of another global.
/// Returns whether a codec was reclaimed.
///
/// <https://w3c.github.io/webcodecs/#resource-reclamation>: "When resources are constrained,
/// a User Agent MAY proactively reclaim codecs", but not "a codec that is both active and
/// in the foreground", and not most active codecs in the background either.
///
/// The codecs of documents that are not fully active go first, whatever they were doing:
/// they can not make progress. After those, only inactive codecs are reclaimed: those without unfinished work that have
/// been quiet for ten seconds, not counting time in which their thread did not get to
/// run. The codec is taken from the global that has most of them, and only from one
/// that has more than the global that is asking, so that globals with many idle codecs make
/// way for those with few, and not the other way around.
fn reclaim_codec_for(key: usize) -> bool {
    let host = LIVE_CODECS.with_borrow_mut(|live| live.codec_to_reclaim_for(key));
    match host {
        Some(host) => {
            host.reclaim();
            true
        },
        None => false,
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
    /// It is created when there is work for it, and released after a flush. In between it
    /// holds the state that decoding or encoding the next input depends on.
    #[no_trace]
    #[ignore_malloc_size_of = "owned by the media backend"]
    codec: Rc<CodecSlot>,
    /// Keeps the interface alive while it has unfinished work: control messages to run,
    /// inputs that the implementation has not processed, events of the implementation that
    /// have not been handled, or flushes to complete. With an implementation it also stays
    /// alive until it has been quiet for [`OUTPUT_GRACE_PERIOD`]. After that, a codec that
    /// the page can not reach any more is collected, which releases its implementation.
    #[ignore_malloc_size_of = "a reference to this object"]
    keep_alive: DomRefCell<Option<Trusted<EventTarget>>>,
    /// The number of events of codec implementations of this interface that are on their
    /// way to it as tasks.
    #[no_trace]
    #[ignore_malloc_size_of = "a counter"]
    undispatched_events: Arc<AtomicUsize>,
    /// For how long the codec had been quiet at [`CodecCore::quiet_checked_at`]: see
    /// [`CodecCore::quiet_for`].
    #[ignore_malloc_size_of = "a duration"]
    quiet_for: Cell<Duration>,
    #[ignore_malloc_size_of = "a point in time"]
    quiet_checked_at: Cell<Instant>,
    /// Whether [`LiveHost::check_quiet`] is going to run.
    quiet_check_scheduled: Cell<bool>,
    /// Identifies the interface among the codecs of the thread.
    id: u64,
    /// When the interface was last given work, or last got an event of its implementation.
    #[ignore_malloc_size_of = "a point in time"]
    last_active: Cell<Instant>,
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
            keep_alive: DomRefCell::new(None),
            undispatched_events: Arc::default(),
            quiet_for: Cell::new(Duration::ZERO),
            quiet_checked_at: Cell::new(Instant::now()),
            quiet_check_scheduled: Cell::new(false),
            id: LIVE_CODECS.with_borrow_mut(|live| {
                live.next_host += 1;
                live.next_host
            }),
            last_active: Cell::new(Instant::now()),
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

    fn has_unfinished_work(&self) -> bool {
        !self.control_messages.borrow().is_empty() ||
            !self.in_flight.borrow().is_empty() ||
            !self.pending_flush_promises.borrow().is_empty() ||
            self.undispatched_events.load(Ordering::Acquire) > 0
    }

    /// For how long the codec has been quiet: without being given work, and without an
    /// event of its implementation.
    ///
    /// This is not the time since it was last active. It is added up in steps, each time
    /// that the codec is looked at, and a step counts for no more than two check intervals.
    /// Time in which the thread of the codec did not get to run, for instance because a
    /// page kept it busy, therefore hardly counts: in that time the codec could neither be
    /// given work nor handle its events, so that it says nothing about the codec.
    fn quiet_for(&self, now: Instant) -> Duration {
        let step = now.saturating_duration_since(self.quiet_checked_at.get());
        self.quiet_for.get() + step.min(2 * QUIET_CHECK_INTERVAL)
    }
}

impl Drop for CodecCore {
    fn drop(&mut self) {
        // The thread may be shutting down, in which case there is nothing to remove.
        let host = LIVE_CODECS
            .try_with(|live| live.try_borrow_mut().ok()?.hosts.remove(&self.id))
            .ok()
            .flatten();
        drop(host);
    }
}

/// Records that `host` was given work, or handled an event of its implementation.
fn note_activity<T: CodecHost + 'static>(host: &T) {
    let core = host.core();
    let now = Instant::now();
    core.last_active.set(now);
    core.quiet_for.set(Duration::ZERO);
    core.quiet_checked_at.set(now);
    update_keep_alive(host);
}

/// Makes `host` stay alive for as long as it has unfinished work, and while outputs of work
/// that its implementation took can still be on their way: see [`OUTPUT_GRACE_PERIOD`].
fn update_keep_alive<T: CodecHost + 'static>(host: &T) {
    let core = host.core();
    if is_torn_down(&host.global()) {
        // Whatever work is left is never going to be finished.
        core.keep_alive.borrow_mut().take();
        return;
    }
    let now = Instant::now();
    let has_codec = core.codec.borrow().is_some();
    let has_work = core.has_unfinished_work();
    if has_work {
        // The codec is not quiet.
        core.quiet_for.set(Duration::ZERO);
        core.quiet_checked_at.set(now);
    }
    let quiet_for = core.quiet_for(now);
    // Without an implementation there are no outputs to come.
    if has_work || (has_codec && quiet_for < OUTPUT_GRACE_PERIOD) {
        let mut keep_alive = core.keep_alive.borrow_mut();
        if keep_alive.is_none() {
            *keep_alive = Some(Trusted::new(host.upcast::<EventTarget>()));
        }
    } else {
        core.keep_alive.borrow_mut().take();
    }
    // A quiet codec with an implementation is looked at again until it is inactive. (When
    // it has work, the events that finish the work get here.)
    if has_work || !has_codec || quiet_for >= INACTIVE_AFTER {
        return;
    }
    if core.quiet_check_scheduled.replace(true) {
        return;
    }
    let id = core.id;
    host.global().run_steps_after_a_timeout(
        DOMString::from_static("webcodecs-quiet-check"),
        QUIET_CHECK_INTERVAL.as_millis() as i64,
        move |_, _| {
            let host = LIVE_CODECS.with_borrow(|live| live.hosts.get(&id).cloned());
            if let Some(host) = host {
                host.check_quiet();
            }
        },
    );
}

/// Counts an event of a codec implementation as undispatched for as long as it exists.
struct UndispatchedEvent(Arc<AtomicUsize>);

impl UndispatchedEvent {
    fn new(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter.clone())
    }
}

impl Drop for UndispatchedEvent {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Implemented by the four codec interfaces.
pub(crate) trait CodecHost:
    DomObject + DomGlobal + Castable + DerivedFrom<EventTarget> + WeakReferenceable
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

/// A sink that turns the events of a codec implementation into tasks for `host`, for as long
/// as `host` exists. The sink does not keep it alive: see [`CodecCore::keep_alive`].
fn event_sink<T: CodecHost + 'static>(host: &T) -> CodecEventSink {
    let core = host.core();
    let epoch = core.epoch.get();
    let id = core.id;
    LIVE_CODECS.with_borrow_mut(|live| {
        live.hosts
            .entry(id)
            .or_insert_with(|| Rc::new(WeakRef::new(host)));
    });
    let task_source = host
        .global()
        .task_manager()
        .media_element_task_source()
        .to_sendable();
    let task_source = Mutex::new(task_source);
    let undispatched_events = core.undispatched_events.clone();
    Box::new(move |event| {
        // Until the task has run, or was dropped, the codec has unfinished work.
        let undispatched = UndispatchedEvent::new(&undispatched_events);
        task_source
            .lock()
            .unwrap()
            .queue(task!(webcodecs_codec_event: move |cx| {
                drop(undispatched);
                let host = LIVE_CODECS.with_borrow(|live| live.hosts.get(&id).cloned());
                if let Some(host) = host {
                    host.handle_event(cx, epoch, event);
                }
            }));
    })
}

#[expect(unsafe_code)]
fn collect_garbage(cx: &mut JSContext) {
    // SAFETY: `cx` is the context of this thread, and it is borrowed mutably: no unrooted
    // reference to a garbage-collected thing is live.
    unsafe { JS_GC(cx, GCReason::API) };
}

/// Makes sure that `host` has a codec implementation, set up with the active configuration.
fn ensure_codec<T: CodecHost + 'static>(cx: &mut JSContext, host: &T) -> Result<(), Error> {
    let core = host.core();
    if core.codec.borrow().is_some() {
        return Ok(());
    }
    // A page can not have more codec implementations than a generous number, and neither
    // can the pages of a thread together: each of them takes a thread and a pipeline.
    let global = host.global();
    if is_torn_down(&global) {
        // The work would never be finished, and nothing would release the implementation.
        return Err(Error::InvalidState(Some(
            "The document or worker of the codec is gone".to_owned(),
        )));
    }
    let key = global_key(&global);
    let mut collected = false;
    while !LIVE_CODECS.with_borrow_mut(|live| live.has_room(key)) {
        // Codecs without unfinished work that the page can not reach any more only hold on
        // to their implementations until they are collected: do that now.
        let now = Instant::now();
        let futile = LIVE_CODECS.with_borrow(|live| {
            live.futile_collection
                .is_some_and(|at| now.saturating_duration_since(at) < FUTILE_COLLECTION_PAUSE)
        });
        if !collected && !futile {
            collected = true;
            collect_garbage(cx);
            continue;
        }
        if collected {
            LIVE_CODECS.with_borrow_mut(|live| live.futile_collection = Some(now));
        }
        // A document that is not fully active itself does not take codecs from others.
        if !is_suspended(&global) && reclaim_codec_for(key) {
            continue;
        }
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
    LIVE_CODECS.with_borrow_mut(|live| {
        live.by_global.entry(key).or_default().push(LiveCodec {
            slot: Rc::downgrade(&core.codec),
            resources,
            host: core.id,
        })
    });
    note_activity(host);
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
fn process_control_messages<T: CodecHost + 'static>(cx: &mut JSContext, host: &T) {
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
                if let Err(error) = ensure_codec(cx, host) {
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
    cx: &mut JSContext,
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
    process_control_messages(cx, host);
    note_activity(host);
    Ok(config_id)
}

/// The steps that the `decode()` and `encode()` methods have in common, after their checks.
/// <https://w3c.github.io/webcodecs/#dom-videodecoder-decode>
pub(crate) fn enqueue<T: CodecHost + 'static>(cx: &mut JSContext, host: &T, input: PendingInput) {
    let core = host.core();
    // Increment [[decodeQueueSize]].
    core.queue_size.set(core.queue_size.get().saturating_add(1));
    // Queue a control message to decode the chunk.
    core.control_messages
        .borrow_mut()
        .push_back(ControlMessage::Input(input));
    // Process the control message queue.
    process_control_messages(cx, host);
    note_activity(host);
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
    process_control_messages(cx, host);
    note_activity(host);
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
    update_keep_alive(host);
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
        // This may have been the last thing that kept the codec alive.
        update_keep_alive(host);
        return;
    }
    note_activity(host);
    match event {
        // Queue a task to run the Output algorithm with the decoded or encoded outputs.
        CodecEvent::Output(output) => host.handle_output(cx, output),
        // If [[codec saturated]] equals true and [[codec implementation]] is no longer
        // saturated, queue a task to perform the following steps: assign false to
        // [[codec saturated]], and process the control message queue.
        CodecEvent::InputProcessed => {
            core.in_flight.borrow_mut().pop_front();
            process_control_messages(cx, host);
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
            // After a flush the codec implementation is idle, and holds no state that
            // later inputs depend on. Unless more work was queued in the meantime, release
            // it and its system resources.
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
    update_keep_alive(host);
}
