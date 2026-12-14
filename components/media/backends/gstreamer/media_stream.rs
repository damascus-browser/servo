/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::any::Any;
use std::sync::{Arc, LazyLock, Mutex};

use glib::BoolError;
use gstreamer;
use gstreamer::prelude::*;
use malloc_size_of_derive::MallocSizeOf;
use servo_media_streams::registry::{
    MediaStreamId, get_stream, register_stream, unregister_stream,
};
use servo_media_streams::{MediaOutput, MediaSocket, MediaStream, MediaStreamType};

use super::BACKEND_BASE_TIME;

pub static RTP_CAPS_OPUS: LazyLock<gstreamer::Caps> = LazyLock::new(|| {
    gstreamer::Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("encoding-name", "OPUS")
        .build()
});

pub static RTP_CAPS_VP8: LazyLock<gstreamer::Caps> = LazyLock::new(|| {
    gstreamer::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("encoding-name", "VP8")
        .build()
});

pub struct GStreamerMediaStream {
    id: Option<MediaStreamId>,
    type_: MediaStreamType,
    elements: Vec<gstreamer::Element>,
    pipeline: Option<gstreamer::Pipeline>,
    /// Whether `pipeline` was created by [`GStreamerMediaStream::pipeline_or_new`] for
    /// this stream alone, as opposed to being the pipeline of a consumer.
    owns_pipeline: bool,
    /// Called each time a new consumer has been linked to the stream.
    consumer_attached: Option<Box<dyn Fn() + Send>>,
}

impl MediaStream for GStreamerMediaStream {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_mut_any(&mut self) -> &mut dyn Any {
        self
    }

    fn set_id(&mut self, id: MediaStreamId) {
        self.id = Some(id);
    }

    fn ty(&self) -> MediaStreamType {
        self.type_
    }
}

impl GStreamerMediaStream {
    pub fn new(type_: MediaStreamType, elements: Vec<gstreamer::Element>) -> Self {
        Self {
            id: None,
            type_,
            elements,
            pipeline: None,
            owns_pipeline: false,
            consumer_attached: None,
        }
    }

    pub fn caps(&self) -> &gstreamer::Caps {
        match self.type_ {
            MediaStreamType::Audio => &RTP_CAPS_OPUS,
            MediaStreamType::Video => &RTP_CAPS_VP8,
        }
    }

    pub fn caps_with_payload(&self, payload: i32) -> gstreamer::Caps {
        match self.type_ {
            MediaStreamType::Audio => gstreamer::Caps::builder("application/x-rtp")
                .field("media", "audio")
                .field("encoding-name", "OPUS")
                .field("payload", payload)
                .build(),
            MediaStreamType::Video => gstreamer::Caps::builder("application/x-rtp")
                .field("media", "video")
                .field("encoding-name", "VP8")
                .field("payload", payload)
                .build(),
        }
    }

    pub fn src_element(&self) -> gstreamer::Element {
        self.elements.last().unwrap().clone()
    }

    /// Moves the elements of this stream into `pipeline`. This fails if the stream
    /// already lives in a pipeline: its elements can only be in one at a time.
    pub fn attach_to_pipeline(&mut self, pipeline: &gstreamer::Pipeline) -> Result<(), BoolError> {
        if self.pipeline.is_some() {
            return Err(glib::bool_error!(
                "The media stream is already in use by another consumer"
            ));
        }
        let elements: Vec<_> = self.elements.iter().collect();
        pipeline.add_many(&elements[..])?;
        gstreamer::Element::link_many(&elements[..])?;
        for element in elements {
            element.sync_state_with_parent()?;
        }
        self.pipeline = Some(pipeline.clone());
        Ok(())
    }

    /// Whether this stream is currently owned by a consumer pipeline.
    pub fn has_pipeline(&self) -> bool {
        self.pipeline.is_some()
    }

    /// Releases this stream from the pipeline it was attached to with
    /// [`Self::attach_to_pipeline`], so that a later consumer can attach it again.
    /// The elements of the stream are shut down and unlinked from the consumer.
    pub fn detach_from_pipeline(&mut self) {
        let Some(pipeline) = self.pipeline.take() else {
            return;
        };
        if std::mem::take(&mut self.owns_pipeline) {
            // The pipeline was created for this stream alone: stop it, and with it
            // whatever a former consumer left behind in it.
            let _ = pipeline.set_state(gstreamer::State::Null);
        }
        for element in self.elements.iter().rev() {
            let _ = element.set_state(gstreamer::State::Null);
        }
        for element in &self.elements {
            let _ = pipeline.remove(element);
        }
        // Removing an element from a bin unlinks all of its pads, which is what
        // `attach_to_pipeline` expects: it links the elements of the stream again.
    }

