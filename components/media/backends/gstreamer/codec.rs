/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Audio and video encoders and decoders for the WebCodecs API, as GStreamer pipelines of the
//! shape `appsrc ! (conversion) ! codec ! (conversion) ! appsink`.
//!
//! Every [`GStreamerCodec`] owns a thread that handles its messages in order. The pipeline
//! for a configuration is built when its first input arrives, and is drained (by sending
//! end-of-stream and waiting for it to reach the sink) when the codec is flushed or
//! reconfigured.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use byte_slice_cast::*;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc};
use gstreamer_video::VideoFrameExt;
use servo_media_traits::codec::{
    AudioCodec, AudioDecoderConfig, AudioEncoderConfig, CodecConfig, CodecError, CodecEvent,
    CodecEventSink, CodecInput, CodecOutput, EncodedChunk, H264Format, MAX_VIDEO_DIMENSION,
    MediaCodec, RawAudioData, RawColorInfo, RawColorMatrix, RawVideoFormat, RawVideoFrame,
    VideoCodec, VideoDecoderConfig, VideoEncoderConfig,
};

/// Added to the timestamps of the media before they are used as buffer timestamps, which can
/// not be negative: one hundred years, in microseconds. Timestamps that are further than
/// this before the first timestamp of a stream are clamped. (Buffer timestamps count
/// nanoseconds in 64 bits, which is 584 years.)
const TIMESTAMP_OFFSET: i64 = 100 * 365 * 24 * 3_600 * 1_000_000;

/// How long a pipeline may go without any sign of progress, while it is waited for, before
/// it is considered to be stuck.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the chunks of an encoder that are still missing are waited for, without any
/// arriving, before its stream is ended.
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the progress of a pipeline is looked at while it is waited for.
const POLL_INTERVAL: Duration = Duration::from_millis(2);

/// The number of bytes of input that may wait in front of a codec. While more is waiting,
/// no further input is accepted, which is what makes the users of a codec see that it is
/// saturated.
const MAX_QUEUED_BYTES: u64 = 4 * 1024 * 1024;

/// The name of an environment variable with a comma separated list of element names. A
/// listed element is used in place of the elements that would otherwise be preferred to it
/// for the same purpose. This is a testing and debugging aid, to exercise the codecs of
/// installations that lack the preferred elements: it is read once, from the environment of
/// the process, and nothing that web content does has an influence on it.
const PREFERRED_ELEMENTS_VARIABLE: &str = "SERVO_WEBCODECS_ELEMENTS";

/// The largest number of frames between two key frames that the encoders insert by themselves.
const KEY_FRAME_INTERVAL: &str = "3000";

const VP8_ENCODERS: &[&str] = &["vp8enc"];
const VP8_DECODERS: &[&str] = &["vp8dec", "avdec_vp8"];
const VP9_ENCODERS: &[&str] = &["vp9enc"];
const VP9_DECODERS: &[&str] = &["vp9dec", "avdec_vp9"];
const H264_ENCODERS: &[&str] = &["x264enc", "openh264enc", "vtenc_h264"];
const H264_DECODERS: &[&str] = &["avdec_h264", "openh264dec", "vtdec"];
const OPUS_ENCODERS: &[&str] = &["opusenc"];
const OPUS_DECODERS: &[&str] = &["opusdec", "avdec_opus"];

/// Whether an element with the given factory name can be created. This loads the plugin of
/// the element, so that elements whose libraries are missing are reported as unavailable.
fn element_is_available(name: &'static str) -> bool {
    static AVAILABILITY: LazyLock<Mutex<HashMap<&'static str, bool>>> =
        LazyLock::new(Default::default);
    *AVAILABILITY.lock().unwrap().entry(name).or_insert_with(|| {
        gstreamer::ElementFactory::find(name).is_some() &&
            gstreamer::ElementFactory::make(name).build().is_ok()
    })
}

fn first_available(names: &[&'static str]) -> Option<&'static str> {
    static PREFERRED: LazyLock<Vec<String>> = LazyLock::new(|| {
        std::env::var(PREFERRED_ELEMENTS_VARIABLE)
            .map(|names| {
                names
                    .split(',')
                    .map(|name| name.trim().to_owned())
                    .collect()
            })
            .unwrap_or_default()
    });
    let is_preferred = |name: &&'static str| PREFERRED.iter().any(|preferred| preferred == name);
    if names.iter().any(|name| is_preferred(name)) {
        return names
            .iter()
            .copied()
            .filter(is_preferred)
            .find(|name| element_is_available(name));
    }
    names
        .iter()
        .copied()
        .find(|name| element_is_available(name))
}

fn video_encoder_element(codec: VideoCodec) -> Option<&'static str> {
    first_available(match codec {
        VideoCodec::Vp8 => VP8_ENCODERS,
        VideoCodec::Vp9 => VP9_ENCODERS,
        VideoCodec::H264 => H264_ENCODERS,
    })
}

fn video_decoder_element(codec: VideoCodec) -> Option<&'static str> {
    first_available(match codec {
        VideoCodec::Vp8 => VP8_DECODERS,
        VideoCodec::Vp9 => VP9_DECODERS,
        VideoCodec::H264 => H264_DECODERS,
    })
}

fn audio_encoder_element(codec: AudioCodec) -> Option<&'static str> {
    first_available(match codec {
        AudioCodec::Opus => OPUS_ENCODERS,
    })
}

fn audio_decoder_element(codec: AudioCodec) -> Option<&'static str> {
    first_available(match codec {
        AudioCodec::Opus => OPUS_DECODERS,
    })
}

/// Whether the elements that the pipeline for `config` consists of are available.
pub fn is_config_supported(config: &CodecConfig) -> bool {
    if !element_is_available("appsrc") || !element_is_available("appsink") {
        return false;
    }
    match config {
        CodecConfig::VideoEncoder(config) => {
            element_is_available("videoconvert") &&
                video_encoder_element(config.codec).is_some() &&
                (config.codec != VideoCodec::H264 || element_is_available("h264parse"))
        },
        CodecConfig::VideoDecoder(config) => {
            element_is_available("videoconvert") &&
                video_decoder_element(config.codec).is_some() &&
                (config.codec != VideoCodec::H264 || element_is_available("h264parse"))
        },
        CodecConfig::AudioEncoder(config) => {
            element_is_available("audioconvert") &&
                element_is_available("audioresample") &&
                audio_encoder_element(config.codec).is_some()
        },
        CodecConfig::AudioDecoder(config) => {
            element_is_available("audioconvert") &&
                element_is_available("audioresample") &&
                audio_decoder_element(config.codec).is_some()
        },
    }
}

enum Command {
    Configure(u64, CodecConfig),
    Input(CodecInput),
    Flush(u64),
}

/// The number of codecs of this process whose threads have not ended yet.
static LIVE_CODECS: AtomicUsize = AtomicUsize::new(0);

/// The number of codecs that a process can have, including the ones that were dropped and
/// are still releasing their pipelines.
const MAX_LIVE_CODECS: usize = 256;

/// Owned by the thread of a codec, and dropped when the thread ends.
struct LiveCodec {
    /// What [`MediaCodec::resources`] refers to.
    _resources: Arc<()>,
}

