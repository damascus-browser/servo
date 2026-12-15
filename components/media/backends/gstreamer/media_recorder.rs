/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! GStreamer implementation of
//! [MediaStream Recording](https://w3c.github.io/mediacapture-record/).
//!
//! The tracks of the recorded stream are attached to a dedicated pipeline:
//!
//! ```text
//! video stream -> videoconvert -> videoscale -> vp8enc/vp9enc --\
//!                                                  webmmux/matroskamux/oggmux -> appsink
//! audio stream -> audioconvert -> audioresample -> opusenc/vorbisenc --/
//! ```
//!
//! A recording does not take its streams over: each stream keeps running in its own
//! pipeline (or in the pipeline of the consumer which owns it) and gets one more
//! branch, `queue -> proxysink`, whose data a `proxysrc` brings into the recording
//! pipeline. The same stream can therefore be played, or recorded several times,
//! while it is being recorded.
//!
//! Each recording owns a thread which builds the pipeline, watches its bus, slices
//! the muxed output into chunks and tears everything down, so that none of the
//! media processing happens on the thread of the caller.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use data_url::mime::Mime;
use gstreamer::prelude::*;
use servo_media_streams::recorder::{
    MediaRecorder, MediaRecorderBitrateMode, MediaRecorderError, MediaRecorderEvent,
    MediaRecorderEventSink, MediaRecorderOptions,
};
use servo_media_streams::registry::{MediaStreamId, get_stream};
use servo_media_streams::{MediaStream, MediaStreamType};

use crate::BACKEND_BASE_TIME;
use crate::media_stream::GStreamerMediaStream;

/// How long a recording waits for its encoders and muxer to drain after `stop()`.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// The largest width or height of the frames of a recording: frames of larger
/// sources are scaled down, which also bounds the memory a recording can hold.
const MAX_FRAME_DIMENSION: i32 = 4096;
/// How many bytes of raw data may wait in the branch a recording adds to a stream.
const MAX_QUEUED_VIDEO_BYTES: u32 = 96 * 1024 * 1024;
const MAX_QUEUED_AUDIO_BYTES: u32 = 8 * 1024 * 1024;
/// Granularity of the recording thread loop.
const TICK: Duration = Duration::from_millis(5);
/// How often a recording checks that somebody is still listening to it.
const LIVENESS_CHECK_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Container {
    WebM,
    Matroska,
    Ogg,
}