    /// Shuts the stream down if it runs in a pipeline of its own which no consumer is
    /// linked to anymore, so that an idle stream does not keep its source running.
    pub fn release_pipeline_if_unused(&mut self) {
        if !self.owns_pipeline {
            return;
        }
        let in_use = self
            .src_element()
            .src_pads()
            .iter()
            .any(|pad| pad.is_linked());
        if !in_use {
            self.detach_from_pipeline();
        }
    }

    /// Registers a callback run each time a new consumer has been linked to the stream
    /// (see [`Self::notify_consumer_attached`]).
    pub fn set_consumer_attached_callback(&mut self, callback: Box<dyn Fn() + Send>) {
        self.consumer_attached = Some(callback);
    }

    /// To be called by a consumer which linked itself to a stream that may already be
    /// running, so that sources which only produce data when their content changes can
    /// provide their current content to it.
    pub fn notify_consumer_attached(&self) {
        if let Some(ref callback) = self.consumer_attached {
            callback();
        }
    }

    pub fn pipeline_or_new(&mut self) -> gstreamer::Pipeline {
        match self.pipeline {
            Some(ref pipeline) => pipeline.clone(),
            _ => {
                let pipeline =
                    gstreamer::Pipeline::with_name("gstreamermediastream fresh pipeline");
                let clock = gstreamer::SystemClock::obtain();
                pipeline.set_start_time(gstreamer::ClockTime::NONE);
                pipeline.set_base_time(*BACKEND_BASE_TIME);
                pipeline.use_clock(Some(&clock));
                match self.attach_to_pipeline(&pipeline) {
                    Ok(()) => self.owns_pipeline = true,
                    Err(error) => log::warn!("Could not start a media stream: {error}"),
                }
                pipeline
            },
        }
    }

    /// The last element of a stream: each consumer links to a pad of its own, so that
    /// a stream can feed several consumers (a player, a recorder, ...) at once.
    fn consumer_tee() -> gstreamer::Element {
        gstreamer::ElementFactory::make("tee")
            .property("allow-not-linked", true)
            .build()
            .unwrap()
    }

    pub fn create_video() -> MediaStreamId {
        let videotestsrc = gstreamer::ElementFactory::make("videotestsrc")
            .property_from_str("pattern", "ball")
            .property("is-live", true)
            .build()
            .unwrap();
        Self::create_video_from(videotestsrc)
    }

    /// Attaches encoding adapters to the stream, returning the source element when successful.
    pub fn encoded(&mut self) -> Result<gstreamer::Element, BoolError> {
        let pipeline = self
            .pipeline
            .as_ref()
            .expect("GStreamerMediaStream::encoded() should not be called without a pipeline");
        let src = self.src_element();

        let capsfilter = gstreamer::ElementFactory::make("capsfilter")
            .property("caps", self.caps())
            .build()?;
        match self.type_ {
            MediaStreamType::Video => {
                let vp8enc = gstreamer::ElementFactory::make("vp8enc")
                    .property("deadline", 1i64)
                    .property_from_str("error-resilient", "default")
                    .property("cpu-used", -16i32)
                    .property("lag-in-frames", 0i32)
                    .build()?;

                let rtpvp8pay = gstreamer::ElementFactory::make("rtpvp8pay")
                    .property_from_str("picture-id-mode", "15-bit")
                    .property("mtu", 1200u32)
                    .build()?;
                let queue2 = gstreamer::ElementFactory::make("queue").build()?;

                pipeline.add_many([&vp8enc, &rtpvp8pay, &queue2, &capsfilter])?;
                gstreamer::Element::link_many([&vp8enc, &rtpvp8pay, &queue2, &capsfilter])?;
                // The stream may already be running for another consumer: the adapters
                // have to be in the state of the pipeline before they are linked to it,
                // because a buffer pushed into a pad which is not active yet would stop
                // the stream for everybody.
                capsfilter.sync_state_with_parent()?;
                queue2.sync_state_with_parent()?;
                rtpvp8pay.sync_state_with_parent()?;
                vp8enc.sync_state_with_parent()?;
                src.link(&vp8enc)?;
                Ok(capsfilter)
            },
            MediaStreamType::Audio => {
                let opusenc = gstreamer::ElementFactory::make("opusenc").build()?;
                let rtpopuspay = gstreamer::ElementFactory::make("rtpopuspay")
                    .property("mtu", 1200u32)
                    .build()?;
                let queue3 = gstreamer::ElementFactory::make("queue").build()?;
                pipeline.add_many([&opusenc, &rtpopuspay, &queue3, &capsfilter])?;
                gstreamer::Element::link_many([&opusenc, &rtpopuspay, &queue3, &capsfilter])?;
                // See the video case above.
                capsfilter.sync_state_with_parent()?;
                queue3.sync_state_with_parent()?;
                rtpopuspay.sync_state_with_parent()?;
                opusenc.sync_state_with_parent()?;
                src.link(&opusenc)?;
                Ok(capsfilter)
            },
        }
    }

