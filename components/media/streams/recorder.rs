/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Backend-agnostic abstractions used to implement
//! [MediaStream Recording](https://w3c.github.io/mediacapture-record/) and
//! [Media Capture from DOM Elements](https://w3c.github.io/mediacapture-fromelement/).

use std::time::Duration;

use crate::registry::MediaStreamId;

/// The layout of the pixels of a [`VideoFrame`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VideoFramePixelFormat {
    /// 8-bit red, green, blue and an ignored fourth byte.
    Rgbx,
    /// 8-bit blue, green, red and an ignored fourth byte.
    Bgrx,
}

/// A raw video frame pushed by a producer (for example a canvas) into a media stream.
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub format: VideoFramePixelFormat,
    /// Tightly packed rows of `width * 4` bytes, top row first.
    pub data: Vec<u8>,
}

/// The producer side of a video media stream whose frames are provided by the
/// embedding engine instead of a capture device.
pub trait VideoFrameInput: Send {
    /// Whether a consumer (a recorder, a player, a peer connection) is currently
    /// pulling frames from the stream. Producers may skip expensive frame readbacks
    /// when this is `false`.
    fn has_consumer(&self) -> bool;

    /// Push a new frame. The most recent frame is retained so that a consumer
    /// attaching later starts with the current content of the source.
    fn push_frame(&self, frame: VideoFrame);
}

/// <https://w3c.github.io/mediacapture-record/#enumdef-bitratemode>
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MediaRecorderBitrateMode {
    Constant,
    Variable,
}

/// Configuration of a single recording.
#[derive(Clone, Debug)]
pub struct MediaRecorderOptions {
    /// The fully resolved MIME type (container plus `codecs` parameter), as returned
    /// by `Backend::resolve_media_recorder_mime_type`.
    pub mime_type: String,
    pub audio_bits_per_second: u32,
    pub video_bits_per_second: u32,
    pub audio_bitrate_mode: MediaRecorderBitrateMode,
    /// The `timeslice` argument of `MediaRecorder.start()`.
    pub timeslice: Option<Duration>,
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorderoptions-videokeyframeintervalduration>
    pub video_key_frame_interval_duration: Option<Duration>,
    /// <https://w3c.github.io/mediacapture-record/#dom-mediarecorderoptions-videokeyframeintervalcount>
    pub video_key_frame_interval_count: Option<u32>,
}

/// Events reported by a running recorder. They are delivered in order from a
/// backend thread.
#[derive(Debug)]
pub enum MediaRecorderEvent {
    /// The recording pipeline is running and gathering data.
    Started,
    /// The recording was paused in response to `MediaRecorder::pause`.
    Paused,
    /// The recording was resumed in response to `MediaRecorder::resume`.
    Resumed,
    /// A chunk of muxed container data. Chunks concatenated in order form a valid file.
    Data {
        data: Vec<u8>,
        /// Milliseconds between the beginning of the first chunk of this recording
        /// and the beginning of this chunk.
        timecode: f64,
    },
    /// A fatal error. A final `Data` and `Stopped` always follow.
    Error(String),
    /// The recording has finished; no further events will be sent.
    Stopped,
}

/// Receives the [`MediaRecorderEvent`]s of a recording. It is used from a backend
/// thread.
pub trait MediaRecorderEventSink: Send {
    /// Deliver an event. Returns `false` if the receiver is gone.
    fn send(&self, event: MediaRecorderEvent) -> bool;

    /// Whether the receiver is gone, in which case the recording is torn down. This
    /// lets the backend notice a receiver which disappears (for example because its
    /// document was unloaded) while no event is due.
    fn is_closed(&self) -> bool;
}

#[derive(Debug)]
pub enum MediaRecorderError {
    /// The MIME type, or the combination of MIME type and tracks, cannot be recorded.
    NotSupported(String),
    /// The process already has as many recordings as it can have.
    TooManyRecordings,
    Backend(String),
}

/// A handle to a running recording. All methods are asynchronous: they only
/// signal the recording thread and never block on media processing.
pub trait MediaRecorder: Send {
    fn pause(&self);
    fn resume(&self);
    /// The track backed by the given stream has ended: nothing it produces from now
    /// on may end up in the recording. The other tracks keep being recorded.
    fn end_track(&self, stream: &MediaStreamId);
    /// Flush the data gathered so far as a [`MediaRecorderEvent::Data`].
    fn request_data(&self);
    /// Finish the recording: the remaining data is flushed, followed by
    /// [`MediaRecorderEvent::Stopped`].
    fn stop(&self);
}