impl Container {
    fn muxer(self) -> &'static str {
        match self {
            Container::WebM => "webmmux",
            Container::Matroska => "matroskamux",
            Container::Ogg => "oggmux",
        }
    }

    fn subtype(self) -> &'static str {
        match self {
            Container::WebM => "webm",
            Container::Matroska => "x-matroska",
            Container::Ogg => "ogg",
        }
    }

    fn supports_video(self, codec: VideoCodec) -> bool {
        match self {
            Container::WebM | Container::Matroska => {
                matches!(codec, VideoCodec::Vp8 | VideoCodec::Vp9)
            },
            Container::Ogg => false,
        }
    }

    fn supports_audio(self, codec: AudioCodec) -> bool {
        match self {
            Container::WebM | Container::Matroska | Container::Ogg => {
                matches!(codec, AudioCodec::Opus | AudioCodec::Vorbis)
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum VideoCodec {
    Vp8,
    Vp9,
}

impl VideoCodec {
    fn encoder(self) -> &'static str {
        match self {
            VideoCodec::Vp8 => "vp8enc",
            VideoCodec::Vp9 => "vp9enc",
        }
    }

    fn name(self) -> &'static str {
        match self {
            VideoCodec::Vp8 => "vp8",
            VideoCodec::Vp9 => "vp9",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum AudioCodec {
    Opus,
    Vorbis,
}

impl AudioCodec {
    fn encoder(self) -> &'static str {
        match self {
            AudioCodec::Opus => "opusenc",
            AudioCodec::Vorbis => "vorbisenc",
        }
    }

    fn name(self) -> &'static str {
        match self {
            AudioCodec::Opus => "opus",
            AudioCodec::Vorbis => "vorbis",
        }
    }
}

/// A parsed `MediaRecorder` MIME type.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RecordingFormat {
    container: Container,
    /// Whether the top-level type is `video` (as opposed to `audio`).
    is_video_type: bool,
    video: Option<VideoCodec>,
    audio: Option<AudioCodec>,
}

impl RecordingFormat {
    /// Parse a MIME type and its `codecs` parameter. Returns `None` for anything
    /// that is not a container/codec combination this backend knows how to mux.
    fn parse(mime_type: &str) -> Option<Self> {
        let mime: Mime = mime_type.trim().parse().ok()?;
        let type_ = mime.type_.to_ascii_lowercase();
        let subtype = mime.subtype.to_ascii_lowercase();
        let is_video_type = match type_.as_str() {
            "video" => true,
            "audio" => false,
            _ => return None,
        };
        let container = match (is_video_type, subtype.as_str()) {
            (_, "webm") => Container::WebM,
            (_, "x-matroska") => Container::Matroska,
            (false, "ogg") => Container::Ogg,
            _ => return None,
        };

        let mut format = RecordingFormat {
            container,
            is_video_type,
            video: None,
            audio: None,
        };
        let Some(codecs) = mime.get_parameter("codecs") else {
            return Some(format);
        };
        for codec in codecs.split(',') {
            let codec = codec.trim().to_ascii_lowercase();
            let video = match codec.as_str() {
                "vp8" | "vp8.0" => Some(VideoCodec::Vp8),
                "vp9" | "vp9.0" => Some(VideoCodec::Vp9),
                codec if codec.starts_with("vp09.") => Some(VideoCodec::Vp9),
                _ => None,
            };
            let audio = match codec.as_str() {
                "opus" => Some(AudioCodec::Opus),
                "vorbis" => Some(AudioCodec::Vorbis),
                _ => None,
            };
            match (video, audio) {
                (Some(video), _) => {
                    // An audio type cannot carry video, and only one codec per kind
                    // can be recorded.
                    if !is_video_type || format.video.is_some() || !container.supports_video(video)
                    {
                        return None;
                    }
                    format.video = Some(video);
                },
                (None, Some(audio)) => {
                    if format.audio.is_some() || !container.supports_audio(audio) {
                        return None;
                    }
                    format.audio = Some(audio);
                },
                (None, None) => return None,
            }
        }
        Some(format)
    }

    fn default_video_codec(self) -> Option<VideoCodec> {
        (self.is_video_type && self.container.supports_video(VideoCodec::Vp8))
            .then_some(VideoCodec::Vp8)
    }

    fn default_audio_codec(self) -> AudioCodec {
        AudioCodec::Opus
    }

    /// Whether the muxer and every encoder this format may need are installed.
    fn elements_available(self) -> bool {
        if !has_element(self.container.muxer()) {
            return false;
        }
        match (self.video, self.audio) {
            (None, None) => {
                // No codecs were requested: the defaults must be usable.
                self.default_video_codec()
                    .is_none_or(|codec| has_element(codec.encoder())) &&
                    has_element(self.default_audio_codec().encoder())
            },
            (video, audio) => {
                video.is_none_or(|codec| has_element(codec.encoder())) &&
                    audio.is_none_or(|codec| has_element(codec.encoder()))
            },
        }
    }

    /// Choose the codecs used to record a stream with the given kinds of tracks.
    fn resolve(mut self, has_audio: bool, has_video: bool) -> Option<Self> {
        self.video = match (has_video, self.video) {
            (true, None) => self.default_video_codec(),
            (_, video) => video,
        };
        self.audio = match (has_audio, self.audio) {
            (true, None) => Some(self.default_audio_codec()),
            (_, audio) => audio,
        };
        if !has_element(self.container.muxer()) ||
            self.video.is_some_and(|codec| !has_element(codec.encoder())) ||
            self.audio.is_some_and(|codec| !has_element(codec.encoder()))
        {
            return None;
        }
        Some(self)
    }

    fn to_mime_type(self) -> String {
        let type_ = if self.is_video_type { "video" } else { "audio" };
        let codecs: Vec<&str> = self
            .video
            .map(VideoCodec::name)
            .into_iter()
            .chain(self.audio.map(AudioCodec::name))
            .collect();
        if codecs.is_empty() {
            format!("{}/{}", type_, self.container.subtype())
        } else {
            format!(
                "{}/{};codecs={}",
                type_,
                self.container.subtype(),
                codecs.join(",")
            )
        }
    }
}

fn has_element(name: &str) -> bool {
    gstreamer::ElementFactory::find(name).is_some()
}

/// <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-istypesupported>
pub fn is_type_supported(mime_type: &str) -> bool {
    // "If type is an empty string, then return true".
    if mime_type.is_empty() {
        return true;
    }
    RecordingFormat::parse(mime_type).is_some_and(RecordingFormat::elements_available)
}

pub fn resolve_mime_type(mime_type: &str, has_audio: bool, has_video: bool) -> Option<String> {
    let format = if mime_type.is_empty() {
        RecordingFormat {
            container: Container::WebM,
            // An audio-only stream is recorded as audio/webm.
            is_video_type: has_video || !has_audio,
            video: None,
            audio: None,
        }
    } else {
        RecordingFormat::parse(mime_type)?
    };
    Some(format.resolve(has_audio, has_video)?.to_mime_type())
}

enum Command {
    Pause,
    Resume,
    RequestData,
    EndTrack(MediaStreamId),
    Stop,
}

pub struct GStreamerMediaRecorder {
    commands: Sender<Command>,
    /// For each recorded stream, the flag which keeps its data out of the recording
    /// once its track has ended.
    track_gates: Vec<(MediaStreamId, Arc<AtomicBool>)>,
}

/// Locks a mutex whose content stays consistent even if a thread panicked while
/// holding it.
fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl MediaRecorder for GStreamerMediaRecorder {
    fn end_track(&self, stream: &MediaStreamId) {
        // The gate is closed right away, on the thread of the caller: no buffer of the
        // track is let through from now on. The recording thread then finishes the
        // branch of the track so that the muxer does not wait for it.
        for (id, ended) in &self.track_gates {
            if id == stream {
                ended.store(true, Ordering::Release);
            }
        }
        let _ = self.commands.send(Command::EndTrack(*stream));
    }

    fn pause(&self) {
        let _ = self.commands.send(Command::Pause);
    }

    fn resume(&self) {
        let _ = self.commands.send(Command::Resume);
    }

    fn request_data(&self) {
        let _ = self.commands.send(Command::RequestData);
    }

    fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }
}

