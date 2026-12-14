/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A video media stream fed with raw frames by the engine (for example the frames
//! of a canvas, see `HTMLCanvasElement.captureStream()`), backed by a live `appsrc`.

use std::sync::{Arc, Mutex};

use gstreamer::prelude::*;
use gstreamer_app::{AppSrc, AppSrcCallbacks};
use servo_media_streams::recorder::{VideoFrame, VideoFrameInput, VideoFramePixelFormat};
use servo_media_streams::registry::{MediaStreamId, get_stream, unregister_stream};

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
    id: MediaStreamId,
}

fn lock_state(state: &Mutex<FrameState>) -> std::sync::MutexGuard<'_, FrameState> {
    state.lock().unwrap_or_else(|error| error.into_inner())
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
                        lock_state(&state).primed = false;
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
                        let mut state = lock_state(&state_for_callback);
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

        // A consumer which links itself to the stream while it is already running for
        // another one is given the current content of the source as well.
        if let Some(stream) = get_stream(&id) {
            let mut stream = stream.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(stream) = stream.as_mut_any().downcast_mut::<GStreamerMediaStream>() {
                let state = state.clone();
                let appsrc = appsrc.clone();
                stream.set_consumer_attached_callback(Box::new(move || {
                    if appsrc.current_state() < gstreamer::State::Paused {
                        // The source is about to start and asks for the frame itself.
                        return;
                    }
                    let frame = lock_state(&state).last_frame.clone();
                    if let Some(frame) = frame {
                        let _ = appsrc.push_buffer(frame);
                    }
                }));
            }
        }
        Ok((Self { appsrc, state, id }, id))
    }
}

impl Drop for GStreamerVideoFrameInput {
    /// The producer is gone (the track capturing it was stopped or collected): release
    /// the stream so that neither it nor the last frame outlive their source.
    fn drop(&mut self) {
        if let Some(stream) = get_stream(&self.id) {
            let mut stream = stream.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(stream) = stream.as_mut_any().downcast_mut::<GStreamerMediaStream>() {
                stream.release_pipeline_if_unused();
            }
        }
        // Consumers which are still linked to the stream keep it alive until they are
        // done; without any, this drops the stream and its elements.
        unregister_stream(&self.id);
        let mut state = lock_state(&self.state);
        state.last_frame = None;
        state.current_format = None;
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
            let mut state = lock_state(&self.state);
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
            lock_state(&self.state).primed = true;
        }
    }
}
