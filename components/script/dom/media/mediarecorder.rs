/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::Duration;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::ToJSValConvertible;
use js::jsval::UndefinedValue;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{reflect_dom_object, reflect_dom_object_with_proto};
use servo_constellation_traits::BlobImpl;
use servo_media::ServoMedia;
use servo_media::streams::MediaStreamType;
use servo_media::streams::recorder::{
    MediaRecorder as BackendMediaRecorder, MediaRecorderBitrateMode, MediaRecorderError,
    MediaRecorderEvent, MediaRecorderEventSink, MediaRecorderOptions as BackendOptions,
};
use servo_media::streams::registry::MediaStreamId;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::MediaRecorderBinding::{
    BitrateMode, MediaRecorderMethods, MediaRecorderOptions, RecordingState,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::blob::{Blob, normalize_type_string};
use crate::dom::domexception::DOMException;
use crate::dom::errorevent::ErrorEvent;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::media::blobevent::BlobEvent;
use crate::dom::mediastream::MediaStream;
use crate::dom::mediastreamtrack::MediaStreamTrack;
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;
use crate::tasks::task_source::SendableTaskSource;

/// The video bitrate used when the page does not constrain it.
const DEFAULT_VIDEO_BITS_PER_SECOND: u32 = 2_500_000;
/// The audio bitrate used when the page does not constrain it.
const DEFAULT_AUDIO_BITS_PER_SECOND: u32 = 128_000;

/// The number of recordings that the `MediaRecorder`s of one global can have in progress at
/// the same time. Each of them takes a thread and a media pipeline with an encoder for every
/// track. (The media backend limits the recordings of the whole process on top of this.)
const MAX_ACTIVE_RECORDINGS: usize = 8;

thread_local! {
    /// The number of recordings in progress of the globals of this thread, by the address
    /// of the global.
    static ACTIVE_RECORDINGS: RefCell<HashMap<usize, usize>> = RefCell::default();
}

fn global_key(global: &GlobalScope) -> usize {
    std::ptr::from_ref(global) as usize
}

fn has_room_for_recording(global: &GlobalScope) -> bool {
    ACTIVE_RECORDINGS.with_borrow(|recordings| {
        recordings.get(&global_key(global)).copied().unwrap_or(0) < MAX_ACTIVE_RECORDINGS
    })
}

fn recording_started(global: &GlobalScope) {
    ACTIVE_RECORDINGS.with_borrow_mut(|recordings| {
        *recordings.entry(global_key(global)).or_default() += 1;
    });
}

fn recording_ended(global: &GlobalScope) {
    ACTIVE_RECORDINGS.with_borrow_mut(|recordings| {
        let key = global_key(global);
        match recordings.get_mut(&key) {
            Some(count) if *count > 1 => *count -= 1,
            _ => {
                recordings.remove(&key);
            },
        }
    });
}

/// Forgets the recordings of `global`, which is done when the global goes away: its
/// address may be used for another global later.
pub(crate) fn forget_recordings_of_global(global: &GlobalScope) {
    ACTIVE_RECORDINGS.with_borrow_mut(|recordings| {
        recordings.remove(&global_key(global));
    });
}

/// <https://w3c.github.io/mediacapture-record/#mediarecorder-api>
#[dom_struct]
pub(crate) struct MediaRecorder {
    eventtarget: EventTarget,
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-stream>
    stream: Dom<MediaStream>,
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-constrainedmimetype-slot>
    constrained_mime_type: DOMString,
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-mimetype>
    mime_type: DomRefCell<DOMString>,
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-state>
    state: Cell<RecordingState>,
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-videobitspersecond>
    video_bits_per_second: u32,
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-audiobitspersecond>
    audio_bits_per_second: u32,
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-audiobitratemode>
    audio_bitrate_mode: BitrateMode,
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-videokeyframeintervalduration-slot>
    video_key_frame_interval_duration: Option<f64>,
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-videokeyframeintervalcount-slot>
    video_key_frame_interval_count: Option<u32>,
    /// The backend recording in progress, if any.
    #[ignore_malloc_size_of = "defined in servo-media"]
    #[no_trace]
    recorder: DomRefCell<Option<Box<dyn BackendMediaRecorder>>>,
    /// The tracks recorded by the recording in progress.
    recorded_tracks: DomRefCell<Vec<Dom<MediaStreamTrack>>>,
    /// Identifies the current recording, so that events of a previous recording of
    /// this object which are still in flight do not affect the state of a new one.
    generation: Cell<u64>,
}

/// Queues a task on the event loop of a [`MediaRecorder`] for each event reported by
/// the media backend, which runs the recording on its own threads.
struct RecordingEventSink {
    recorder: Trusted<MediaRecorder>,
    task_source: SendableTaskSource,
    generation: u64,
    mime_type: String,
}

impl MediaRecorderEventSink for RecordingEventSink {
    fn send(&self, event: MediaRecorderEvent) -> bool {
        if self.is_closed() {
            return false;
        }
        let recorder = self.recorder.clone();
        let generation = self.generation;
        let mime_type = self.mime_type.clone();
        self.task_source
            .queue(task!(media_recorder_event: move |cx| {
                recorder.root().handle_event(cx, generation, &mime_type, event);
            }));
        true
    }

    fn is_closed(&self) -> bool {
        // The tasks of a document which is gone are cancelled.
        self.task_source.canceller.cancelled()
    }
}

impl MediaRecorder {
    fn new_inherited(stream: &MediaStream, options: &MediaRecorderOptions) -> MediaRecorder {
        // <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-mediarecorder>
        // Initialize the videoBitsPerSecond and audioBitsPerSecond attributes to the
        // values of the corresponding members of options, if present, and to values
        // the User Agent deems reasonable otherwise.
        let mut video_bits_per_second = options
            .videoBitsPerSecond
            .unwrap_or(DEFAULT_VIDEO_BITS_PER_SECOND);
        let mut audio_bits_per_second = options
            .audioBitsPerSecond
            .unwrap_or(DEFAULT_AUDIO_BITS_PER_SECOND);
        if let Some(bits_per_second) = options.bitsPerSecond {
            // [[ConstrainedBitsPerSecond]]: "set recorder's videoBitsPerSecond and
            // audioBitsPerSecond attributes to values the User Agent deems reasonable
            // for the respective media types, [...] such that the sum of
            // videoBitsPerSecond and audioBitsPerSecond is close to the value of
            // recorder's [[ConstrainedBitsPerSecond]] slot".
            audio_bits_per_second = DEFAULT_AUDIO_BITS_PER_SECOND.min(bits_per_second / 5);
            video_bits_per_second = bits_per_second - audio_bits_per_second;
        }

        MediaRecorder {
            eventtarget: EventTarget::new_inherited(),
            stream: Dom::from_ref(stream),
            constrained_mime_type: options.mimeType.clone(),
            mime_type: DomRefCell::new(options.mimeType.clone()),
            state: Cell::new(RecordingState::Inactive),
            video_bits_per_second,
            audio_bits_per_second,
            audio_bitrate_mode: options.audioBitrateMode,
            video_key_frame_interval_duration: options
                .videoKeyFrameIntervalDuration
                .map(|duration| *duration),
            video_key_frame_interval_count: options.videoKeyFrameIntervalCount,
            recorder: DomRefCell::new(None),
            recorded_tracks: DomRefCell::new(vec![]),
            generation: Cell::new(0),
        }
    }

    fn task_source(&self) -> SendableTaskSource {
        self.global()
            .task_manager()
            .dom_manipulation_task_source()
            .into()
    }

    /// The sink through which the backend reports the progress of the recording
    /// identified by `generation`, which records as `mime_type`.
    fn event_sink(&self, generation: u64, mime_type: String) -> Box<dyn MediaRecorderEventSink> {
        Box::new(RecordingEventSink {
            recorder: Trusted::new(self),
            task_source: self.task_source(),
            generation,
            mime_type,
        })
    }

    /// <https://w3c.github.io/mediacapture-record/#inactivate-the-recorder>
    ///
    /// Returns the backend recording which was in progress, which still has to be
    /// told to stop gathering data.
    fn inactivate(&self) -> Option<Box<dyn BackendMediaRecorder>> {
        // Step 1. Set recorder's mimeType attribute to the value of the
        // [[ConstrainedMimeType]] slot.
        *self.mime_type.borrow_mut() = self.constrained_mime_type.clone();
        // Step 2. Set recorder's state attribute to inactive.
        self.state.set(RecordingState::Inactive);
        // Step 3 only applies to user agents which change the bitrate attributes
        // while recording.
        self.stream.unregister_recorder(self);
        for track in self.recorded_tracks.borrow().iter() {
            track.unregister_recorder(self);
        }
        self.recorded_tracks.borrow_mut().clear();
        let recorder = self.recorder.borrow_mut().take();
        if recorder.is_some() {
            recording_ended(&self.global());
        }
        recorder
    }

    /// Whether `generation` identifies a recording of this object which has not been
    /// inactivated yet.
    fn is_active_recording(&self, generation: u64) -> bool {
        generation == self.generation.get() && self.state.get() != RecordingState::Inactive
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-start>
    ///
    /// > If at any point, a track is added to or removed from stream's track set, the
    /// > UA MUST stop gathering data, and queue a task, using the DOM manipulation
    /// > task source, that runs the following steps:
    pub(crate) fn stream_track_set_changed(&self) {
        if self.state.get() == RecordingState::Inactive {
            return;
        }
        let this = Trusted::new(self);
        let generation = self.generation.get();
        self.task_source()
            .queue(task!(media_recorder_track_set_changed: move |cx| {
                let this = this.root();
                // The recording may have been stopped in the meantime.
                if !this.is_active_recording(generation) {
                    return;
                }
                // Step 1. Inactivate the recorder with recorder.
                let recorder = this.inactivate();
                // Step 2. Fire an error event named InvalidModificationError at recorder.
                this.fire_error_event(
                    cx,
                    "InvalidModificationError",
                    "The track set of the recorded MediaStream changed",
                );
                // Step 3. Fire a blob event named dataavailable at recorder with blob.
                // Step 4. Fire an event named stop at recorder.
                // Both are reported by the backend once it has stopped gathering data,
                // on the same task source and therefore after the error event.
                if let Some(recorder) = recorder {
                    recorder.stop();
                }
            }));
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-start>
    ///
    /// > If all recorded tracks become ended, then stop gathering data, and queue a
    /// > task, using the DOM manipulation task source, that runs the following steps:
    pub(crate) fn recorded_track_ended(&self, ended: &MediaStreamTrack) {
        if self.state.get() == RecordingState::Inactive {
            return;
        }
        // An ended track produces no more data: keep whatever its source still
        // produces out of the recording, unless another live track which is being
        // recorded (a clone) shares that source.
        let id = ended.id();
        let source_still_recorded = self
            .recorded_tracks
            .borrow()
            .iter()
            .any(|track| !track.is_ended() && track.id() == id);
        if !source_still_recorded {
            if let Some(recorder) = self.recorder.borrow().as_ref() {
                recorder.end_track(&id);
            }
        }
        if self
            .recorded_tracks
            .borrow()
            .iter()
            .any(|track| !track.is_ended())
        {
            return;
        }
        let this = Trusted::new(self);
        let generation = self.generation.get();
        self.task_source()
            .queue(task!(media_recorder_tracks_ended: move |_cx| {
                let this = this.root();
                if !this.is_active_recording(generation) {
                    return;
                }
                // Step 1. Inactivate the recorder with recorder.
                // Step 2. Fire a blob event named dataavailable at recorder with blob.
                // Step 3. Fire an event named stop at recorder.
                // Both events are reported by the backend once it has stopped
                // gathering data.
                if let Some(recorder) = this.inactivate() {
                    recorder.stop();
                }
            }));
    }

    /// <https://w3c.github.io/mediacapture-record/#fire-an-error-event>
    fn fire_error_event(&self, cx: &mut JSContext, name: &str, message: &str) {
        let global = self.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();
        let exception = reflect_dom_object(
            cx,
            Box::new(DOMException::new_inherited(
                DOMString::from(message),
                DOMString::from(name),
            )),
            &*global,
        );
        rooted!(&in(cx) let mut error = UndefinedValue());
        exception.to_jsval(cx, error.handle_mut());
        let event = ErrorEvent::new(
            cx,
            &global,
            Atom::from("error"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
            DOMString::from(message),
            DOMString::new(),
            0,
            0,
            error.handle(),
        );
        event.upcast::<Event>().fire(cx, self.upcast());
    }

    /// Handle an event of the backend recording identified by `generation`, which
    /// records as `mime_type`.
    fn handle_event(
        &self,
        cx: &mut JSContext,
        generation: u64,
        mime_type: &str,
        event: MediaRecorderEvent,
    ) {
        let global = self.global();
        let target = self.upcast::<EventTarget>();
        match event {
            MediaRecorderEvent::Started => {
                // <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-start>
                // In parallel step 3.3. Set recorder's mimeType attribute to
                // extendedMimeType.
                if self.is_active_recording(generation) {
                    *self.mime_type.borrow_mut() = DOMString::from(mime_type);
                }
                // In parallel step 3.4. Fire an event named start at recorder.
                target.fire_event(cx, Atom::from("start"));
            },
            MediaRecorderEvent::Paused => {
                target.fire_event(cx, Atom::from("pause"));
            },
            MediaRecorderEvent::Resumed => {
                target.fire_event(cx, Atom::from("resume"));
            },
            MediaRecorderEvent::Data { data, timecode } => {
                // "fire a blob event named dataavailable at recorder with blob"
                let blob = Blob::new(
                    cx,
                    &global,
                    BlobImpl::new_from_bytes(data, normalize_type_string(mime_type)),
                );
                let event =
                    BlobEvent::new(cx, &global, Atom::from("dataavailable"), &blob, timecode);
                event.upcast::<Event>().fire(cx, target);
            },
            MediaRecorderEvent::Error(message) => {
                // "If the UA at any point is unable to continue gathering data [...]":
                // Step 1. Inactivate the recorder with recorder.
                if self.is_active_recording(generation) {
                    self.inactivate();
                }
                // Step 2. Fire an error event named UnknownError at recorder.
                self.fire_error_event(cx, "UnknownError", &message);
                // Steps 3 and 4: the backend follows a fatal error with the data
                // gathered so far and the end of the recording.
            },
            MediaRecorderEvent::Stopped => {
                if self.is_active_recording(generation) {
                    self.inactivate();
                }
                target.fire_event(cx, Atom::from("stop"));
            },
        }
    }
}

impl MediaRecorderMethods<crate::DomTypeHolder> for MediaRecorder {
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-mediarecorder>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        stream: &MediaStream,
        options: &MediaRecorderOptions,
    ) -> Fallible<DomRoot<MediaRecorder>> {
        // Step 4. If invoking is type supported with type returns false, throw a
        // NotSupportedError DOMException and abort these steps. (The empty string is
        // always supported; which container and codecs it stands for is decided when
        // the recording starts.)
        if !options.mimeType.is_empty() &&
            !ServoMedia::get().is_media_recorder_type_supported(&options.mimeType.str())
        {
            return Err(Error::NotSupported(Some(format!(
                "Unsupported recording type '{}'",
                options.mimeType
            ))));
        }
        Ok(reflect_dom_object_with_proto(
            cx,
            Box::new(MediaRecorder::new_inherited(stream, options)),
            window.as_global_scope(),
            proto,
        ))
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-stream>
    fn Stream(&self) -> DomRoot<MediaStream> {
        DomRoot::from_ref(&*self.stream)
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-mimetype>
    fn MimeType(&self) -> DOMString {
        self.mime_type.borrow().clone()
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-state>
    fn State(&self) -> RecordingState {
        self.state.get()
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-videobitspersecond>
    fn VideoBitsPerSecond(&self) -> u32 {
        self.video_bits_per_second
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-audiobitspersecond>
    fn AudioBitsPerSecond(&self) -> u32 {
        self.audio_bits_per_second
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-audiobitratemode>
    fn AudioBitrateMode(&self) -> BitrateMode {
        self.audio_bitrate_mode
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-start>
    fn Start(&self, timeslice: Option<u32>) -> ErrorResult {
        // Step 4. Let tracks be the set of live tracks in stream's track set.
        let tracks: Vec<_> = self
            .stream
            .get_tracks()
            .iter()
            .filter(|track| !track.is_ended())
            .map(|track| DomRoot::from_ref(&**track))
            .collect();

        // Step 5. If the value of recorder's state attribute is not inactive, throw an
        // InvalidStateError DOMException and abort these steps.
        if self.state.get() != RecordingState::Inactive {
            return Err(Error::InvalidState(Some(
                "The MediaRecorder is already recording".to_owned(),
            )));
        }

        // The window of the recorder can be gone while script of another one still holds the
        // recorder, such as the parent of a frame that was removed. None of its tasks run
        // any more, so that nothing about a recording would ever be reported, and nothing
        // would end it. The specification does not say what happens then.
        if !self.global().as_window().is_alive() {
            return Err(Error::InvalidState(Some(
                "The document of the MediaRecorder is gone".to_owned(),
            )));
        }

        // Step 6 (isolation properties) does not apply: a canvas which is not
        // origin-clean cannot be captured in the first place.

        // Step 7. If stream is inactive, throw a NotSupportedError DOMException and
        // abort these steps.
        if tracks.is_empty() {
            return Err(Error::NotSupported(Some(
                "The MediaStream has no live tracks to record".to_owned(),
            )));
        }

        // Step 12. If both videoKeyFrameIntervalDuration and videoKeyFrameIntervalCount
        // are not null, then throw a NotSupportedError DOMException.
        if self.video_key_frame_interval_duration.is_some() &&
            self.video_key_frame_interval_count.is_some()
        {
            return Err(Error::NotSupported(Some(
                "videoKeyFrameIntervalDuration and videoKeyFrameIntervalCount are exclusive"
                    .to_owned(),
            )));
        }

        // Step 8. Constrain the configuration of recorder to the media type, container,
        // and codec specified in the [[ConstrainedMimeType]] slot. The container and
        // codecs it leaves unspecified are chosen here (first step run in parallel).
        let has_audio = tracks.iter().any(|t| t.ty() == MediaStreamType::Audio);
        let has_video = tracks.iter().any(|t| t.ty() == MediaStreamType::Video);
        let media = ServoMedia::get();
        let Some(mime_type) = media.resolve_media_recorder_mime_type(
            &self.constrained_mime_type.str(),
            has_audio,
            has_video,
        ) else {
            return Err(Error::NotSupported(Some(
                "The stream cannot be recorded with this configuration".to_owned(),
            )));
        };

        let ids: Vec<MediaStreamId> = tracks
            .iter()
            .map(|track| {
                // Make sure a recording of an idle source starts with its current
                // content.
                track.request_frame();
                track.id()
            })
            .collect();
        let options = BackendOptions {
            mime_type: mime_type.clone(),
            // Steps 10 and 11: the bitrates are hints for the encoders.
            audio_bits_per_second: self.audio_bits_per_second,
            video_bits_per_second: self.video_bits_per_second,
            // Step 13.
            audio_bitrate_mode: match self.audio_bitrate_mode {
                BitrateMode::Constant => MediaRecorderBitrateMode::Constant,
                BitrateMode::Variable => MediaRecorderBitrateMode::Variable,
            },
            // "once a minimum of timeslice milliseconds of data have been collected, or
            // some minimum time slice imposed by the UA, whichever is greater"
            timeslice: timeslice.map(|ms| Duration::from_millis(ms.max(1) as u64)),
            // Step 12.
            video_key_frame_interval_duration: self
                .video_key_frame_interval_duration
                .map(|ms| Duration::from_secs_f64(ms.clamp(1., 86_400_000.) / 1000.)),
            video_key_frame_interval_count: self.video_key_frame_interval_count,
        };

        // Step 14. For each track in tracks, if the User Agent cannot record the track
        // using the current configuration, then throw a NotSupportedError DOMException
        // and abort these steps.
        //
        // A recording takes a thread and a media pipeline with its encoders, so that the
        // recordings of one global, and those of the whole process, are limited in number.
        // Beyond that the user agent cannot record the tracks.
        let global = self.global();
        if !has_room_for_recording(&global) {
            return Err(Error::NotSupported(Some(format!(
                "A page cannot record with more than {MAX_ACTIVE_RECORDINGS} MediaRecorders at the same time"
            ))));
        }
        let generation = self.generation.get() + 1;
        let sink = self.event_sink(generation, mime_type);
        let recorder = match media.create_media_recorder(&ids, options, sink) {
            Ok(recorder) => recorder,
            Err(MediaRecorderError::NotSupported(message)) => {
                return Err(Error::NotSupported(Some(message)));
            },
            Err(MediaRecorderError::TooManyRecordings) => {
                return Err(Error::NotSupported(Some(
                    "Too many recordings are in progress".to_owned(),
                )));
            },
            Err(MediaRecorderError::Backend(message)) => {
                return Err(Error::Operation(Some(message)));
            },
        };

        // Step 15. Set recorder's state to recording, and run the following steps in
        // parallel: the backend starts recording the tracks and reports its progress
        // through the event sink.
        self.generation.set(generation);
        *self.recorder.borrow_mut() = Some(recorder);
        recording_started(&global);
        self.state.set(RecordingState::Recording);
        self.stream.register_recorder(self);
        for track in &tracks {
            track.register_recorder(self);
        }
        *self.recorded_tracks.borrow_mut() =
            tracks.iter().map(|track| Dom::from_ref(&**track)).collect();
        Ok(())
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-stop>
    fn Stop(&self) {
        // Step 2. If recorder's state attribute is inactive, abort these steps.
        if self.state.get() == RecordingState::Inactive {
            return;
        }
        // Step 3. Inactivate the recorder with recorder.
        let recorder = self.inactivate();
        // Step 4. Queue a task that stops gathering data, fires a blob event named
        // dataavailable at recorder with the data collected so far and then fires an
        // event named stop at recorder. The backend reports both once the encoders
        // and the muxer have been drained.
        if let Some(recorder) = recorder {
            recorder.stop();
        }
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-pause>
    fn Pause(&self) -> ErrorResult {
        match self.state.get() {
            // Step 1. If state is inactive, throw an InvalidStateError DOMException and
            // abort these steps.
            RecordingState::Inactive => Err(Error::InvalidState(Some(
                "The MediaRecorder is not recording".to_owned(),
            ))),
            // Step 2. If state is paused, abort these steps.
            RecordingState::Paused => Ok(()),
            RecordingState::Recording => {
                // Step 3. Set state to paused, and queue a task that stops gathering
                // data and fires an event named pause.
                self.state.set(RecordingState::Paused);
                if let Some(recorder) = self.recorder.borrow().as_ref() {
                    recorder.pause();
                }
                Ok(())
            },
        }
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-resume>
    fn Resume(&self) -> ErrorResult {
        match self.state.get() {
            // Step 1. If state is inactive, throw an InvalidStateError DOMException and
            // abort these steps.
            RecordingState::Inactive => Err(Error::InvalidState(Some(
                "The MediaRecorder is not recording".to_owned(),
            ))),
            // Step 2. If state is recording, abort these steps.
            RecordingState::Recording => Ok(()),
            RecordingState::Paused => {
                // Step 3. Set state to recording, and queue a task that resumes
                // gathering data and fires an event named resume.
                self.state.set(RecordingState::Recording);
                if let Some(recorder) = self.recorder.borrow().as_ref() {
                    recorder.resume();
                }
                Ok(())
            },
        }
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-requestdata>
    fn RequestData(&self) -> ErrorResult {
        // Step 1. If state is inactive throw an InvalidStateError DOMException and
        // terminate these steps.
        if self.state.get() == RecordingState::Inactive {
            return Err(Error::InvalidState(Some(
                "The MediaRecorder is not recording".to_owned(),
            )));
        }
        // Otherwise queue a task that fires a blob event named dataavailable with the
        // data collected so far, and gathers subsequent data into a new Blob.
        if let Some(recorder) = self.recorder.borrow().as_ref() {
            recorder.request_data();
        }
        Ok(())
    }

    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-istypesupported>
    fn IsTypeSupported(_: &Window, type_: DOMString) -> bool {
        ServoMedia::get().is_media_recorder_type_supported(&type_.str())
    }

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-onstart
    event_handler!(start, GetOnstart, SetOnstart);

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-onstop
    event_handler!(stop, GetOnstop, SetOnstop);

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-ondataavailable
    event_handler!(dataavailable, GetOndataavailable, SetOndataavailable);

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-onpause
    event_handler!(pause, GetOnpause, SetOnpause);

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-onresume
    event_handler!(resume, GetOnresume, SetOnresume);

    // https://w3c.github.io/mediacapture-record/#dom-mediarecorder-onerror
    event_handler!(error, GetOnerror, SetOnerror);
}