type RegisteredStream = Arc<Mutex<dyn MediaStream>>;

/// The number of recordings of this process whose threads have not ended yet.
static LIVE_RECORDINGS: AtomicUsize = AtomicUsize::new(0);

/// The number of recordings that a process can have, including the ones that were stopped
/// and are still releasing their pipelines. A recording has a thread of its own and a
/// pipeline with an encoder for each track and a muxer.
const MAX_LIVE_RECORDINGS: usize = 128;

/// Owned by the thread of a recording, and dropped when the thread ends.
struct LiveRecording;

impl LiveRecording {
    fn reserve() -> Option<Self> {
        if LIVE_RECORDINGS.fetch_add(1, Ordering::AcqRel) >= MAX_LIVE_RECORDINGS {
            LIVE_RECORDINGS.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(LiveRecording)
    }
}

impl Drop for LiveRecording {
    fn drop(&mut self) {
        LIVE_RECORDINGS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn create(
    streams: &[MediaStreamId],
    options: MediaRecorderOptions,
    sink: Box<dyn MediaRecorderEventSink>,
) -> Result<Box<dyn MediaRecorder>, MediaRecorderError> {
    let format = RecordingFormat::parse(&options.mime_type)
        .filter(|format| format.elements_available())
        .ok_or_else(|| {
            MediaRecorderError::NotSupported(format!(
                "Unsupported recording type '{}'",
                options.mime_type
            ))
        })?;

    // Validate the tracks up front so that unsupported configurations are reported
    // synchronously; the pipeline itself is built on the recording thread.
    let mut tracks: Vec<(MediaStreamId, RegisteredStream, MediaStreamType)> = vec![];
    let mut track_gates = vec![];
    for id in streams {
        if tracks.iter().any(|(other, ..)| other == id) {
            continue;
        }
        let stream = get_stream(id).ok_or_else(|| {
            MediaRecorderError::NotSupported("The track has no media source".to_owned())
        })?;
        let ty = {
            let stream = lock(&stream);
            if stream
                .as_any()
                .downcast_ref::<GStreamerMediaStream>()
                .is_none()
            {
                return Err(MediaRecorderError::NotSupported(
                    "The track is not backed by a GStreamer stream".to_owned(),
                ));
            }
            stream.ty()
        };
        let recordable = match ty {
            MediaStreamType::Video => format.video.is_some(),
            MediaStreamType::Audio => format.audio.is_some(),
        };
        if recordable {
            tracks.push((*id, stream, ty));
            track_gates.push((*id, Arc::new(AtomicBool::new(false))));
        }
    }
    if tracks.is_empty() {
        return Err(MediaRecorderError::NotSupported(format!(
            "No track can be recorded as '{}'",
            options.mime_type
        )));
    }

    let live_recording = LiveRecording::reserve().ok_or(MediaRecorderError::TooManyRecordings)?;

    let (commands, receiver) = mpsc::channel();
    let tracks: Vec<RecordedTrack> = tracks
        .into_iter()
        .zip(&track_gates)
        .map(|((id, stream, ty), (_, ended))| RecordedTrack {
            id,
            stream,
            ty,
            ended: ended.clone(),
        })
        .collect();
    thread::Builder::new()
        .name("MediaRecorder".to_owned())
        .spawn(move || {
            // Released when the recording has let go of its pipeline.
            let _live_recording = live_recording;
            Recording::run(format, options, tracks, sink, receiver)
        })
        .map_err(|error| MediaRecorderError::Backend(error.to_string()))?;
    Ok(Box::new(GStreamerMediaRecorder {
        commands,
        track_gates,
    }))
}

/// Tracks how much time has been spent actually recording (i.e. not paused).
struct ActiveClock {
    started: Instant,
    paused_total: Duration,
    paused_at: Option<Instant>,
}

impl ActiveClock {
    fn elapsed(&self) -> Duration {
        let until = self.paused_at.unwrap_or_else(Instant::now);
        until
            .saturating_duration_since(self.started)
            .saturating_sub(self.paused_total)
    }
}

#[derive(Default)]
struct Chunk {
    data: Vec<u8>,
    /// Recording time at which the first byte of this chunk was produced.
    begin: Option<Duration>,
}

/// State shared between the recording thread and the streaming threads.
struct Shared {
    /// Whether buffers of the recorded streams are let through to the encoders.
    gate_open: AtomicBool,
    /// Set once the recording is finishing: from then on nothing but the end-of-stream
    /// event may enter the encoding branches.
    draining: AtomicBool,
    /// Incremented each time recording (re)starts, so that each track maps its
    /// timestamps onto the recording timeline again.
    epoch: AtomicU64,
    clock: Mutex<ActiveClock>,
    chunk: Mutex<Chunk>,
}

/// A track to record, as handed to the recording thread.
struct RecordedTrack {
    id: MediaStreamId,
    stream: RegisteredStream,
    ty: MediaStreamType,
    /// Set once the track has ended, see [`MediaRecorder::end_track`].
    ended: Arc<AtomicBool>,
}

/// Per-track state of the timestamp rewriting probe.
struct TrackTimeline {
    epoch: u64,
    /// Offset in nanoseconds subtracted from the timestamps of the stream.
    offset: i128,
    last_pts: u64,
}

struct AttachedTrack {
    id: MediaStreamId,
    stream: RegisteredStream,
    /// The pipeline the stream runs in, and the `queue -> proxysink` branch which was
    /// added to it for this recording.
    stream_pipeline: gstreamer::Pipeline,
    stream_branch: [gstreamer::Element; 2],
    /// Whether the pipeline of the stream was created for this recording and still has
    /// to be started.
    start_stream_pipeline: bool,
    /// The first element of the encoding branch and its sink pad.
    branch_sink: Option<(gstreamer::Element, gstreamer::Pad)>,
    /// Set once the track has ended, see [`MediaRecorder::end_track`].
    ended: Arc<AtomicBool>,
    /// Whether the encoding branch has been told that no more data will come.
    finished: bool,
    /// The encoder of the track, if it is a video track.
    video_encoder: Option<gstreamer::Element>,
    /// The muxer and the pad of it this track is linked to, until the track is taken
    /// out of the recording (see `Recording::release_tracks_without_data`).
    mux: Option<(gstreamer::Element, gstreamer::Pad)>,
}

struct Recording {
    pipeline: gstreamer::Pipeline,
    shared: Arc<Shared>,
    tracks: Vec<AttachedTrack>,
    sink: Box<dyn MediaRecorderEventSink>,
    /// Whether the event sink is still interested in events.
    sink_alive: bool,
    /// Recording time of the beginning of the first chunk.
    first_chunk_begin: Option<Duration>,
}

impl Recording {
    fn run(
        format: RecordingFormat,
        options: MediaRecorderOptions,
        tracks: Vec<RecordedTrack>,
        sink: Box<dyn MediaRecorderEventSink>,
        commands: Receiver<Command>,
    ) {
        let shared = Arc::new(Shared {
            gate_open: AtomicBool::new(true),
            draining: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            clock: Mutex::new(ActiveClock {
                started: Instant::now(),
                paused_total: Duration::ZERO,
                paused_at: None,
            }),
            chunk: Mutex::new(Chunk::default()),
        });
        let mut recording = Recording {
            pipeline: gstreamer::Pipeline::with_name("mediarecorder"),
            shared,
            tracks: vec![],
            sink,
            sink_alive: true,
            first_chunk_begin: None,
        };

        let error = match recording.build(format, &options, tracks) {
            Ok(()) => {
                lock(&recording.shared.clock).started = Instant::now();
                match recording.pipeline.set_state(gstreamer::State::Playing) {
                    Ok(_) => {
                        recording.start_streams();
                        recording.emit(MediaRecorderEvent::Started);
                        recording.record(&options, commands)
                    },
                    Err(error) => Some(format!("Could not start the recording: {error}")),
                }
            },
            Err(error) => Some(error),
        };

        if let Some(error) = error {
            recording.emit(MediaRecorderEvent::Error(error));
        }
        // The final chunk is always reported, even when it is empty.
        recording.flush(true);
        recording.emit(MediaRecorderEvent::Stopped);
        recording.teardown();
    }

    fn emit(&mut self, event: MediaRecorderEvent) {
        if self.sink_alive {
            self.sink_alive = self.sink.send(event);
        }
    }

    /// Report the data gathered since the previous chunk.
    fn flush(&mut self, even_if_empty: bool) {
        let chunk = std::mem::take(&mut *lock(&self.shared.chunk));
        if chunk.data.is_empty() && !even_if_empty {
            return;
        }
        let begin = chunk
            .begin
            .unwrap_or_else(|| lock(&self.shared.clock).elapsed());
        let first = *self.first_chunk_begin.get_or_insert(begin);
        self.emit(MediaRecorderEvent::Data {
            data: chunk.data,
            timecode: begin.saturating_sub(first).as_secs_f64() * 1000.,
        });
    }

    fn build(
        &mut self,
        format: RecordingFormat,
        options: &MediaRecorderOptions,
        tracks: Vec<RecordedTrack>,
    ) -> Result<(), String> {
        let pipeline = self.pipeline.clone();
        // Media streams may be fed from other pipelines (through proxysink/proxysrc
        // pairs), which all share this clock and base time.
        let clock = gstreamer::SystemClock::obtain();
        pipeline.set_start_time(gstreamer::ClockTime::NONE);
        pipeline.set_base_time(*BACKEND_BASE_TIME);
        pipeline.use_clock(Some(&clock));

        let muxer = make(format.container.muxer())?;
        if muxer.find_property("streamable").is_some() {
            // The output is consumed progressively and can never be rewritten.
            muxer.set_property("streamable", true);
        }
        let appsink = gstreamer_app::AppSink::builder().sync(false).build();
        let shared = self.shared.clone();
        appsink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |appsink| {
                    let sample = appsink
                        .pull_sample()
                        .map_err(|_| gstreamer::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gstreamer::FlowError::Error)?;
                    let map = buffer
                        .map_readable()
                        .map_err(|_| gstreamer::FlowError::Error)?;
                    let elapsed = lock(&shared.clock).elapsed();
                    let mut chunk = lock(&shared.chunk);
                    chunk.begin.get_or_insert(elapsed);
                    chunk.data.extend_from_slice(map.as_slice());
                    Ok(gstreamer::FlowSuccess::Ok)
                })
                .build(),
        );
        pipeline
            .add_many([&muxer, appsink.upcast_ref()])
            .map_err(|error| error.to_string())?;
        muxer
            .link(&appsink)
            .map_err(|error| format!("Could not link the muxer: {error}"))?;

        for track in tracks {
            let ty = track.ty;
            let ended = track.ended.clone();
            let source = self.attach_stream(track)?;
            // The source may deliver data from the moment it is linked.
            let _ = source.sync_state_with_parent();

            let (elements, mux_pad_template) = match ty {
                MediaStreamType::Video => {
                    let codec = format.video.ok_or("No video codec")?;
                    let convert = make("videoconvert")?;
                    // The size of the frames of a recording cannot change: frames of a
                    // source which is resized while recording are scaled to the size of
                    // the first frame (see `install_probes`).
                    let scale = make("videoscale")?;
                    let size = make("capsfilter")?;
                    let encoder = make(codec.encoder())?;
                    configure_video_encoder(&encoder, options);
                    (vec![convert, scale, size, encoder], "video_%u")
                },
                MediaStreamType::Audio => {
                    let codec = format.audio.ok_or("No audio codec")?;
                    let convert = make("audioconvert")?;
                    let resample = make("audioresample")?;
                    let encoder = make(codec.encoder())?;
                    configure_audio_encoder(&encoder, codec, options);
                    (vec![convert, resample, encoder], "audio_%u")
                },
            };
            pipeline
                .add_many(&elements)
                .map_err(|error| error.to_string())?;
            gstreamer::Element::link_many(&elements).map_err(|error| error.to_string())?;
            source
                .link(&elements[0])
                .map_err(|error| format!("Could not link the stream: {error}"))?;
            let encoder_src = elements
                .last()
                .and_then(|encoder| encoder.static_pad("src"))
                .ok_or("The encoder has no source pad")?;
            let mux_pad = muxer
                .request_pad_simple(mux_pad_template)
                .ok_or("The muxer cannot accept this track")?;
            encoder_src
                .link(&mux_pad)
                .map_err(|error| format!("Could not link the encoder to the muxer: {error}"))?;

            let branch_sink = elements[0]
                .static_pad("sink")
                .ok_or("The encoding branch has no sink pad")?;
            let size_filter = (ty == MediaStreamType::Video).then(|| elements[2].clone());
            self.install_probes(&branch_sink, ended, size_filter);
            let track = self.tracks.last_mut().unwrap();
            track.branch_sink = Some((elements[0].clone(), branch_sink));
            track.mux = Some((muxer.clone(), mux_pad));
            if ty == MediaStreamType::Video {
                track.video_encoder = elements.last().cloned();
            }
        }
        Ok(())
    }