impl Drop for LiveCodec {
    fn drop(&mut self) {
        LIVE_CODECS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A [`MediaCodec`] backed by GStreamer elements.
pub struct GStreamerCodec {
    /// `None` once the codec is being dropped.
    sender: Option<Sender<Command>>,
    shared: Arc<Shared>,
    resources: Weak<()>,
}

impl Drop for GStreamerCodec {
    fn drop(&mut self) {
        // Nothing is reported any more, which also makes the thread of the codec skip the
        // work that is still queued, and stop waiting for its pipeline.
        self.shared.failed.store(true, Ordering::Release);
        // Without a sender, the thread ends as soon as it is done with its current command
        // and has stopped its pipeline. That can take as long as the element that is
        // working needs for its current buffer, so the thread is not waited for: it is
        // left to end on its own.
        self.sender.take();
    }
}

impl GStreamerCodec {
    pub fn new(sink: CodecEventSink) -> Result<Self, CodecError> {
        if LIVE_CODECS.fetch_add(1, Ordering::AcqRel) >= MAX_LIVE_CODECS {
            LIVE_CODECS.fetch_sub(1, Ordering::AcqRel);
            return Err(CodecError::TooManyCodecs);
        }
        let resources = Arc::new(());
        let live_codec = LiveCodec {
            _resources: resources.clone(),
        };
        let (sender, receiver) = mpsc::channel();
        let shared = Arc::new(Shared {
            sink,
            failed: AtomicBool::new(false),
        });
        let worker_shared = shared.clone();
        thread::Builder::new()
            .name("WebCodecs".to_owned())
            .spawn(move || {
                // Dropped last, when the pipeline of the worker is gone as well.
                let _live_codec = live_codec;
                let shared = worker_shared.clone();
                let worker = Worker {
                    shared: worker_shared,
                    config: None,
                    active: None,
                };
                // Whatever goes wrong, the users of the codec have to hear about it: they
                // are waiting for its events. (The pipeline of the worker is stopped when
                // it is dropped, also while unwinding.)
                if panic::catch_unwind(AssertUnwindSafe(move || worker.run(receiver))).is_err() {
                    shared.fail("The codec stopped unexpectedly".to_owned());
                }
            })
            .map_err(|error| CodecError::Backend(error.to_string()))?;
        Ok(Self {
            sender: Some(sender),
            shared,
            resources: Arc::downgrade(&resources),
        })
    }

    fn send(&self, command: Command) {
        let sent = self
            .sender
            .as_ref()
            .is_some_and(|sender| sender.send(command).is_ok());
        if !sent {
            // The thread of the codec is gone.
            self.shared
                .fail("The codec stopped unexpectedly".to_owned());
        }
    }
}

impl MediaCodec for GStreamerCodec {
    fn configure(&self, config_id: u64, config: CodecConfig) {
        self.send(Command::Configure(config_id, config));
    }

    fn process(&self, input: CodecInput) {
        self.send(Command::Input(input));
    }

    fn flush(&self, flush_id: u64) {
        self.send(Command::Flush(flush_id));
    }

    fn resources(&self) -> Weak<()> {
        self.resources.clone()
    }
}

/// The state shared between the worker thread and the streaming threads of the pipeline.
struct Shared {
    sink: CodecEventSink,
    /// Whether an error was reported, or the codec was dropped. No event is reported, and no
    /// work is done, after that.
    failed: AtomicBool,
}

impl Shared {
    fn emit(&self, event: CodecEvent) {
        if !self.failed.load(Ordering::Acquire) {
            (self.sink)(event);
        }
    }

    fn fail(&self, message: String) {
        if !self.failed.swap(true, Ordering::AcqRel) {
            (self.sink)(CodecEvent::Error(message));
        }
    }
}

/// A duration in microseconds as the duration of a buffer, if it can be represented.
fn clock_time_from_useconds(useconds: u64) -> Option<gstreamer::ClockTime> {
    useconds
        .checked_mul(1_000)
        .filter(|nseconds| *nseconds < u64::MAX)
        .map(gstreamer::ClockTime::from_nseconds)
}

/// Converts between the timestamps of the media, which are in microseconds and can be
/// negative, and the timestamps of buffers.
#[derive(Default)]
struct Timeline {
    /// The timestamp of the first input.
    base: Mutex<Option<i64>>,
    /// The timestamps and durations of the frames that were given to a video encoder and
    /// for which no output was produced yet, with the timestamp of their buffer. The
    /// encoder produces one chunk for every frame, in the order of the frames, unless it
    /// drops a frame.
    pending: Mutex<VecDeque<(gstreamer::ClockTime, i64, Option<u64>)>>,
    /// The timestamps and durations of the chunks that were given to a video decoder, by
    /// the timestamp of their buffer: the frame that is decoded from a chunk has exactly
    /// the timestamp and duration of the chunk.
    chunks: Mutex<BTreeMap<gstreamer::ClockTime, (i64, Option<u64>)>>,
    /// The number of chunks that were given to a video decoder which outputs its frames in
    /// the order of its chunks. The buffers of such a decoder are numbered instead of
    /// timed, because decoders adjust timestamps that are not increasing, and because
    /// nothing depends on the timestamps of the media then.
    sequence: AtomicU64,
    /// The number of outputs that were reported.
    outputs: AtomicU64,
    /// Incremented whenever something arrives at the end of the pipeline.
    activity: AtomicU64,
    /// Set when a decoder is drained that was given nothing to produce output for.
    /// Decoders report it as an error when a stream ends before its first frame, which it
    /// is not in that case: the stream only had frames that are not shown.
    ends_without_output: AtomicBool,
}

impl Timeline {
    fn base(&self, timestamp: i64) -> i64 {
        *self.base.lock().unwrap().get_or_insert(timestamp)
    }

    fn to_buffer_time(&self, timestamp: i64) -> gstreamer::ClockTime {
        let relative = timestamp
            .saturating_sub(self.base(timestamp))
            .saturating_add(TIMESTAMP_OFFSET)
            .clamp(0, 5 * TIMESTAMP_OFFSET);
        gstreamer::ClockTime::from_useconds(relative as u64)
    }

    fn from_buffer_time(&self, time: gstreamer::ClockTime) -> i64 {
        let base = self.base.lock().unwrap().unwrap_or(0);
        (time.useconds() as i64)
            .saturating_sub(TIMESTAMP_OFFSET)
            .saturating_add(base)
    }
}

/// A pipeline that is processing inputs.
struct ActivePipeline {
    pipeline: gstreamer::Pipeline,
    appsrc: AppSrc,
    /// Receives a message when the pipeline reached end-of-stream or failed.
    done: Receiver<()>,
    timeline: Arc<Timeline>,
    /// The caps of the input that was pushed last, for encoders.
    input_caps: Option<gstreamer::Caps>,
    /// The duration of all the audio that was pushed, in nanoseconds, for audio encoders.
    audio_time: u64,
    /// The number of chunks that were pushed and that a decoder has to produce output for.
    chunks: u64,
    /// Whether this is the pipeline of a decoder.
    is_decoder: bool,
    /// The number of frames that were pushed, for video encoders.
    frames: u64,
    /// Whether the pipeline has to be replaced by a new one for a key frame to be encoded
    /// when it is asked for.
    restarts_for_key_frames: bool,
    /// Whether the chunks of all frames have to arrive before the stream is ended.
    awaits_outputs: bool,
}

impl Drop for ActivePipeline {
    fn drop(&mut self) {
        // Without this the elements of the pipeline, and their threads, are never freed.
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

impl ActivePipeline {
    /// A value that changes whenever the pipeline makes progress.
    fn progress(&self) -> (u64, u64) {
        (
            self.timeline.activity.load(Ordering::Acquire),
            self.appsrc.current_level_bytes(),
        )
    }
}

/// Notices when a pipeline that is waited for stopped making progress.
struct StallDetector {
    progress: (u64, u64),
    since: Instant,
}

impl StallDetector {
    fn new(active: &ActivePipeline) -> Self {
        Self {
            progress: active.progress(),
            since: Instant::now(),
        }
    }

    fn is_stalled(&mut self, active: &ActivePipeline) -> bool {
        let progress = active.progress();
        if progress != self.progress {
            self.progress = progress;
            self.since = Instant::now();
        }
        self.since.elapsed() > STALL_TIMEOUT
    }
}

struct Worker {
    shared: Arc<Shared>,
    config: Option<(u64, CodecConfig)>,
    active: Option<ActivePipeline>,
}

impl Worker {
    fn run(mut self, receiver: Receiver<Command>) {
        for command in receiver {
            match command {
                Command::Configure(config_id, config) => {
                    self.drain();
                    self.config = Some((config_id, config));
                },
                Command::Input(input) => {
                    if !self.shared.failed.load(Ordering::Acquire) {
                        if let Err(message) = self.process(input) {
                            self.shared.fail(message);
                        }
                    }
                    self.shared.emit(CodecEvent::InputProcessed);
                },
                Command::Flush(flush_id) => {
                    self.drain();
                    self.shared.emit(CodecEvent::FlushDone(flush_id));
                },
            }
        }
        // The codec was dropped: stop without waiting for pending work, and without
        // reporting anything further. Dropping the pipeline stops it.
        self.shared.failed.store(true, Ordering::Release);
        self.active.take();
    }

    /// Completes the work of the active pipeline, if any, and disposes of it.
    fn drain(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        if active.is_decoder && active.chunks == 0 {
            active
                .timeline
                .ends_without_output
                .store(true, Ordering::Release);
        }
        if active.awaits_outputs {
            // The encoder of VideoToolbox can lose the frames that it is still working on
            // when its stream ends. It encodes every frame without waiting for a later one,
            // so the stream is only ended once the chunks of all frames have arrived.
            let mut last_progress = (active.progress(), Instant::now());
            while active.timeline.outputs.load(Ordering::Acquire) < active.frames &&
                !self.shared.failed.load(Ordering::Acquire)
            {
                thread::sleep(POLL_INTERVAL);
                let progress = active.progress();
                if progress != last_progress.0 {
                    last_progress = (progress, Instant::now());
                } else if last_progress.1.elapsed() > OUTPUT_TIMEOUT {
                    // The end of the stream is the last chance for the missing chunks.
                    break;
                }
            }
        }
        if !self.shared.failed.load(Ordering::Acquire) && active.appsrc.end_of_stream().is_ok() {
            // Wait for the end of the stream to arrive at the end of the pipeline, for as
            // long as the pipeline is making progress and the codec is wanted.
            let mut stall_detector = StallDetector::new(&active);
            loop {
                match active.done.recv_timeout(POLL_INTERVAL * 10) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        if self.shared.failed.load(Ordering::Acquire) {
                            break;
                        }
                        if stall_detector.is_stalled(&active) {
                            self.shared
                                .fail("Timed out waiting for the codec to finish".to_owned());
                            break;
                        }
                    },
                }
            }
            if active.chunks > 0 && active.timeline.outputs.load(Ordering::Acquire) == 0 {
                // Decoders skip data that they can not make sense of while they wait for
                // the start of a stream, without reporting an error. (Chunks that are not
                // expected to produce output, such as frames that are not shown, are not
                // counted.)
                self.shared
                    .fail("None of the chunks could be decoded".to_owned());
            }
            if active.awaits_outputs &&
                active.timeline.outputs.load(Ordering::Acquire) < active.frames
            {
                // Never lose frames silently.
                self.shared
                    .fail("The encoder did not encode all of the frames".to_owned());
            }
        }
    }

    fn process(&mut self, input: CodecInput) -> Result<(), String> {
        let wants_key_frame = matches!(
            input,
            CodecInput::VideoFrame {
                key_frame: true,
                ..
            }
        );
        if wants_key_frame &&
            self.active
                .as_ref()
                .is_some_and(|active| active.restarts_for_key_frames && active.frames > 0)
        {
            // Complete the stream, and start a new one with this frame.
            self.drain();
            if self.shared.failed.load(Ordering::Acquire) {
                return Ok(());
            }
        }
        let Some((config_id, config)) = self.config.as_ref() else {
            return Err("The codec is not configured".to_owned());
        };
        if self.active.is_none() {
            self.active = Some(build_pipeline(*config_id, config, &self.shared)?);
        }
        let active = self.active.as_mut().unwrap();

        let buffer = match (config, input) {
            (CodecConfig::VideoEncoder(config), CodecInput::VideoFrame { frame, key_frame }) => {
                let (caps, buffer) = raw_video_buffer(&frame, config, &active.timeline)?;
                if active.input_caps.as_ref() != Some(&caps) {
                    active.appsrc.set_caps(Some(&caps));
                    active.input_caps = Some(caps);
                }
                if key_frame {
                    // The event is serialized with the buffers, so that it applies to
                    // exactly the frame that is pushed after it.
                    let event = gstreamer_video::DownstreamForceKeyUnitEvent::builder()
                        .all_headers(true)
                        .build();
                    active.appsrc.send_event(event);
                }
                active.frames += 1;
                if let Some(time) = buffer.pts() {
                    active.timeline.pending.lock().unwrap().push_back((
                        time,
                        frame.timestamp,
                        frame.duration,
                    ));
                }
                buffer
            },
            (CodecConfig::AudioEncoder(_), CodecInput::AudioData(data)) => {
                if data.channels == 0 || data.sample_rate == 0 {
                    return Err("Invalid audio data".to_owned());
                }
                let caps = raw_audio_caps(data.sample_rate, data.channels);
                if active.input_caps.as_ref() != Some(&caps) {
                    active.appsrc.set_caps(Some(&caps));
                    active.input_caps = Some(caps);
                }
                active.timeline.base(data.timestamp);
                let frames = (data.samples.len() / data.channels as usize) as u64;
                let duration = frames * 1_000_000_000 / u64::from(data.sample_rate);
                let mut buffer =
                    gstreamer::Buffer::from_mut_slice(data.samples.as_byte_slice().to_vec());
                {
                    let buffer = buffer.get_mut().unwrap();
                    buffer.set_pts(gstreamer::ClockTime::from_nseconds(active.audio_time));
                    buffer.set_duration(gstreamer::ClockTime::from_nseconds(duration));
                }
                active.audio_time += duration;
                buffer
            },
            (
                CodecConfig::VideoDecoder(_) | CodecConfig::AudioDecoder(_),
                CodecInput::Chunk(chunk),
            ) => {
                let is_video = match config {
                    CodecConfig::VideoDecoder(config) => {
                        match inspect_video_chunk(config, &chunk.data, chunk.key) {
                            ChunkKind::Invalid(reason) => return Err(reason.to_owned()),
                            ChunkKind::WithOutput => active.chunks += 1,
                            ChunkKind::WithoutOutput => {},
                        }
                        true
                    },
                    _ => {
                        if chunk.data.is_empty() {
                            return Err("An audio chunk is empty".to_owned());
                        }
                        active.chunks += 1;
                        false
                    },
                };
                // The frames of VP8 and VP9 are output in the order of their chunks. Those of
                // H.264 can be reordered, by their timestamps.
                let is_sequential = matches!(
                    config,
                    CodecConfig::VideoDecoder(VideoDecoderConfig {
                        codec: VideoCodec::Vp8 | VideoCodec::Vp9,
                        ..
                    })
                );
                let time = if is_sequential {
                    let sequence = active.timeline.sequence.fetch_add(1, Ordering::AcqRel);
                    gstreamer::ClockTime::from_mseconds(sequence.saturating_add(1))
                } else {
                    active.timeline.to_buffer_time(chunk.timestamp)
                };
                if is_video {
                    active
                        .timeline
                        .chunks
                        .lock()
                        .unwrap()
                        .insert(time, (chunk.timestamp, chunk.duration));
                }
                let mut buffer = gstreamer::Buffer::from_mut_slice(chunk.data);
                {
                    let buffer = buffer.get_mut().unwrap();
                    buffer.set_pts(time);
                    if let Some(duration) = chunk.duration.and_then(clock_time_from_useconds) {
                        buffer.set_duration(duration);
                    }
                    if !chunk.key {
                        buffer.set_flags(gstreamer::BufferFlags::DELTA_UNIT);
                    }
                }
                buffer
            },
            _ => return Err("The input does not match the kind of codec".to_owned()),
        };

        // After a failure, the pipeline does not accept buffers. The failure itself is
        // reported from the bus of the pipeline.
        let _ = active.appsrc.push_buffer(buffer);

        // Do not accept more input than the codec keeps up with: the input is only reported
        // as processed once there is room for more.
        let mut stall_detector = StallDetector::new(active);
        while active.appsrc.current_level_bytes() > MAX_QUEUED_BYTES &&
            !self.shared.failed.load(Ordering::Acquire)
        {
            thread::sleep(POLL_INTERVAL);
            if stall_detector.is_stalled(active) {
                return Err("Timed out waiting for the codec".to_owned());
            }
        }
        Ok(())
    }
}

/// What a decoder is expected to do with a chunk.
enum ChunkKind {
    /// The chunk is not data of the codec at all, or asks for more than is supported.
    Invalid(&'static str),
    /// The decoder produces a frame for the chunk.
    WithOutput,
    /// The chunk is valid, but there is nothing to output for it: a frame that is not
    /// shown, or parameters only.
    WithoutOutput,
}

/// Looks at the headers of a chunk for a video decoder. Decoders silently skip much of
/// what they can not decode, and some allocate whatever the size in a header asks for.
fn inspect_video_chunk(config: &VideoDecoderConfig, data: &[u8], key: bool) -> ChunkKind {
    match config.codec {
        VideoCodec::Vp8 => inspect_vp8_chunk(data, key),
        VideoCodec::Vp9 => {
            inspect_vp9_chunk(data, key).unwrap_or(ChunkKind::Invalid("A VP9 chunk is truncated"))
        },
        VideoCodec::H264 => inspect_h264_chunk(config.description.as_deref(), data),
    }
}

fn is_supported_frame_size(width: u32, height: u32) -> bool {
    (1..=MAX_VIDEO_DIMENSION).contains(&width) && (1..=MAX_VIDEO_DIMENSION).contains(&height)
}

/// <https://www.rfc-editor.org/rfc/rfc6386#section-9.1>
fn inspect_vp8_chunk(data: &[u8], key: bool) -> ChunkKind {
    if data.len() < 3 {
        return ChunkKind::Invalid("A VP8 chunk is truncated");
    }
    let tag = u32::from(data[0]) | u32::from(data[1]) << 8 | u32::from(data[2]) << 16;
    let is_key_frame = tag & 1 == 0;
    let version = (tag >> 1) & 7;
    let is_shown = (tag >> 4) & 1 == 1;
    let first_partition_size = (tag >> 5) as usize;
    let header_size = if is_key_frame { 10 } else { 3 };
    if version > 3 || data.len() < header_size || first_partition_size > data.len() - header_size {
        return ChunkKind::Invalid("A chunk is not a VP8 frame");
    }
    if is_key_frame {
        if data[3..6] != [0x9d, 0x01, 0x2a] {
            return ChunkKind::Invalid("A chunk is not a VP8 frame");
        }
        let width = u32::from(u16::from_le_bytes([data[6], data[7]]) & 0x3fff);
        let height = u32::from(u16::from_le_bytes([data[8], data[9]]) & 0x3fff);
        if !is_supported_frame_size(width, height) {
            return ChunkKind::Invalid("The size of a VP8 frame is not supported");
        }
    } else if key {
        return ChunkKind::Invalid("A key chunk is not a VP8 key frame");
    }
    if is_shown {
        ChunkKind::WithOutput
    } else {
        ChunkKind::WithoutOutput
    }
}

/// Reads the bits of a byte sequence, the most significant bit of every byte first.
struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl BitReader<'_> {
    fn read(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = *self.data.get(self.position / 8)?;
            value = value << 1 | u32::from(byte >> (7 - self.position % 8) & 1);
            self.position += 1;
        }
        Some(value)
    }
}

/// The frames of a VP9 chunk: more than one if the chunk is a superframe, which ends with
/// an index of the sizes of its frames. Returns `None` if the index is not valid.
/// (Annex B of the specification of the bitstream.)
fn vp9_frames(data: &[u8]) -> Option<Vec<&[u8]>> {
    let Some(marker) = data.last().copied().filter(|marker| marker & 0xe0 == 0xc0) else {
        return Some(vec![data]);
    };
    let frame_count = usize::from(marker & 7) + 1;
    let bytes_per_size = usize::from((marker >> 3) & 3) + 1;
    let index_size = 2 + frame_count * bytes_per_size;
    let index_start = data.len().checked_sub(index_size)?;
    if data[index_start] != marker {
        // Not an index: the last byte only looks like the marker of one.
        return Some(vec![data]);
    }
    let mut frames = Vec::with_capacity(frame_count);
    let mut rest = &data[..index_start];
    for size in data[index_start + 1..data.len() - 1].chunks_exact(bytes_per_size) {
        let size = size
            .iter()
            .rev()
            .fold(0usize, |size, byte| size << 8 | usize::from(*byte));
        let (frame, remainder) = rest.split_at_checked(size)?;
        frames.push(frame);
        rest = remainder;
    }
    Some(frames)
}

/// Looks at every frame of a VP9 chunk. Returns `None` if a header is truncated.
fn inspect_vp9_chunk(data: &[u8], key: bool) -> Option<ChunkKind> {
    let Some(frames) = vp9_frames(data) else {
        return Some(ChunkKind::Invalid(
            "The index of a VP9 superframe is not valid",
        ));
    };
    let mut has_output = false;
    for (index, frame) in frames.iter().enumerate() {
        // A frame of one byte, or none, stands for a frame that is skipped.
        if frame.len() <= 1 && frames.len() > 1 {
            continue;
        }
        match inspect_vp9_frame(frame, key && index == 0)? {
            ChunkKind::Invalid(reason) => return Some(ChunkKind::Invalid(reason)),
            ChunkKind::WithOutput => has_output = true,
            ChunkKind::WithoutOutput => {},
        }
    }
    Some(if has_output {
        ChunkKind::WithOutput
    } else {
        ChunkKind::WithoutOutput
    })
}

/// The uncompressed header of a VP9 frame, as far as it says what the size of the frame
/// is. Returns `None` if the header is truncated.
/// <https://storage.googleapis.com/downloads.webmproject.org/docs/vp9/vp9-bitstream-specification-v0.6-20160331-draft.pdf>
fn inspect_vp9_frame(data: &[u8], key: bool) -> Option<ChunkKind> {
    const INVALID: ChunkKind = ChunkKind::Invalid("A chunk is not a VP9 frame");
    const UNSUPPORTED_SIZE: ChunkKind =
        ChunkKind::Invalid("The size of a VP9 frame is not supported");
    const SYNC_CODE: u32 = 0x498342;
    let mut bits = BitReader { data, position: 0 };
    if bits.read(2)? != 2 {
        return Some(INVALID);
    }
    let profile = bits.read(1)? | bits.read(1)? << 1;
    if profile == 3 && bits.read(1)? != 0 {
        return Some(INVALID);
    }
    // show_existing_frame: the chunk shows a frame that was decoded earlier.
    if bits.read(1)? == 1 {
        return Some(if key {
            ChunkKind::Invalid("A key chunk is not a VP9 key frame")
        } else {
            ChunkKind::WithOutput
        });
    }
    let is_key_frame = bits.read(1)? == 0;
    let is_shown = bits.read(1)? == 1;
    let error_resilient_mode = bits.read(1)? == 1;
    // frame_size()
    let has_supported_size = |bits: &mut BitReader| {
        let width = bits.read(16)? + 1;
        let height = bits.read(16)? + 1;
        Some(is_supported_frame_size(width, height))
    };
    if is_key_frame {
        if bits.read(24)? != SYNC_CODE {
            return Some(INVALID);
        }
        // color_config()
        if profile >= 2 {
            let _ten_or_twelve_bit = bits.read(1)?;
        }
        let color_space = bits.read(3)?;
        let has_subsampling_bits = profile == 1 || profile == 3;
        if color_space != 7 {
            let _color_range = bits.read(1)?;
            if has_subsampling_bits {
                let _subsampling_and_reserved = bits.read(3)?;
            }
        } else if has_subsampling_bits {
            let _reserved = bits.read(1)?;
        }
        if !has_supported_size(&mut bits)? {
            return Some(UNSUPPORTED_SIZE);
        }
    } else {
        if key {
            return Some(ChunkKind::Invalid("A key chunk is not a VP9 key frame"));
        }
        let intra_only = !is_shown && bits.read(1)? == 1;
        if !error_resilient_mode {
            let _reset_frame_context = bits.read(2)?;
        }
        if intra_only {
            if bits.read(24)? != SYNC_CODE {
                return Some(INVALID);
            }
            if profile > 0 {
                // color_config(), as for key frames.
                if profile >= 2 {
                    let _ten_or_twelve_bit = bits.read(1)?;
                }
                let color_space = bits.read(3)?;
                if color_space != 7 {
                    let _color_range = bits.read(1)?;
                    if profile == 1 || profile == 3 {
                        let _subsampling_and_reserved = bits.read(3)?;
                    }
                } else if profile == 1 || profile == 3 {
                    let _reserved = bits.read(1)?;
                }
            }
            let _refresh_frame_flags = bits.read(8)?;
            if !has_supported_size(&mut bits)? {
                return Some(UNSUPPORTED_SIZE);
            }
        } else {
            let _refresh_frame_flags = bits.read(8)?;
            for _ in 0..3 {
                let _ref_frame_idx = bits.read(3)?;
                let _ref_frame_sign_bias = bits.read(1)?;
            }
            // frame_size_with_refs(): the frame either has the size of one of its
            // reference frames, which was looked at when that frame was decoded, or a
            // size of its own.
            let mut found_ref = false;
            for _ in 0..3 {
                if bits.read(1)? == 1 {
                    found_ref = true;
                    break;
                }
            }
            if !found_ref && !has_supported_size(&mut bits)? {
                return Some(UNSUPPORTED_SIZE);
            }
        }
    }
    Some(if is_shown {
        ChunkKind::WithOutput
    } else {
        ChunkKind::WithoutOutput
    })
}

/// The first byte of every NAL unit of an access unit, which is in the AVC format
/// (length prefixed NAL units) if there is an `AVCDecoderConfigurationRecord`, and in the
/// Annex B format (NAL units after start codes) otherwise. Returns `None` if `data` is not
/// in that format.
fn h264_nal_unit_headers(description: Option<&[u8]>, data: &[u8]) -> Option<Vec<u8>> {
    let mut headers = Vec::new();
    match description {
        Some(description) => {
            let length_size = usize::from(description.get(4)? & 3) + 1;
            let mut rest = data;
            while !rest.is_empty() {
                let (length, payload) = rest.split_at_checked(length_size)?;
                let length = length
                    .iter()
                    .fold(0usize, |length, byte| length << 8 | usize::from(*byte));
                let (nal_unit, remainder) = payload.split_at_checked(length)?;
                headers.push(*nal_unit.first()?);
                rest = remainder;
            }
        },
        None => {
            if !data.starts_with(&[0, 0, 1]) && !data.starts_with(&[0, 0, 0, 1]) {
                return None;
            }
            let mut position = 0;
            while position + 3 <= data.len() {
                if data[position..position + 3] == [0, 0, 1] {
                    headers.push(*data.get(position + 3)?);
                    position += 3;
                } else {
                    position += 1;
                }
            }
        },
    }
    Some(headers)
}

/// <https://www.itu.int/rec/T-REC-H.264> (7.3.1 NAL unit syntax, and table 7-1).
fn inspect_h264_chunk(description: Option<&[u8]>, data: &[u8]) -> ChunkKind {
    let Some(headers) = h264_nal_unit_headers(description, data).filter(|h| !h.is_empty()) else {
        return ChunkKind::Invalid("A chunk is not an H.264 access unit");
    };
    // forbidden_zero_bit
    if headers.iter().any(|header| header & 0x80 != 0) {
        return ChunkKind::Invalid("A chunk is not an H.264 access unit");
    }
    // Coded slices have the types 1 to 5.
    if headers
        .iter()
        .any(|header| (1..=5).contains(&(header & 0x1f)))
    {
        ChunkKind::WithOutput
    } else {
        ChunkKind::WithoutOutput
    }
}

fn make_element(name: &str) -> Result<gstreamer::Element, String> {
    gstreamer::ElementFactory::make(name)
        .build()
        .map_err(|_| format!("Could not create a {name} element"))
}

/// Sets a property from its string representation, if the element has such a property.
/// Fails if the string is not a value of the property: for example a number that is
/// outside of the range of the type of the property.
fn set_property(element: &gstreamer::Element, name: &str, value: &str) -> Result<(), String> {
    let Some(property) = element.find_property(name) else {
        return Ok(());
    };
    let value = glib::Value::deserialize(value, property.value_type())
        .map_err(|_| format!("The value {value} is not supported for {name}"))?;
    element.set_property_from_value(name, &value);
    Ok(())
}

fn caps_filter(caps: &gstreamer::Caps) -> Result<gstreamer::Element, String> {
    let filter = make_element("capsfilter")?;
    filter.set_property("caps", caps);
    Ok(filter)
}

fn gst_video_format(format: RawVideoFormat) -> gstreamer_video::VideoFormat {
    match format {
        RawVideoFormat::I420 => gstreamer_video::VideoFormat::I420,
        RawVideoFormat::I420A => gstreamer_video::VideoFormat::A420,
        RawVideoFormat::I422 => gstreamer_video::VideoFormat::Y42b,
        RawVideoFormat::I444 => gstreamer_video::VideoFormat::Y444,
        RawVideoFormat::Nv12 => gstreamer_video::VideoFormat::Nv12,
        RawVideoFormat::Rgba => gstreamer_video::VideoFormat::Rgba,
        RawVideoFormat::Rgbx => gstreamer_video::VideoFormat::Rgbx,
        RawVideoFormat::Bgra => gstreamer_video::VideoFormat::Bgra,
        RawVideoFormat::Bgrx => gstreamer_video::VideoFormat::Bgrx,
    }
}

/// The number of bytes in a row, and the number of rows, of every plane of a frame.
fn plane_sizes(format: RawVideoFormat, width: u32, height: u32) -> Vec<(usize, usize)> {
    let (width, height) = (width as usize, height as usize);
    let (half_width, half_height) = (width.div_ceil(2), height.div_ceil(2));
    match format {
        RawVideoFormat::I420 => vec![
            (width, height),
            (half_width, half_height),
            (half_width, half_height),
        ],
        RawVideoFormat::I420A => vec![
            (width, height),
            (half_width, half_height),
            (half_width, half_height),
            (width, height),
        ],
        RawVideoFormat::I422 => vec![(width, height), (half_width, height), (half_width, height)],
        RawVideoFormat::I444 => vec![(width, height); 3],
        RawVideoFormat::Nv12 => vec![(width, height), (half_width * 2, half_height)],
        RawVideoFormat::Rgba |
        RawVideoFormat::Rgbx |
        RawVideoFormat::Bgra |
        RawVideoFormat::Bgrx => vec![(width * 4, height)],
    }
}

/// The caps and the buffer for a raw frame that is given to a video encoder.
fn raw_video_buffer(
    frame: &RawVideoFrame,
    config: &VideoEncoderConfig,
    timeline: &Timeline,
) -> Result<(gstreamer::Caps, gstreamer::Buffer), String> {
    let planes = plane_sizes(frame.format, frame.width, frame.height);
    let expected_size: usize = planes.iter().map(|(row, rows)| row * rows).sum();
    if frame.width == 0 || frame.height == 0 || frame.data.len() < expected_size {
        return Err("Invalid video frame".to_owned());
    }

    let mut builder = gstreamer_video::VideoInfo::builder(
        gst_video_format(frame.format),
        frame.width,
        frame.height,
    )
    .fps(framerate(config));
    let colorimetry = frame.color.and_then(|color| {
        let name = match (color.matrix, color.full_range) {
            (RawColorMatrix::Rgb, _) => "sRGB",
            (RawColorMatrix::Bt709, false) => "bt709",
            (RawColorMatrix::Bt601, false) => "bt601",
            (RawColorMatrix::Bt2020, false) => "bt2020",
            // Full range YUV has no named colorimetry: range, matrix, transfer, primaries.
            (RawColorMatrix::Bt709, true) => "1:3:5:1",
            (RawColorMatrix::Bt601, true) => "1:4:6:4",
            (RawColorMatrix::Bt2020, true) => "1:9:14:9",
        };
        name.parse::<gstreamer_video::VideoColorimetry>().ok()
    });
    if let Some(colorimetry) = colorimetry.as_ref() {
        builder = builder.colorimetry(colorimetry);
    }
    let info = builder
        .build()
        .map_err(|_| "Unsupported video frame layout".to_owned())?;
    let caps = info
        .to_caps()
        .map_err(|_| "Unsupported video frame layout".to_owned())?;

    // The rows of a buffer are padded, so the tightly packed planes are copied row by row.
    let mut buffer = gstreamer::Buffer::with_size(info.size())
        .map_err(|_| "Could not allocate a video buffer".to_owned())?;
    {
        let buffer = buffer.get_mut().unwrap();
        buffer.set_pts(timeline.to_buffer_time(frame.timestamp));
        if let Some(duration) = frame.duration.and_then(clock_time_from_useconds) {
            buffer.set_duration(duration);
        }
        let mut map = buffer
            .map_writable()
            .map_err(|_| "Could not map a video buffer".to_owned())?;
        let destination = map.as_mut_slice();
        let mut source_offset = 0;
        for (index, (row_size, rows)) in planes.iter().enumerate() {
            let stride = info.stride()[index] as usize;
            let offset = info.offset()[index];
            for row in 0..*rows {
                let start = offset + row * stride;
                let Some(destination_row) = destination.get_mut(start..start + row_size) else {
                    return Err("Unexpected video buffer layout".to_owned());
                };
                destination_row
                    .copy_from_slice(&frame.data[source_offset..source_offset + row_size]);
                source_offset += row_size;
            }
        }
    }
    Ok((caps, buffer))
}

fn framerate(config: &VideoEncoderConfig) -> gstreamer::Fraction {
    config
        .framerate
        .filter(|framerate| framerate.is_finite() && *framerate >= 1.0 && *framerate <= 1000.0)
        .and_then(gstreamer::Fraction::approximate_f64)
        .unwrap_or_else(|| gstreamer::Fraction::new(30, 1))
}

fn raw_audio_caps(sample_rate: u32, channels: u32) -> gstreamer::Caps {
    let mut builder = gstreamer::Caps::builder("audio/x-raw")
        .field("format", gstreamer_audio::AUDIO_FORMAT_F32.to_str())
        .field("layout", "interleaved")
        .field("rate", sample_rate as i32)
        .field("channels", channels as i32);
    if channels > 2 {
        // Without a channel mask, more than two channels are treated as unpositioned.
        builder = builder.field("channel-mask", gstreamer::Bitmask::new(0));
    }
    builder.build()
}

/// Reports the errors and the end of the stream of a pipeline.
fn watch_bus(
    pipeline: &gstreamer::Pipeline,
    shared: &Arc<Shared>,
    timeline: &Arc<Timeline>,
) -> Result<Receiver<()>, String> {
    let (done_sender, done) = mpsc::channel();
    let done_sender = Mutex::new(done_sender);
    let shared = shared.clone();
    let timeline = timeline.clone();
    let bus = pipeline
        .bus()
        .ok_or_else(|| "The pipeline has no bus".to_owned())?;
    bus.set_sync_handler(move |_, message| {
        match message.view() {
            gstreamer::MessageView::Error(error) => {
                if !timeline.ends_without_output.load(Ordering::Acquire) {
                    shared.fail(error.error().to_string());
                }
                let _ = done_sender.lock().unwrap().send(());
            },
            gstreamer::MessageView::Eos(_) => {
                let _ = done_sender.lock().unwrap().send(());
            },
            _ => {},
        }
        gstreamer::BusSyncReply::Drop
    });
    Ok(done)
}

fn build_pipeline(
    config_id: u64,
    config: &CodecConfig,
    shared: &Arc<Shared>,
) -> Result<ActivePipeline, String> {
    let pipeline = gstreamer::Pipeline::new();
    let appsrc = make_element("appsrc")?;
    let appsink = make_element("appsink")?;
    let timeline = Arc::new(Timeline::default());

    let mut elements = vec![appsrc.clone()];
    let mut input_caps = None;
    let callbacks = match config {
        CodecConfig::VideoEncoder(config) => {
            video_encoder_elements(config, &mut elements)?;
            encoder_callbacks(config_id, None, shared.clone(), timeline.clone())
        },
        CodecConfig::VideoDecoder(config) => {
            input_caps = Some(video_decoder_elements(config, &mut elements)?);
            video_decoder_callbacks(shared.clone(), timeline.clone())
        },
        CodecConfig::AudioEncoder(config) => {
            audio_encoder_elements(config, &mut elements)?;
            // Opus packets are 20 ms long, unless another duration is configured.
            let packet_duration = config.frame_duration.unwrap_or(20_000);
            encoder_callbacks(
                config_id,
                Some(packet_duration),
                shared.clone(),
                timeline.clone(),
            )
        },
        CodecConfig::AudioDecoder(config) => {
            input_caps = Some(audio_decoder_elements(config, &mut elements)?);
            audio_decoder_callbacks(shared.clone(), timeline.clone(), priming_frames(config))
        },
    };
    elements.push(appsink.clone());

    pipeline
        .add_many(&elements)
        .map_err(|error| error.to_string())?;
    gstreamer::Element::link_many(&elements)
        .map_err(|_| "Could not link the elements of the codec".to_owned())?;

    let appsrc = appsrc
        .downcast::<AppSrc>()
        .map_err(|_| "appsrc has an unexpected type".to_owned())?;
    appsrc.set_format(gstreamer::Format::Time);
    appsrc.set_max_bytes(0);
    appsrc.set_caps(input_caps.as_ref());

    let appsink = appsink
        .downcast::<AppSink>()
        .map_err(|_| "appsink has an unexpected type".to_owned())?;
    // Outputs are wanted as fast as they are produced, not at the pace of their timestamps,
    // and the pipeline should not wait for a first output before it starts.
    appsink.set_property("sync", false);
    appsink.set_property("async", false);
    appsink.set_callbacks(callbacks);

    let done = watch_bus(&pipeline, shared, &timeline)?;
    if pipeline.set_state(gstreamer::State::Playing).is_err() {
        let _ = pipeline.set_state(gstreamer::State::Null);
        return Err("Could not start the codec".to_owned());
    }

    let is_videotoolbox_encoder = matches!(
        config,
        CodecConfig::VideoEncoder(config)
            if video_encoder_element(config.codec) == Some("vtenc_h264")
    );
    Ok(ActivePipeline {
        pipeline,
        appsrc,
        done,
        timeline,
        input_caps,
        audio_time: 0,
        chunks: 0,
        is_decoder: matches!(
            config,
            CodecConfig::VideoDecoder(_) | CodecConfig::AudioDecoder(_)
        ),
        frames: 0,
        // The encoder of VideoToolbox only starts the key frame that it is asked for one
        // frame later. The first frame of a stream is a key frame with every encoder.
        restarts_for_key_frames: is_videotoolbox_encoder,
        awaits_outputs: is_videotoolbox_encoder,
    })
}

fn video_encoder_elements(
    config: &VideoEncoderConfig,
    elements: &mut Vec<gstreamer::Element>,
) -> Result<(), String> {
    let name = video_encoder_element(config.codec)
        .ok_or_else(|| "No encoder is available for the video codec".to_owned())?;

    // Convert every input to I420 frames of the configured size.
    elements.push(make_element("videoconvert")?);
    if element_is_available("videoscale") {
        elements.push(make_element("videoscale")?);
    }
    elements.push(caps_filter(
        &gstreamer::Caps::builder("video/x-raw")
            .field("format", "I420")
            .field("width", config.width as i32)
            .field("height", config.height as i32)
            .build(),
    )?);

    let bitrate = config.bitrate.unwrap_or_else(|| {
        // A default in the spirit of what other implementations choose: about 0.07 bits per
        // pixel at 30 frames per second.
        (u64::from(config.width) * u64::from(config.height) * 2).max(256_000)
    });
    let kilobits = (bitrate / 1000).max(1).to_string();
    let encoder = make_element(name)?;
    match name {
        "vp8enc" | "vp9enc" => {
            // A deadline of one microsecond selects the realtime mode of libvpx, which does
            // not delay or reorder frames.
            set_property(&encoder, "deadline", "1")?;
            set_property(&encoder, "lag-in-frames", "0")?;
            let speed = match (name, config.realtime) {
                ("vp8enc", true) => "8",
                ("vp8enc", false) => "4",
                (_, true) => "8",
                (_, false) => "6",
            };
            set_property(&encoder, "cpu-used", speed)?;
            set_property(&encoder, "keyframe-max-dist", KEY_FRAME_INTERVAL)?;
            set_property(&encoder, "target-bitrate", &bitrate.to_string())?;
            set_property(
                &encoder,
                "end-usage",
                if config.constant_bitrate {
                    "cbr"
                } else {
                    "vbr"
                },
            )?;
        },
        "x264enc" => {
            set_property(&encoder, "tune", "zerolatency")?;
            set_property(
                &encoder,
                "speed-preset",
                if config.realtime {
                    "ultrafast"
                } else {
                    "veryfast"
                },
            )?;
            set_property(&encoder, "bitrate", &kilobits)?;
            set_property(&encoder, "key-int-max", KEY_FRAME_INTERVAL)?;
        },
        "openh264enc" => {
            set_property(&encoder, "bitrate", &bitrate.to_string())?;
            set_property(&encoder, "gop-size", KEY_FRAME_INTERVAL)?;
        },
        "vtenc_h264" => {
            set_property(&encoder, "realtime", "true")?;
            set_property(&encoder, "allow-frame-reordering", "false")?;
            set_property(&encoder, "bitrate", &kilobits)?;
            // With its default rate control the encoder goes by its quality setting alone,
            // whatever the bitrate is. The constant bitrate mode is the one that uses the
            // bitrate that is asked for, so it is also used when a variable bitrate is asked
            // for: an encoder that stays close to the bitrate at all times is within what
            // that mode allows, and one that ignores the bitrate is not.
            set_property(&encoder, "rate-control", "cbr")?;
            set_property(&encoder, "max-keyframe-interval", KEY_FRAME_INTERVAL)?;
        },
        _ => {},
    }
    elements.push(encoder);

    if config.codec == VideoCodec::H264 {
        {
            let profile = match config.h264_profile {
                // The name that the encoder of VideoToolbox has for the profile.
                Some(66) if name == "vtenc_h264" => Some("baseline"),
                Some(66) => Some("constrained-baseline"),
                Some(77) => Some("main"),
                Some(100) => Some("high"),
                _ => None,
            };
            if let Some(profile) = profile {
                elements.push(caps_filter(
                    &gstreamer::Caps::builder("video/x-h264")
                        .field("profile", profile)
                        .build(),
                )?);
            }
        }
        elements.push(make_element("h264parse")?);
        elements.push(caps_filter(
            &gstreamer::Caps::builder("video/x-h264")
                .field(
                    "stream-format",
                    match config.h264_format {
                        H264Format::Avc => "avc",
                        H264Format::AnnexB => "byte-stream",
                    },
                )
                .field("alignment", "au")
                .build(),
        )?);
    }
    Ok(())
}

fn video_decoder_elements(
    config: &VideoDecoderConfig,
    elements: &mut Vec<gstreamer::Element>,
) -> Result<gstreamer::Caps, String> {
    let name = video_decoder_element(config.codec)
        .ok_or_else(|| "No decoder is available for the video codec".to_owned())?;

    let mut caps = match config.codec {
        VideoCodec::Vp8 => gstreamer::Caps::builder("video/x-vp8"),
        VideoCodec::Vp9 => gstreamer::Caps::builder("video/x-vp9"),
        VideoCodec::H264 => {
            let caps = gstreamer::Caps::builder("video/x-h264").field("alignment", "au");
            match config.description.as_ref() {
                Some(description) => caps.field("stream-format", "avc").field(
                    "codec_data",
                    gstreamer::Buffer::from_mut_slice(description.clone()),
                ),
                None => caps.field("stream-format", "byte-stream"),
            }
        },
    };
    if let (Some(width), Some(height)) = (config.coded_width, config.coded_height) {
        if !is_supported_frame_size(width, height) {
            return Err("The size of the coded frames is not supported".to_owned());
        }
        caps = caps
            .field("width", width as i32)
            .field("height", height as i32);
    }

    // The size of the frames is what the bitstream says it is, whatever the configuration
    // says. Larger frames than are supported are refused before they are allocated, where
    // the size is known before the decoder: the parser reads it from the parameter sets of
    // H.264, and the headers of VP8 and VP9 key frames are inspected before they are
    // decoded.
    let supported_size = gstreamer::IntRange::new(1, MAX_VIDEO_DIMENSION as i32);
    if config.codec == VideoCodec::H264 {
        elements.push(make_element("h264parse")?);
        elements.push(caps_filter(
            &gstreamer::Caps::builder("video/x-h264")
                .field("width", supported_size)
                .field("height", supported_size)
                .build(),
        )?);
    }
    let decoder = make_element(name)?;
    // Report the first decoding error, instead of silently skipping broken chunks.
    set_property(&decoder, "max-errors", "0")?;
    set_property(&decoder, "qos", "false")?;
    elements.push(decoder);
    elements.push(make_element("videoconvert")?);
    elements.push(caps_filter(
        &gstreamer::Caps::builder("video/x-raw")
            .field("format", "I420")
            .field("width", supported_size)
            .field("height", supported_size)
            .build(),
    )?);
    Ok(caps.build())
}

fn audio_encoder_elements(
    config: &AudioEncoderConfig,
    elements: &mut Vec<gstreamer::Element>,
) -> Result<(), String> {
    let name = audio_encoder_element(config.codec)
        .ok_or_else(|| "No encoder is available for the audio codec".to_owned())?;
    // The encoder may only support some sample rates.
    elements.push(make_element("audioconvert")?);
    elements.push(make_element("audioresample")?);
    // Encode the configured number of channels at the configured sample rate, whatever the
    // layout of the audio that is given to the encoder is. Opus only knows five sample
    // rates: audio at any other rate is encoded at 48 kHz.
    let rate = match config.codec {
        AudioCodec::Opus => match config.sample_rate {
            8_000 | 12_000 | 16_000 | 24_000 | 48_000 => config.sample_rate,
            _ => 48_000,
        },
    };
    elements.push(caps_filter(
        &gstreamer::Caps::builder("audio/x-raw")
            .field("rate", rate as i32)
            .field("channels", config.channels as i32)
            .build(),
    )?);
    let encoder = make_element(name)?;
    if let Some(bitrate) = config.bitrate {
        set_property(&encoder, "bitrate", &bitrate.to_string())?;
    }
    set_property(
        &encoder,
        "bitrate-type",
        if config.constant_bitrate {
            "cbr"
        } else {
            "vbr"
        },
    )?;
    let frame_size = match config.frame_duration {
        Some(2_500) => Some("2.5"),
        Some(5_000) => Some("5"),
        Some(10_000) => Some("10"),
        Some(20_000) => Some("20"),
        Some(40_000) => Some("40"),
        Some(60_000) => Some("60"),
        _ => None,
    };
    if let Some(frame_size) = frame_size {
        set_property(&encoder, "frame-size", frame_size)?;
    }
    if let Some(complexity) = config.complexity {
        set_property(&encoder, "complexity", &complexity.to_string())?;
    }
    set_property(
        &encoder,
        "packet-loss-percentage",
        &config.packet_loss_percentage.to_string(),
    )?;
    set_property(&encoder, "inband-fec", &config.inband_fec.to_string())?;
    set_property(&encoder, "dtx", &config.dtx.to_string())?;
    elements.push(encoder);
    Ok(())
}

fn audio_decoder_elements(
    config: &AudioDecoderConfig,
    elements: &mut Vec<gstreamer::Element>,
) -> Result<gstreamer::Caps, String> {
    let name = audio_decoder_element(config.codec)
        .ok_or_else(|| "No decoder is available for the audio codec".to_owned())?;

    let caps = match config.codec {
        AudioCodec::Opus => {
            let caps =
                gstreamer::Caps::builder("audio/x-opus").field("channel-mapping-family", 0i32);
            match config.description.as_ref() {
                // The identification header, followed by an empty comment header.
                Some(description) => {
                    let mut comments = b"OpusTags".to_vec();
                    comments.extend_from_slice(&[0; 8]);
                    caps.field(
                        "streamheader",
                        gstreamer::Array::new([
                            gstreamer::Buffer::from_mut_slice(description.clone()),
                            gstreamer::Buffer::from_mut_slice(comments),
                        ]),
                    )
                },
                None => caps
                    .field("channels", config.channels as i32)
                    .field("rate", 48_000i32),
            }
        },
    };

    let decoder = make_element(name)?;
    set_property(&decoder, "max-errors", "0")?;
    elements.push(decoder);
    elements.push(make_element("audioconvert")?);
    elements.push(make_element("audioresample")?);
    elements.push(caps_filter(&raw_audio_caps(
        config.sample_rate,
        config.channels,
    ))?);
    Ok(caps.build())
}

/// The codec specific configuration that is advertised in the caps of encoded data.
fn description_from_caps(caps: &gstreamer::CapsRef, audio: bool) -> Option<Vec<u8>> {
    let structure = caps.structure(0)?;
    let buffer = if audio {
        // The first stream header of Opus is the identification header.
        let headers = structure.get::<gstreamer::Array>("streamheader").ok()?;
        headers.first()?.get::<gstreamer::Buffer>().ok()?
    } else {
        structure.get::<gstreamer::Buffer>("codec_data").ok()?
    };
    let map = buffer.map_readable().ok()?;
    Some(map.as_slice().to_vec())
}

/// The callbacks of the sink of an encoder. `audio_packet_duration` is the duration of the
/// packets of an audio encoder, in microseconds, and `None` for a video encoder.
fn encoder_callbacks(
    config_id: u64,
    audio_packet_duration: Option<u64>,
    shared: Arc<Shared>,
    timeline: Arc<Timeline>,
) -> AppSinkCallbacks {
    let audio = audio_packet_duration.is_some();
    AppSinkCallbacks::builder()
        .new_sample(move |appsink| {
            let sample = appsink
                .pull_sample()
                .map_err(|_| gstreamer::FlowError::Eos)?;
            timeline.activity.fetch_add(1, Ordering::AcqRel);
            let Some(buffer) = sample.buffer() else {
                return Ok(gstreamer::FlowSuccess::Ok);
            };
            // Stream headers are reported as the description of the chunks instead.
            if buffer.flags().contains(gstreamer::BufferFlags::HEADER) && audio {
                return Ok(gstreamer::FlowSuccess::Ok);
            }
            let map = buffer
                .map_readable()
                .map_err(|_| gstreamer::FlowError::Error)?;
            let duration = buffer.duration().map(|duration| duration.useconds());
            let (timestamp, duration, key) = if let Some(packet_duration) = audio_packet_duration {
                // The encoder splits the audio into packets of its own size, so that the
                // timestamps follow from the position of the packet in the stream. (The
                // timestamps of the buffers are of no use: they are shifted by the
                // look-ahead of the encoder.)
                let base = timeline.base.lock().unwrap().unwrap_or(0);
                let index = timeline.outputs.fetch_add(1, Ordering::AcqRel);
                let position = index.saturating_mul(packet_duration) as i64;
                (base.saturating_add(position), Some(packet_duration), true)
            } else {
                // Every frame is encoded into one chunk, in the order of the frames. The
                // chunk has the timestamp of the buffer of its frame: frames before that
                // one, if any are left, were dropped by the encoder.
                let frame = {
                    let mut pending = timeline.pending.lock().unwrap();
                    let position = buffer
                        .pts()
                        .and_then(|pts| pending.iter().position(|(time, ..)| *time == pts));
                    match position {
                        Some(position) => pending.drain(..=position).next_back(),
                        None => pending.pop_front(),
                    }
                };
                let (timestamp, frame_duration) = match frame {
                    Some((_, timestamp, frame_duration)) => (timestamp, frame_duration),
                    None => (
                        buffer.pts().map_or(0, |pts| timeline.from_buffer_time(pts)),
                        duration,
                    ),
                };
                timeline.outputs.fetch_add(1, Ordering::AcqRel);
                let key = !buffer.flags().contains(gstreamer::BufferFlags::DELTA_UNIT);
                (timestamp, frame_duration, key)
            };
            let caps = sample.caps();
            let audio_format = caps
                .filter(|_| audio)
                .and_then(|caps| gstreamer_audio::AudioInfo::from_caps(caps).ok())
                .map(|info| (info.rate(), info.channels()))
                .or_else(|| {
                    // Encoded audio caps are not raw audio caps: read the fields directly.
                    let structure = caps.filter(|_| audio)?.structure(0)?;
                    Some((
                        structure.get::<i32>("rate").ok()? as u32,
                        structure.get::<i32>("channels").ok()? as u32,
                    ))
                });
            shared.emit(CodecEvent::Output(CodecOutput::Chunk {
                chunk: EncodedChunk {
                    data: map.as_slice().to_vec(),
                    key,
                    timestamp,
                    duration,
                },
                config_id,
                description: caps.and_then(|caps| description_from_caps(caps, audio)),
                audio_format,
            }));
            Ok(gstreamer::FlowSuccess::Ok)
        })
        .build()
}

fn video_decoder_callbacks(shared: Arc<Shared>, timeline: Arc<Timeline>) -> AppSinkCallbacks {
    AppSinkCallbacks::builder()
        .new_sample(move |appsink| {
            let sample = appsink
                .pull_sample()
                .map_err(|_| gstreamer::FlowError::Eos)?;
            timeline.activity.fetch_add(1, Ordering::AcqRel);
            let (Some(buffer), Some(caps)) = (sample.buffer(), sample.caps()) else {
                return Ok(gstreamer::FlowSuccess::Ok);
            };
            let info = gstreamer_video::VideoInfo::from_caps(caps)
                .map_err(|_| gstreamer::FlowError::NotNegotiated)?;
            // The size of the frame was decided by the bitstream.
            if !is_supported_frame_size(info.width(), info.height()) {
                shared.fail("The size of a decoded frame is not supported".to_owned());
                return Err(gstreamer::FlowError::Error);
            }
            let frame = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
                .map_err(|_| gstreamer::FlowError::Error)?;

            // Copy the planes without the padding of their rows.
            let planes = plane_sizes(RawVideoFormat::I420, info.width(), info.height());
            let mut data = Vec::with_capacity(planes.iter().map(|(row, rows)| row * rows).sum());
            for (index, (row_size, rows)) in planes.iter().enumerate() {
                let plane = frame
                    .plane_data(index as u32)
                    .map_err(|_| gstreamer::FlowError::Error)?;
                let stride = frame.plane_stride()[index] as usize;
                for row in 0..*rows {
                    let start = row * stride;
                    let row_data = plane
                        .get(start..start + row_size)
                        .ok_or(gstreamer::FlowError::Error)?;
                    data.extend_from_slice(row_data);
                }
            }

            let colorimetry = info.colorimetry();
            let matrix = match colorimetry.matrix() {
                gstreamer_video::VideoColorMatrix::Bt709 => Some(RawColorMatrix::Bt709),
                gstreamer_video::VideoColorMatrix::Bt601 => Some(RawColorMatrix::Bt601),
                gstreamer_video::VideoColorMatrix::Bt2020 => Some(RawColorMatrix::Bt2020),
                gstreamer_video::VideoColorMatrix::Rgb => Some(RawColorMatrix::Rgb),
                _ => None,
            };
            let color = matrix.map(|matrix| RawColorInfo {
                matrix,
                full_range: colorimetry.range() == gstreamer_video::VideoColorRange::Range0_255,
            });

            // The frame has the timestamp and duration of the chunk that it was decoded
            // from, which the decoder identifies by the timestamp of its buffer.
            let chunk = buffer.pts().and_then(|pts| {
                let mut chunks = timeline.chunks.lock().unwrap();
                if timeline.sequence.load(Ordering::Acquire) > 0 {
                    // Earlier chunks had no output: they were frames that are not shown.
                    *chunks = chunks.split_off(&pts);
                }
                chunks.remove(&pts)
            });
            let (timestamp, duration) = chunk.unwrap_or_else(|| {
                (
                    buffer.pts().map_or(0, |pts| timeline.from_buffer_time(pts)),
                    buffer.duration().map(|duration| duration.useconds()),
                )
            });

            timeline.outputs.fetch_add(1, Ordering::AcqRel);
            shared.emit(CodecEvent::Output(CodecOutput::VideoFrame(RawVideoFrame {
                format: RawVideoFormat::I420,
                width: info.width(),
                height: info.height(),
                data,
                timestamp,
                duration,
                color,
            })));
            Ok(gstreamer::FlowSuccess::Ok)
        })
        .build()
}

/// The number of frames at the start of the decoded audio that are not part of the encoded
/// signal, and have to be discarded.
fn priming_frames(config: &AudioDecoderConfig) -> u64 {
    match (config.codec, config.description.as_deref()) {
        // The pre-skip field of the identification header, which counts frames at 48 kHz.
        // <https://www.rfc-editor.org/rfc/rfc7845#section-5.1>
        (AudioCodec::Opus, Some(header)) if header.len() >= 12 => {
            let pre_skip = u64::from(u16::from_le_bytes([header[10], header[11]]));
            (pre_skip * u64::from(config.sample_rate)).div_ceil(48_000)
        },
        _ => 0,
    }
}

fn audio_decoder_callbacks(
    shared: Arc<Shared>,
    timeline: Arc<Timeline>,
    priming_frames: u64,
) -> AppSinkCallbacks {
    let priming_frames = AtomicU64::new(priming_frames);
    AppSinkCallbacks::builder()
        .new_sample(move |appsink| {
            let sample = appsink
                .pull_sample()
                .map_err(|_| gstreamer::FlowError::Eos)?;
            timeline.activity.fetch_add(1, Ordering::AcqRel);
            let (Some(buffer), Some(caps)) = (sample.buffer(), sample.caps()) else {
                return Ok(gstreamer::FlowSuccess::Ok);
            };
            let info = gstreamer_audio::AudioInfo::from_caps(caps)
                .map_err(|_| gstreamer::FlowError::NotNegotiated)?;
            let map = buffer
                .map_readable()
                .map_err(|_| gstreamer::FlowError::Error)?;
            let mut samples: Vec<f32> = map
                .as_slice()
                .chunks_exact(4)
                .map(|sample| f32::from_ne_bytes([sample[0], sample[1], sample[2], sample[3]]))
                .collect();
            if samples.is_empty() || info.channels() == 0 || info.rate() == 0 {
                return Ok(gstreamer::FlowSuccess::Ok);
            }
            timeline.outputs.fetch_add(1, Ordering::AcqRel);
            let mut timestamp = buffer.pts().map_or(0, |pts| timeline.from_buffer_time(pts));

            // Discard the priming frames, and move the timestamp of what is left of the
            // output by the duration of the discarded frames.
            let frames = (samples.len() / info.channels() as usize) as u64;
            let discarded = frames.min(priming_frames.load(Ordering::Acquire));
            if discarded > 0 {
                priming_frames.fetch_sub(discarded, Ordering::AcqRel);
                samples.drain(..discarded as usize * info.channels() as usize);
                let discarded_duration =
                    (discarded * 1_000_000 + u64::from(info.rate()) / 2) / u64::from(info.rate());
                timestamp = timestamp.saturating_add(discarded_duration as i64);
                if samples.is_empty() {
                    return Ok(gstreamer::FlowSuccess::Ok);
                }
            }
            shared.emit(CodecEvent::Output(CodecOutput::AudioData(RawAudioData {
                sample_rate: info.rate(),
                channels: info.channels(),
                samples,
                timestamp,
            })));
            Ok(gstreamer::FlowSuccess::Ok)
        })
        .build()
}
