/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A backend-independent interface to audio and video encoders and decoders, as needed by
//! the [WebCodecs](https://w3c.github.io/webcodecs/) API.
//!
//! A [`MediaCodec`] processes its messages in the order they were sent, on a thread owned by
//! the backend, and reports back through a [`CodecEventSink`]. Outputs are reported in the
//! order they are produced.

/// The largest width and height of the video frames that codecs encode and decode.
pub const MAX_VIDEO_DIMENSION: u32 = 8192;

/// The video codecs that a backend can be asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoCodec {
    Vp8,
    Vp9,
    H264,
}

/// The audio codecs that a backend can be asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioCodec {
    Opus,
}

/// The layout of the pixels of a [`RawVideoFrame`]. All formats use 8 bits per sample.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RawVideoFormat {
    /// Planar 4:2:0 Y, U, V.
    I420,
    /// Planar 4:2:0 Y, U, V, A.
    I420A,
    /// Planar 4:2:2 Y, U, V.
    I422,
    /// Planar 4:4:4 Y, U, V.
    I444,
    /// Planar 4:2:0 Y, then interleaved U and V.
    Nv12,
    Rgba,
    Rgbx,
    Bgra,
    Bgrx,
}

/// The matrix coefficients used to derive luma and chroma from RGB.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RawColorMatrix {
    Rgb,
    Bt709,
    Bt601,
    Bt2020,
}

/// How the samples of a [`RawVideoFrame`] are to be interpreted as colours.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RawColorInfo {
    pub matrix: RawColorMatrix,
    pub full_range: bool,
}

/// An uncompressed video frame.
#[derive(Clone, Debug)]
pub struct RawVideoFrame {
    pub format: RawVideoFormat,
    pub width: u32,
    pub height: u32,
    /// The planes of `format`, one after the other, with rows of exactly the plane's width
    /// (sub-sampled planes of frames with odd dimensions are rounded up).
    pub data: Vec<u8>,
    /// The presentation timestamp, in microseconds.
    pub timestamp: i64,
    /// The duration, in microseconds.
    pub duration: Option<u64>,
    /// The colour interpretation of the samples, if known.
    pub color: Option<RawColorInfo>,
}

/// Uncompressed audio.
#[derive(Clone, Debug)]
pub struct RawAudioData {
    pub sample_rate: u32,
    pub channels: u32,
    /// Interleaved samples; the number of frames is `samples.len() / channels`.
    pub samples: Vec<f32>,
    /// The presentation timestamp of the first frame, in microseconds.
    pub timestamp: i64,
}

/// A chunk of encoded audio or video.
#[derive(Clone, Debug)]
pub struct EncodedChunk {
    pub data: Vec<u8>,
    /// Whether the chunk can be decoded without any earlier chunk.
    pub key: bool,
    /// The presentation timestamp, in microseconds.
    pub timestamp: i64,
    /// The duration, in microseconds.
    pub duration: Option<u64>,
}

/// The bitstream format of H.264 chunks produced by an encoder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum H264Format {
    /// Length-prefixed NAL units; parameter sets are in the decoder configuration record.
    Avc,
    /// Start code prefixed NAL units, with in-band parameter sets.
    AnnexB,
}

#[derive(Clone, Debug)]
pub struct VideoEncoderConfig {
    pub codec: VideoCodec,
    /// The size of the encoded frames. Frames of other sizes are scaled.
    pub width: u32,
    pub height: u32,
    /// The target bitrate, in bits per second.
    pub bitrate: Option<u64>,
    /// The expected frame rate, in frames per second.
    pub framerate: Option<f64>,
    /// Whether to prefer low latency over quality.
    pub realtime: bool,
    /// Whether to target a constant instead of a variable bitrate.
    pub constant_bitrate: bool,
    /// For [`VideoCodec::H264`], the `profile_idc` to encode with.
    pub h264_profile: Option<u8>,
    /// For [`VideoCodec::H264`], the bitstream format to produce.
    pub h264_format: H264Format,
}