    /// Add a branch for this recording to the pipeline a media stream runs in, and
    /// return the element which provides its raw data in the recording pipeline.
    fn attach_stream(&mut self, track: RecordedTrack) -> Result<gstreamer::Element, String> {
        let queue = make("queue")?;
        // A recording which cannot keep up must not hold up the other consumers of the
        // stream: it loses data instead.
        queue.set_property_from_str("leaky", "downstream");
        let (max_buffers, max_bytes) = match track.ty {
            MediaStreamType::Video => (8u32, MAX_QUEUED_VIDEO_BYTES),
            MediaStreamType::Audio => (500u32, MAX_QUEUED_AUDIO_BYTES),
        };
        queue.set_property("max-size-buffers", max_buffers);
        queue.set_property("max-size-bytes", max_bytes);
        queue.set_property("max-size-time", 0u64);
        let proxysink = make("proxysink")?;
        let proxysrc = gstreamer::ElementFactory::make("proxysrc")
            .property("proxysink", &proxysink)
            .build()
            .map_err(|error| format!("Could not create the 'proxysrc' element: {error}"))?;
        self.pipeline
            .add(&proxysrc)
            .map_err(|error| error.to_string())?;

        let (stream_pipeline, start_stream_pipeline) = {
            let mut stream = lock(&track.stream);
            let stream = stream
                .as_mut_any()
                .downcast_mut::<GStreamerMediaStream>()
                .ok_or("Not a GStreamer media stream")?;
            let start_stream_pipeline = !stream.has_pipeline();
            let stream_pipeline = stream.pipeline_or_new();
            if !stream.has_pipeline() {
                return Err("The media stream could not be started".to_owned());
            }
            let result = stream_pipeline
                .add_many([&queue, &proxysink])
                .map_err(|error| error.to_string())
                .and_then(|_| queue.link(&proxysink).map_err(|error| error.to_string()))
                .and_then(|_| {
                    // The stream may be running: the branch has to be in the state of
                    // the pipeline before it is linked, because a buffer pushed into a
                    // pad which is not active yet would stop the stream for everybody.
                    proxysink
                        .sync_state_with_parent()
                        .and_then(|_| queue.sync_state_with_parent())
                        .map_err(|error| error.to_string())
                })
                .and_then(|_| {
                    // The last element of a stream is a tee: this requests a new pad.
                    stream
                        .src_element()
                        .link(&queue)
                        .map_err(|_| "The track is in use by another consumer".to_owned())
                });
            if let Err(error) = result {
                remove_stream_branch(stream, &stream_pipeline, &[queue, proxysink]);
                return Err(error);
            }
            (stream_pipeline, start_stream_pipeline)
        };
        self.tracks.push(AttachedTrack {
            id: track.id,
            ended: track.ended,
            stream: track.stream,
            stream_pipeline,
            stream_branch: [queue, proxysink],
            start_stream_pipeline,
            branch_sink: None,
            mux: None,
            finished: false,
            video_encoder: None,
        });
        Ok(proxysrc)
    }