    pub fn create_video_from(source: gstreamer::Element) -> MediaStreamId {
        let videoconvert = gstreamer::ElementFactory::make("videoconvert")
            .build()
            .unwrap();
        let queue = gstreamer::ElementFactory::make("queue").build().unwrap();

        register_stream(Arc::new(Mutex::new(GStreamerMediaStream::new(
            MediaStreamType::Video,
            vec![source, videoconvert, queue, Self::consumer_tee()],
        ))))
    }

    pub fn create_audio() -> MediaStreamId {
        let audiotestsrc = gstreamer::ElementFactory::make("audiotestsrc")
            .property_from_str("wave", "sine")
            .property("is-live", true)
            .build()
            .unwrap();

        Self::create_audio_from(audiotestsrc)
    }

    pub fn create_audio_from(source: gstreamer::Element) -> MediaStreamId {
        let queue = gstreamer::ElementFactory::make("queue").build().unwrap();
        let audioconvert = gstreamer::ElementFactory::make("audioconvert")
            .build()
            .unwrap();
        let audioresample = gstreamer::ElementFactory::make("audioresample")
            .build()
            .unwrap();
        let queue2 = gstreamer::ElementFactory::make("queue").build().unwrap();

        register_stream(Arc::new(Mutex::new(GStreamerMediaStream::new(
            MediaStreamType::Audio,
            vec![source, queue, audioconvert, audioresample, queue2, Self::consumer_tee()],
        ))))
    }

    pub fn create_proxy(ty: MediaStreamType) -> (MediaStreamId, GstreamerMediaSocket) {
        let proxy_sink = gstreamer::ElementFactory::make("proxysink")
            .build()
            .unwrap();
        let proxy_src = gstreamer::ElementFactory::make("proxysrc")
            .property("proxysink", &proxy_sink)
            .build()
            .unwrap();
        let stream = match ty {
            MediaStreamType::Audio => Self::create_audio_from(proxy_src),
            MediaStreamType::Video => Self::create_video_from(proxy_src),
        };

        (stream, GstreamerMediaSocket { proxy_sink })
    }
}

impl Drop for GStreamerMediaStream {
    fn drop(&mut self) {
        if let Some(ref id) = self.id {
            unregister_stream(id);
        }
    }
}

#[derive(Default)]
pub struct MediaSink {
    streams: Vec<Arc<Mutex<dyn MediaStream>>>,
}

impl MediaOutput for MediaSink {
    fn add_stream(&mut self, stream: &MediaStreamId) {
        // The source of the stream may be gone (for example a stopped track).
        let Some(stream) = get_stream(stream) else {
            log::warn!("Cannot output a media stream which has no source");
            return;
        };
        let result = (|| -> Result<(), BoolError> {
            let mut stream = stream.lock().unwrap_or_else(|error| error.into_inner());
            let stream = stream
                .as_mut_any()
                .downcast_mut::<GStreamerMediaStream>()
                .ok_or_else(|| glib::bool_error!("Not a GStreamer media stream"))?;
            let pipeline = stream.pipeline_or_new();
            let last_element = stream.src_element();
            let sink = match stream.type_ {
                MediaStreamType::Audio => "autoaudiosink",
                MediaStreamType::Video => "autovideosink",
            };
            let sink = gstreamer::ElementFactory::make(sink).build()?;
            pipeline.add(&sink)?;
            // The sink is brought up before it is linked: the stream may be running.
            sink.sync_state_with_parent()?;
            last_element.link(&sink)?;
            pipeline
                .set_state(gstreamer::State::Playing)
                .map_err(|_| glib::bool_error!("Could not start the media stream"))?;
            Ok(())
        })();
        match result {
            Ok(()) => self.streams.push(stream),
            Err(error) => log::warn!("Could not output a media stream: {error}"),
        }
    }
}

#[derive(MallocSizeOf)]
pub struct GstreamerMediaSocket {
    #[ignore_malloc_size_of = "External Type"]
    proxy_sink: gstreamer::Element,
}

impl GstreamerMediaSocket {
    pub fn proxy_sink(&self) -> &gstreamer::Element {
        &self.proxy_sink
    }
}

impl MediaSocket for GstreamerMediaSocket {
    fn as_any(&self) -> &dyn Any {
        self
    }
}
