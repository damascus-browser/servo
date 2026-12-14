/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A video media stream fed with raw frames by the engine (for example the frames
//! of a canvas, see `HTMLCanvasElement.captureStream()`), backed by a live `appsrc`.

use std::sync::{Arc, Mutex};

use gstreamer::prelude::*;
use gstreamer_app::{AppSrc, AppSrcCallbacks};
use servo_media_streams::recorder::{VideoFrame, VideoFrameInput, VideoFramePixelFormat};
use servo_media_streams::registry::MediaStreamId;

use crate::media_stream::GStreamerMediaStream;

#[derive(Default)]
struct FrameState {
    /// The geometry and pixel format the caps of the source currently describe.
    current_format: Option<(u32, u32, VideoFramePixelFormat)>,
    /// The most recently pushed frame.
    last_frame: Option<gstreamer::Buffer>,
    /// Whether the consumer currently attached to the stream has been given a frame.
    /// It is reset each time the source (re)starts streaming.
    primed: bool,
}

pub struct GStreamerVideoFrameInput {
    appsrc: AppSrc,
    state: Arc<Mutex<FrameState>>,
}

impl GStreamerVideoFrameInput {
    /// Creates the source and registers a video media stream reading from it.
    pub fn create() -> Result<(Self, MediaStreamId), glib::BoolError> {
        let element = gstreamer::ElementFactory::make("appsrc")
            .property("is-live", true)
            .property("do-timestamp", true)
            .build()?;
        let appsrc = element
            .clone()
            .dynamic_cast::<AppSrc>()
            .map_err(|_| glib::bool_error!("appsrc is not an AppSrc"))?;
        appsrc.set_format(gstreamer::Format::Time);
        // Never accumulate frames if the consumer is slower than the producer.
        appsrc.set_max_bytes(0);
        if element.find_property("max-buffers").is_some() &&
            element.find_property("leaky-type").is_some()
        {
            element.set_property("max-buffers", 4u64);
            element.set_property_from_str("leaky-type", "downstream");
        }

        let state = Arc::new(Mutex::new(FrameState::default()));

        // Each time the source starts streaming for a new consumer it sends a
        // stream-start event before asking for data. Use it to remember that this
        // consumer has not been given the current content of the source yet.
        if let Some(pad) = appsrc.static_pad("src") {
            let state = state.clone();
            pad.add_probe(gstreamer::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                if let Some(gstreamer::PadProbeData::Event(ref event)) = info.data {
                    if event.type_() == gstreamer::EventType::StreamStart {
                        state.lock().unwrap().primed = false;
                    }
                }
                gstreamer::PadProbeReturn::Ok
            });
        }

        let state_for_callback = state.clone();
        appsrc.set_callbacks(
            AppSrcCallbacks::builder()
                .need_data(move |appsrc, _| {
                    // A consumer that attaches while the source is idle (for example a
                    // canvas which is not being redrawn) gets the latest frame.
                    let frame = {
                        let mut state = state_for_callback.lock().unwrap();
                        if state.primed {
                            return;
                        }
                        state.primed = true;
                        state.last_frame.clone()
                    };
                    if let Some(frame) = frame {
                        let _ = appsrc.push_buffer(frame);
                    }
                })
                .build(),
        );

        let id = GStreamerMediaStream::create_video_from(element);
        Ok((Self { appsrc, state }, id))
    }
}

impl VideoFrameInput for GStreamerVideoFrameInput {
    fn has_consumer(&self) -> bool {
        self.appsrc.current_state() >= gstreamer::State::Paused
    }

    fn push_frame(&self, frame: VideoFrame) {
        let expected_len = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|pixels| pixels.checked_mul(4));
        if frame.width == 0 || frame.height == 0 || expected_len != Some(frame.data.len()) {
            return;
        }

        let format = (frame.width, frame.height, frame.format);
        let buffer = gstreamer::Buffer::from_slice(frame.data);
        let needs_caps = {
            let mut state = self.state.lock().unwrap();
            let needs_caps = state.current_format != Some(format);
            state.current_format = Some(format);
            state.last_frame = Some(buffer.clone());
            needs_caps
        };
        if needs_caps {
            let video_format = match frame.format {
                VideoFramePixelFormat::Rgbx => "RGBx",
                VideoFramePixelFormat::Bgrx => "BGRx",
            };
            let caps = gstreamer::Caps::builder("video/x-raw")
                .field("format", video_format)
                .field("width", frame.width as i32)
                .field("height", frame.height as i32)
                .field("framerate", gstreamer::Fraction::new(0, 1))
                .field("pixel-aspect-ratio", gstreamer::Fraction::new(1, 1))
                .build();
            self.appsrc.set_caps(Some(&caps));
        }

        // Without a consumer the frame is only retained as `last_frame`: a source which
        // has never been started would queue it, and deliver a stale frame to its first
        // consumer.
        if self.has_consumer() && self.appsrc.push_buffer(buffer).is_ok() {
            self.state.lock().unwrap().primed = true;
        }
    }
}