    /// Once the recording pipeline is running: start the streams which were not, and
    /// ask the ones which were for their current content.
    fn start_streams(&mut self) {
        for track in &mut self.tracks {
            if std::mem::take(&mut track.start_stream_pipeline) {
                let _ = track.stream_pipeline.set_state(gstreamer::State::Playing);
            }
            let stream = lock(&track.stream);
            if let Some(stream) = stream.as_any().downcast_ref::<GStreamerMediaStream>() {
                stream.notify_consumer_attached();
            }
        }
    }

    /// Install the probes of the encoding branch of a track: one gates its buffers
    /// (while the recording is paused or stopping, and once the track has ended) and
    /// maps their timestamps onto the recording timeline; the other one pins the size
    /// of the video frames to the size of the first one.
    fn install_probes(
        &self,
        pad: &gstreamer::Pad,
        ended: Arc<AtomicBool>,
        size_filter: Option<gstreamer::Element>,
    ) {
        let pinned = AtomicBool::new(false);
        let shared = self.shared.clone();
        let ended_for_events = ended.clone();
        pad.add_probe(gstreamer::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            let Some(gstreamer::PadProbeData::Event(ref event)) = info.data else {
                return gstreamer::PadProbeReturn::Ok;
            };
            // Once a branch is finishing, its end-of-stream event is the last thing
            // to enter it. In particular a stream-start event of a source which only
            // starts producing now would make the muxer wait for this track again,
            // forever, since its buffers are dropped.
            if (ended_for_events.load(Ordering::Acquire) ||
                shared.draining.load(Ordering::Acquire)) &&
                event.is_serialized() &&
                event.type_() != gstreamer::EventType::Eos
            {
                return gstreamer::PadProbeReturn::Drop;
            }
            let (Some(size_filter), gstreamer::EventView::Caps(caps)) =
                (size_filter.as_ref(), event.view())
            else {
                return gstreamer::PadProbeReturn::Ok;
            };
            let size = caps.caps().structure(0).and_then(|structure| {
                Some((
                    structure.get::<i32>("width").ok()?,
                    structure.get::<i32>("height").ok()?,
                ))
            });
            if let Some((width, height)) = size {
                if width > 0 && height > 0 && !pinned.swap(true, Ordering::AcqRel) {
                    let (width, height) = recorded_frame_size(width, height);
                    let caps = gstreamer::Caps::builder("video/x-raw")
                        .field("width", width)
                        .field("height", height)
                        .field("pixel-aspect-ratio", gstreamer::Fraction::new(1, 1))
                        .build();
                    size_filter.set_property("caps", &caps);
                }
            }
            gstreamer::PadProbeReturn::Ok
        });