#[derive(Clone, Debug)]
pub struct VideoDecoderConfig {
    pub codec: VideoCodec,
    pub coded_width: Option<u32>,
    pub coded_height: Option<u32>,
    /// Codec specific configuration, such as an `AVCDecoderConfigurationRecord`. H.264 chunks
    /// are in the AVC format if this is present, and in the Annex B format otherwise.
    pub description: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct AudioEncoderConfig {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u32,
    /// The target bitrate, in bits per second.
    pub bitrate: Option<u64>,
    /// Whether to target a constant instead of a variable bitrate.
    pub constant_bitrate: bool,
    /// The duration of the audio in one encoded packet, in microseconds.
    pub frame_duration: Option<u64>,
    /// The computational complexity of the encoder, from 0 to 10.
    pub complexity: Option<u32>,
    /// The expected packet loss, in percent.
    pub packet_loss_percentage: u32,
    /// Whether to include in-band forward error correction data.
    pub inband_fec: bool,
    /// Whether to use discontinuous transmission.
    pub dtx: bool,
}

#[derive(Clone, Debug)]
pub struct AudioDecoderConfig {
    pub codec: AudioCodec,
    /// The sample rate and channel count of the decoded audio.
    pub sample_rate: u32,
    pub channels: u32,
    /// Codec specific configuration, such as an Opus identification header.
    pub description: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub enum CodecConfig {
    VideoEncoder(VideoEncoderConfig),
    VideoDecoder(VideoDecoderConfig),
    AudioEncoder(AudioEncoderConfig),
    AudioDecoder(AudioDecoderConfig),
}

/// One unit of work for a [`MediaCodec`]. The kind of input has to match the kind of codec
/// that was configured.
#[derive(Clone, Debug)]
pub enum CodecInput {
    /// A frame for a video encoder.
    VideoFrame {
        frame: RawVideoFrame,
        /// Whether the frame has to be encoded as a key frame.
        key_frame: bool,
    },
    /// Audio for an audio encoder.
    AudioData(RawAudioData),
    /// A chunk for an audio or video decoder.
    Chunk(EncodedChunk),
}

#[derive(Clone, Debug)]
pub enum CodecOutput {
    /// A frame produced by a video decoder.
    VideoFrame(RawVideoFrame),
    /// Audio produced by an audio decoder.
    AudioData(RawAudioData),
    /// A chunk produced by an audio or video encoder.
    Chunk {
        chunk: EncodedChunk,
        /// The identifier of the configuration that the chunk was encoded with.
        config_id: u64,
        /// The codec specific configuration that a decoder of the chunk needs, if any.
        description: Option<Vec<u8>>,
        /// For audio, the sample rate and channel count of the encoded stream.
        audio_format: Option<(u32, u32)>,
    },
}

#[derive(Clone, Debug)]
pub enum CodecEvent {
    Output(CodecOutput),
    /// An input was handed to the codec, and no longer counts as queued.
    InputProcessed,
    /// The flush with the given identifier completed: every output for the inputs that were
    /// sent before it has been reported.
    FlushDone(u64),
    /// The codec failed, and will not produce any more output.
    Error(String),
}

/// Receives the events of a [`MediaCodec`]. It is called on threads owned by the backend.
pub type CodecEventSink = Box<dyn Fn(CodecEvent) + Send + Sync>;

#[derive(Debug)]
pub enum CodecError {
    /// The backend has no codecs.
    NotSupported,
    /// There are too many codecs already.
    TooManyCodecs,
    Backend(String),
}

/// An encoder or decoder. Dropping it stops all work, without reporting further output.
pub trait MediaCodec: Send {
    /// Replaces the configuration. Inputs that were sent earlier are completed with the
    /// previous configuration first.
    fn configure(&self, config_id: u64, config: CodecConfig);
    fn process(&self, input: CodecInput);
    /// Completes all inputs that were sent earlier, and then reports
    /// [`CodecEvent::FlushDone`] with `flush_id`.
    fn flush(&self, flush_id: u64);
    /// Can be upgraded for as long as the codec holds system resources, such as threads.
    /// Dropping a codec does not wait for those to be released, so that this can be the
    /// case for some time after the codec was dropped.
    fn resources(&self) -> std::sync::Weak<()> {
        std::sync::Weak::new()
    }
}