        let shared = self.shared.clone();
        let timeline = Mutex::new(TrackTimeline {
            epoch: u64::MAX,
            offset: 0,
            last_pts: 0,
        });
        pad.add_probe(gstreamer::PadProbeType::BUFFER, move |_, info| {
            if !shared.gate_open.load(Ordering::Acquire) || ended.load(Ordering::Acquire) {
                return gstreamer::PadProbeReturn::Drop;
            }
            let Some(gstreamer::PadProbeData::Buffer(ref mut buffer)) = info.data else {
                return gstreamer::PadProbeReturn::Ok;
            };
            let elapsed = lock(&shared.clock).elapsed().as_nanos() as i128;
            let epoch = shared.epoch.load(Ordering::Acquire);
            let mut timeline = lock(&timeline);
            let pts = buffer
                .pts()
                .map_or(elapsed + timeline.offset, |pts| pts.nseconds() as i128);
            if timeline.epoch != epoch {
                // First buffer since the recording (re)started: it is recorded at the
                // current recording time.
                timeline.epoch = epoch;
                timeline.offset = pts - elapsed;
            }
            let pts = (pts - timeline.offset).clamp(timeline.last_pts as i128, i64::MAX as i128);
            timeline.last_pts = pts as u64;
            let buffer = buffer.make_mut();
            buffer.set_pts(gstreamer::ClockTime::from_nseconds(pts as u64));
            buffer.set_dts(gstreamer::ClockTime::NONE);
            gstreamer::PadProbeReturn::Ok
        });
    }

    /// The main loop of a running recording. Returns an error message if the
    /// recording failed.
    fn record(
        &mut self,
        options: &MediaRecorderOptions,
        commands: Receiver<Command>,
    ) -> Option<String> {
        let bus = self.pipeline.bus()?;
        let timeslice = options.timeslice;
        let mut last_slice = Duration::ZERO;
        let mut last_key_frame_request = Duration::ZERO;
        let mut drain_deadline: Option<Instant> = None;
        let mut last_liveness_check = Instant::now();
        loop {
            let command = match commands.recv_timeout(TICK) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                // The handle was dropped without stopping the recording.
                Err(RecvTimeoutError::Disconnected) => Some(Command::Stop),
            };
            let stopping = drain_deadline.is_some();
            match command {
                Some(Command::Pause) if !stopping => self.set_paused(true),
                Some(Command::Resume) if !stopping => self.set_paused(false),
                Some(Command::RequestData) if !stopping => self.flush(true),
                Some(Command::EndTrack(id)) if !stopping => self.finish_tracks(Some(id)),
                Some(Command::Stop) if !stopping => {
                    self.begin_drain();
                    drain_deadline = Some(Instant::now() + DRAIN_TIMEOUT);
                },
                _ => {},
            }
            if last_liveness_check.elapsed() >= LIVENESS_CHECK_INTERVAL {
                last_liveness_check = Instant::now();
                self.sink_alive &= !self.sink.is_closed();
            }
            if !self.sink_alive {
                // Nobody is listening anymore: there is no point in gathering more
                // data, or in waiting for the pipeline to drain.
                return None;
            }

            self.release_tracks_without_data();

            while let Some(message) = bus.pop() {
                match message.view() {
                    gstreamer::MessageView::Eos(_) => return None,
                    gstreamer::MessageView::Error(error) => {
                        if drain_deadline.is_some() {
                            // Draining a recording which never received data may
                            // fail in the muxer; whatever was produced is reported.
                            log::debug!("MediaRecorder error while draining: {}", error.error());
                            return None;
                        }
                        return Some(format!(
                            "{} ({})",
                            error.error(),
                            error.debug().unwrap_or_default()
                        ));
                    },
                    _ => {},
                }
            }

            if let Some(deadline) = drain_deadline {
                if Instant::now() >= deadline {
                    log::warn!("MediaRecorder timed out waiting for its pipeline to drain");
                    return None;
                }
                continue;
            }

            let elapsed = lock(&self.shared.clock).elapsed();
            if let Some(interval) = options.video_key_frame_interval_duration {
                // "the video encoder produces a keyframe on the first frame arriving
                // after videoKeyFrameIntervalDuration milliseconds elapsed since the
                // last key frame".
                if elapsed.saturating_sub(last_key_frame_request) >= interval {
                    last_key_frame_request = elapsed;
                    self.request_key_frame();
                }
            }
            if let Some(timeslice) = timeslice {
                if elapsed.saturating_sub(last_slice) >= timeslice {
                    last_slice = elapsed;
                    self.flush(false);
                }
            }
        }
    }

    fn set_paused(&mut self, paused: bool) {
        {
            let mut clock = lock(&self.shared.clock);
            match (paused, clock.paused_at) {
                (true, None) => {
                    self.shared.gate_open.store(false, Ordering::Release);
                    clock.paused_at = Some(Instant::now());
                },
                (false, Some(paused_at)) => {
                    clock.paused_total += paused_at.elapsed();
                    clock.paused_at = None;
                    self.shared.epoch.fetch_add(1, Ordering::AcqRel);
                    self.shared.gate_open.store(true, Ordering::Release);
                },
                _ => return,
            }
        }
        self.emit(if paused {
            MediaRecorderEvent::Paused
        } else {
            MediaRecorderEvent::Resumed
        });
    }

    fn request_key_frame(&self) {
        for encoder in self.tracks.iter().filter_map(|t| t.video_encoder.as_ref()) {
            let event = gstreamer_video::UpstreamForceKeyUnitEvent::builder()
                .all_headers(false)
                .build();
            let _ = encoder.send_event(event);
        }
    }

    /// Tell the encoding branch of the given track (or of all of them) that no more
    /// data will come, so that its encoder drains and the muxer stops waiting for it.
    fn finish_tracks(&mut self, id: Option<MediaStreamId>) {
        for track in &mut self.tracks {
            if track.finished || id.is_some_and(|id| id != track.id) {
                continue;
            }
            track.finished = true;
            // From now on the probes of the branch only let the end-of-stream through.
            track.ended.store(true, Ordering::Release);
            let Some((ref element, ref pad)) = track.branch_sink else {
                continue;
            };
            // Sending a serialized event takes the stream lock of the pad, which the
            // streaming thread of the branch holds for as long as it is waiting in the
            // muxer for data of the *other* tracks. That must neither block this thread
            // (which is the one ending those other tracks) nor the order in which the
            // branches are finished, so each event is sent from a thread of its own.
            let pad = pad.clone();
            element.call_async(move |_| {
                let _ = pad.send_event(gstreamer::event::Eos::new());
            });
        }
    }

    /// Take the tracks which ended before they delivered anything out of the muxer.
    ///
    /// A muxer writes its headers once it knows the format of every track, so a track
    /// which ends without ever having had a format would keep the data of all the other
    /// tracks waiting forever (and with it their streaming threads, and the
    /// end-of-stream events which have to pass behind them).
    fn release_tracks_without_data(&mut self) {
        let mut linked = self
            .tracks
            .iter()
            .filter(|track| track.mux.is_some())
            .count();
        for track in &mut self.tracks {
            // The last track stays: a muxer whose only track ended can finish.
            if !track.finished || linked < 2 {
                continue;
            }
            let Some((ref muxer, ref pad)) = track.mux else {
                continue;
            };
            // The end-of-stream event is serialized with the data of the branch: when
            // it has reached the muxer without a format before it, none will follow.
            let ended_without_data = pad.current_caps().is_none() &&
                pad.sticky_event::<gstreamer::event::Eos>(0).is_some();
            if !ended_without_data {
                continue;
            }
            if let Some(peer) = pad.peer() {
                let _ = peer.unlink(pad);
            }
            muxer.release_request_pad(pad);
            track.mux = None;
            linked -= 1;
        }
    }

    /// Stop feeding the encoders and ask them, and the muxer, to finish.
    fn begin_drain(&mut self) {
        self.shared.gate_open.store(false, Ordering::Release);
        self.shared.draining.store(true, Ordering::Release);
        self.finish_tracks(None);
    }

    fn teardown(&mut self) {
        self.shared.gate_open.store(false, Ordering::Release);
        let _ = self.pipeline.set_state(gstreamer::State::Null);
        for track in self.tracks.drain(..) {
            let mut stream = lock(&track.stream);
            if let Some(stream) = stream.as_mut_any().downcast_mut::<GStreamerMediaStream>() {
                remove_stream_branch(stream, &track.stream_pipeline, &track.stream_branch);
            }
        }
    }
}

/// Remove the branch a recording added to the pipeline of a stream, and shut the
/// stream down if nothing else consumes it.
fn remove_stream_branch(
    stream: &mut GStreamerMediaStream,
    stream_pipeline: &gstreamer::Pipeline,
    branch: &[gstreamer::Element; 2],
) {
    if let Some(sink) = branch[0].static_pad("sink") {
        if let Some(peer) = sink.peer() {
            let _ = peer.unlink(&sink);
            let is_request_pad = peer
                .pad_template()
                .is_some_and(|template| template.presence() == gstreamer::PadPresence::Request);
            if is_request_pad {
                stream.src_element().release_request_pad(&peer);
            }
        }
    }
    for element in branch.iter().rev() {
        let _ = element.set_state(gstreamer::State::Null);
        let _ = stream_pipeline.remove(element);
    }
    stream.release_pipeline_if_unused();
}

/// The size of the frames of a recording whose first frame has the given size.
fn recorded_frame_size(width: i32, height: i32) -> (i32, i32) {
    let largest = width.max(height);
    if largest <= MAX_FRAME_DIMENSION {
        return (width, height);
    }
    // Scale down keeping the aspect ratio; encoders want even dimensions.
    let scale = |value: i32| {
        let scaled = i64::from(value) * i64::from(MAX_FRAME_DIMENSION) / i64::from(largest);
        ((scaled as i32) & !1).max(2)
    };
    (scale(width), scale(height))
}

fn make(name: &str) -> Result<gstreamer::Element, String> {
    gstreamer::ElementFactory::make(name)
        .build()
        .map_err(|error| format!("Could not create the '{name}' element: {error}"))
}

fn configure_video_encoder(encoder: &gstreamer::Element, options: &MediaRecorderOptions) {
    // Both vp8enc and vp9enc share the libvpx encoder properties.
    let bitrate = options.video_bits_per_second.clamp(10_000, i32::MAX as u32) as i32;
    let key_frame_distance = match (
        options.video_key_frame_interval_count,
        options.video_key_frame_interval_duration,
    ) {
        (Some(count), _) => count.clamp(1, i32::MAX as u32) as i32,
        // Key frames are requested explicitly, see `Recording::request_key_frame`.
        (None, Some(_)) => i32::MAX,
        // Regular key frames keep the chunks of a sliced recording seekable.
        (None, None) => 60,
    };
    let settings: [(&str, glib::Value); 5] = [
        // Real-time encoding: do not buffer frames and favour speed.
        ("deadline", 1i64.to_value()),
        ("lag-in-frames", 0i32.to_value()),
        ("cpu-used", 6i32.to_value()),
        ("target-bitrate", bitrate.to_value()),
        ("keyframe-max-dist", key_frame_distance.to_value()),
    ];
    for (name, value) in settings {
        if encoder
            .find_property(name)
            .is_some_and(|property| property.value_type() == value.type_())
        {
            encoder.set_property_from_value(name, &value);
        }
    }
}

fn configure_audio_encoder(
    encoder: &gstreamer::Element,
    codec: AudioCodec,
    options: &MediaRecorderOptions,
) {
    match codec {
        AudioCodec::Opus => {
            let bitrate = options.audio_bits_per_second.clamp(6_000, 510_000) as i32;
            encoder.set_property("bitrate", bitrate);
            let bitrate_type = match options.audio_bitrate_mode {
                MediaRecorderBitrateMode::Constant => "cbr",
                MediaRecorderBitrateMode::Variable => "vbr",
            };
            encoder.set_property_from_str("bitrate-type", bitrate_type);
        },
        AudioCodec::Vorbis => {
            let bitrate = options.audio_bits_per_second.clamp(16_000, 250_000) as i32;
            encoder.set_property("bitrate", bitrate);
        },
    }
}
