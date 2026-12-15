/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::panic::{self, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::HandleObject;
use pixels::{Repeat, StraightAlphaImage, decode_straight_alpha};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto};
use script_bindings::trace::RootedTraceableBox;

use crate::dom::bindings::buffer_source::get_buffer_source_copy;
use crate::dom::bindings::codegen::Bindings::ImageDecoderBinding::{
    ImageBufferSource, ImageDecodeOptions, ImageDecodeResult, ImageDecoderInit, ImageDecoderMethods,
};
use crate::dom::bindings::codegen::Bindings::VideoFrameBinding::VideoPixelFormat;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::webcodecs::imagetrack::ImageTrack;
use crate::dom::webcodecs::imagetracklist::ImageTrackList;
use crate::dom::webcodecs::videoframe::{VideoFrame, VideoFrameBuffer};

/// The image MIME types that can be decoded, and the MIME type that the image decoders of
/// the `pixels` crate report for each of them.
const SUPPORTED_TYPES: &[(&str, &str)] = &[
    ("image/png", "image/png"),
    ("image/apng", "image/png"),
    ("image/jpeg", "image/jpeg"),
    ("image/gif", "image/gif"),
    ("image/webp", "image/webp"),
    ("image/bmp", "image/bmp"),
    ("image/x-icon", "image/x-icon"),
    ("image/vnd.microsoft.icon", "image/x-icon"),
];

/// <https://w3c.github.io/webcodecs/#valid-image-mime-type>
fn is_valid_image_mime_type(type_: &str) -> bool {
    // A valid image MIME type is a valid MIME type string whose type is "image".
    let essence = type_.split(';').next().unwrap_or_default().trim();
    let is_token = |token: &str| {
        !token.is_empty() &&
            token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
    };
    match essence.split_once('/') {
        Some((type_, subtype)) => type_.eq_ignore_ascii_case("image") && is_token(subtype),
        None => false,
    }
}

/// The MIME type reported by the image decoder for the supported image MIME type `type_`.
fn decoder_mime_type(type_: &str) -> Option<&'static str> {
    let essence = type_
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    SUPPORTED_TYPES
        .iter()
        .find(|(supported, _)| *supported == essence)
        .map(|(_, decoder_type)| *decoder_type)
}

type DecodeJob = Box<dyn FnOnce() + Send>;

/// The number of threads that decode the images of the `ImageDecoder`s of this process.
const DECODE_THREADS: usize = 4;

/// Hands `job` to one of the few threads that decode the images of all the `ImageDecoder`s
/// of this process: however many decoders there are, no more images than there are threads
/// are being decoded at any time, and a slow image does not keep all others waiting.
/// Returns false if there is no such thread, in which case `job` is dropped.
fn queue_decode_job(job: DecodeJob) -> bool {
    static QUEUE: OnceLock<Option<Sender<DecodeJob>>> = OnceLock::new();
    QUEUE
        .get_or_init(|| {
            let (sender, receiver) = mpsc::channel::<DecodeJob>();
            let receiver = Arc::new(Mutex::new(receiver));
            let threads = (0..DECODE_THREADS)
                .filter(|_| {
                    let receiver = receiver.clone();
                    thread::Builder::new()
                        .name("ImageDecoder".to_owned())
                        .spawn(move || {
                            loop {
                                // The lock is only held while waiting for a job.
                                let job = match receiver.lock() {
                                    Ok(receiver) => receiver.recv(),
                                    Err(_) => return,
                                };
                                match job {
                                    Ok(job) => job(),
                                    Err(_) => return,
                                }
                            }
                        })
                        .is_ok()
                })
                .count();
            (threads > 0).then_some(sender)
        })
        .as_ref()
        .is_some_and(|sender| sender.send(job).is_ok())
}

/// One decoded frame of the image.
struct DecodedFrame {
    resource: Arc<VideoFrameBuffer>,
    /// The presentation timestamp of the frame, in microseconds.
    timestamp: i64,
    /// The duration of the frame, in microseconds, for animated images.
    duration: Option<u64>,
}

/// <https://w3c.github.io/webcodecs/#imagedecoder-interface>
#[dom_struct]
pub(crate) struct ImageDecoder {
    reflector_: Reflector,
    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-type-slot>
    type_: DOMString,
    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-complete-slot>
    complete: Cell<bool>,
    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-completed-promise-slot>
    #[ignore_malloc_size_of = "Promise"]
    completed_promise: TracedPromise,
    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-imagetracklist-slot>
    tracks: Dom<ImageTrackList>,
    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-closed-slot>
    closed: Cell<bool>,
    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-pending-decode-promises-slot>
    ///
    /// Every promise is stored with the frame index that it was requested for.
    #[ignore_malloc_size_of = "Promise"]
    pending_decode_promises: DomRefCell<Vec<(TracedPromise, u32)>>,
    /// The decoded frames of the image, once the image has been decoded.
    #[no_trace]
    #[ignore_malloc_size_of = "shared with VideoFrames"]
    frames: DomRefCell<Option<Vec<DecodedFrame>>>,
}

impl ImageDecoder {
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.get()
    }

    pub(crate) fn tracks(&self) -> &ImageTrackList {
        &self.tracks
    }

    /// Decodes `data` off the script thread, and then establishes the tracks of the image.
    fn decode_image_data(&self, data: Vec<u8>) {
        let this = Trusted::new(self);
        let expected_type = decoder_mime_type(&self.type_.to_string());
        let task_source = self
            .global()
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let queued = queue_decode_job(Box::new(move || {
            // The encoded data has to be an image of the type that was given to the
            // constructor. Whatever happens while decoding, the decoder has to hear about
            // the outcome: its promises are waiting for it.
            let image = panic::catch_unwind(AssertUnwindSafe(|| decode_straight_alpha(&data)))
                .ok()
                .flatten()
                .filter(|image| Some(image.mime_type) == expected_type);
            task_source.queue(task!(image_decoder_establish_tracks: move |cx| {
                this.root().establish_tracks(cx, image);
            }));
        }));
        if !queued {
            warn!("Could not start the ImageDecoder thread");
            let this = Trusted::new(self);
            self.global()
                .task_manager()
                .dom_manipulation_task_source()
                .queue(task!(image_decoder_no_thread: move |cx| {
                    this.root().close_decoder(
                        cx,
                        Error::Operation(Some("the image can not be decoded now".to_owned())),
                    );
                }));
        }
    }

    /// <https://w3c.github.io/webcodecs/#imagedecoder-establish-tracks>
    fn establish_tracks(&self, cx: &mut JSContext, image: Option<StraightAlphaImage>) {
        // Step 1. Assert [[tracks established]] is false.
        if self.closed.get() || self.tracks.is_established() {
            return;
        }
        // Step 2. If [[encoded data]] does not contain enough data to determine the number of
        // tracks: If complete is true, queue a task to run the Close ImageDecoder algorithm
        // with an EncodingError DOMException.
        let Some(image) = image.filter(|image| !image.frames.is_empty()) else {
            self.close_decoder(
                cx,
                Error::Encoding(Some("the image data could not be decoded".to_owned())),
            );
            return;
        };

        let mut timestamp = 0i64;
        let frames: Vec<DecodedFrame> = image
            .frames
            .into_iter()
            .map(|frame| {
                let duration = frame
                    .delay
                    .map(|delay| delay.as_micros().min(u128::from(u64::MAX)) as u64);
                let decoded_frame = DecodedFrame {
                    resource: Arc::new(VideoFrameBuffer {
                        format: VideoPixelFormat::RGBA,
                        coded_width: frame.width,
                        coded_height: frame.height,
                        data: frame.rgba,
                    }),
                    timestamp,
                    duration,
                };
                timestamp = timestamp.saturating_add(duration.unwrap_or(0) as i64);
                decoded_frame
            })
            .collect();

        // Step 3. If the number of tracks is found to be 0, queue a task to run the Close
        // ImageDecoder algorithm and abort these steps. (An image that was decoded always has
        // one track.)
        // Step 4. Let newTrackList be a new list.
        // Step 5. For each image track found in [[encoded data]]: let newTrack be a new
        // ImageTrack, initialized with a reference to this ImageDecoder, whether the track is
        // animated, its frame count and its repetition count, and append it to newTrackList.
        let repetition_count = match image.repeat {
            Some(Repeat::Infinite) => f32::INFINITY,
            Some(Repeat::Finite(count)) => count.get() as f32,
            None => 0.0,
        };
        let track = ImageTrack::new(
            cx,
            &self.global(),
            self,
            image.animated,
            frames.len() as u32,
            repetition_count,
            true,
        );
        *self.frames.borrow_mut() = Some(frames);

        // Step 6. Let selectedTrackIndex be the result of running the Get Default Selected
        // Track Index algorithm with newTrackList.
        // Steps 7 to 11. Assign the tracks to the track list, mark the selected track and
        // resolve the track list's ready promise.
        self.tracks.establish(cx, &[&*track], 0);

        self.process_pending_decodes(cx);
    }

    /// <https://w3c.github.io/webcodecs/#imagedecoder-decode-complete-frame>
    fn process_pending_decodes(&self, cx: &mut JSContext) {
        if !self.tracks.is_established() {
            return;
        }
        // The promises are rooted before they leave the traced list: settling one creates
        // objects, which can trigger a collection, and nothing else may refer to the
        // promises that are still to be settled.
        let pending: Vec<(RootedPromise, u32)> = self
            .pending_decode_promises
            .borrow()
            .iter()
            .map(|(promise, frame_index)| (promise.root(cx), *frame_index))
            .collect();
        self.pending_decode_promises.borrow_mut().clear();
        for (promise, frame_index) in pending {
            // If no track is selected any more, the decode can not be satisfied.
            if self.tracks.selected_index() < 0 {
                promise.reject_error(
                    cx,
                    Error::InvalidState(Some("no image track is selected".to_owned())),
                );
                continue;
            }
            let frame = self.frames.borrow().as_ref().and_then(|frames| {
                frames
                    .get(frame_index as usize)
                    .map(|frame| (frame.resource.clone(), frame.timestamp, frame.duration))
            });
            // Step 3. If frameIndex is greater or equal to the number of frames of a complete
            // image, reject the promise with a RangeError.
            let Some((resource, timestamp, duration)) = frame else {
                promise.reject_error(
                    cx,
                    Error::Range(c"frameIndex is greater than the number of frames".to_owned()),
                );
                continue;
            };
            // Steps 7 to 10. Let output be the VideoFrame for the decoded frame, and resolve
            // the promise with an ImageDecodeResult for it.
            let image = VideoFrame::new_from_resource(
                cx,
                &self.global(),
                resource,
                timestamp,
                duration,
                None,
            );
            let result = RootedTraceableBox::new(ImageDecodeResult {
                image: Dom::from_ref(&*image),
                complete: true,
            });
            promise.resolve_native(cx, &result);
        }
    }

    /// <https://w3c.github.io/webcodecs/#imagedecoder-reset-imagedecoder>
    pub(crate) fn reset_decoder(&self, cx: &mut JSContext) {
        self.reset_with_error(cx, Error::Abort(None));
    }

    fn reset_with_error(&self, cx: &mut JSContext, error: Error) {
        // Step 1. Signal [[codec implementation]] to abort any active decoding operation.
        // Step 2. For each decodePromise in [[pending decode promises]]: reject decodePromise
        // with exception, and remove it from [[pending decode promises]].
        // Rooted before they leave the traced list, as in `process_pending_decodes`.
        let pending: Vec<RootedPromise> = self
            .pending_decode_promises
            .borrow()
            .iter()
            .map(|(promise, _)| promise.root(cx))
            .collect();
        self.pending_decode_promises.borrow_mut().clear();
        for promise in pending {
            promise.reject_error(cx, error.clone());
        }
    }

    /// <https://w3c.github.io/webcodecs/#imagedecoder-close-imagedecoder>
    fn close_decoder(&self, cx: &mut JSContext, error: Error) {
        // Step 1. Run the Reset ImageDecoder algorithm with exception.
        self.reset_with_error(cx, error.clone());
        // Step 2. Assign true to [[closed]].
        self.closed.set(true);
        // Step 3. Clear [[codec implementation]] and release associated system resources.
        self.frames.borrow_mut().take();
        // Step 4. If [[ImageTrackList]] is empty, reject [[ready promise]] with exception.
        // Otherwise, remove all entries from [[ImageTrackList]] and assign -1 to its
        // [[selected index]].
        self.tracks.close(cx, error.clone());
        // Step 5. If [[complete]] is false, resolve [[completed promise]] with exception.
        if !self.complete.get() {
            let promise = self.completed_promise.root(cx);
            if promise.is_pending() {
                promise.reject_error(cx, error);
            }
        }
    }

    /// The image data was received completely.
    fn data_complete(&self, cx: &mut JSContext, data: Vec<u8>) {
        if self.closed.get() {
            return;
        }
        // Assign true to [[complete]] and resolve [[completed promise]].
        self.complete.set(true);
        self.completed_promise.root(cx).resolve_native(cx, &());
        self.decode_image_data(data);
    }
}

impl ImageDecoderMethods<crate::DomTypeHolder> for ImageDecoder {
    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-imagedecoder>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        init: &ImageDecoderInit,
    ) -> Fallible<DomRoot<Self>> {
        // Step 1. If init is not valid ImageDecoderInit, throw a TypeError.
        // <https://w3c.github.io/webcodecs/#valid-imagedecoderinit>
        if !is_valid_image_mime_type(&init.type_.to_string()) {
            return Err(Error::Type(
                c"type is not a valid image MIME type".to_owned(),
            ));
        }
        match &init.data {
            ImageBufferSource::ReadableStream(stream) => {
                if stream.is_disturbed() || stream.is_locked() {
                    return Err(Error::Type(
                        c"data must not be a disturbed or locked stream".to_owned(),
                    ));
                }
            },
            ImageBufferSource::ArrayBufferView(_) | ImageBufferSource::ArrayBuffer(_) => {},
        }
        if init.desiredWidth.is_some() != init.desiredHeight.is_some() {
            return Err(Error::Type(
                c"desiredWidth and desiredHeight must be given together".to_owned(),
            ));
        }
        let buffer = match &init.data {
            ImageBufferSource::ArrayBufferView(view) => Some(get_buffer_source_copy(view.into())),
            ImageBufferSource::ArrayBuffer(buffer) => Some(get_buffer_source_copy(buffer.into())),
            ImageBufferSource::ReadableStream(_) => None,
        };
        if buffer.as_ref().is_some_and(|buffer| buffer.is_empty()) {
            return Err(Error::Type(
                c"data must not be empty or detached".to_owned(),
            ));
        }

        // Steps 5 to 12. Create the ImageDecoder and initialize its internal slots.
        let tracks = ImageTrackList::new(cx, global);
        // The promise stays rooted until the decoder that refers to it has its reflector,
        // which is created by an allocation that can trigger a collection.
        let completed_promise = Promise::new(cx, global);
        let decoder = reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                type_: init.type_.clone(),
                complete: Cell::new(false),
                completed_promise: completed_promise.to_traced(),
                tracks: Dom::from_ref(&*tracks),
                closed: Cell::new(false),
                pending_decode_promises: DomRefCell::new(Vec::new()),
                frames: DomRefCell::new(None),
            }),
            global,
            proto,
        );

        // <https://w3c.github.io/webcodecs/#imagedecoder-configure-imagedecoder>
        // Step 1. If init.type is not supported, run the Close ImageDecoder algorithm with a
        // NotSupportedError DOMException.
        if decoder_mime_type(&init.type_.to_string()).is_none() {
            let this = Trusted::new(&*decoder);
            global.task_manager().dom_manipulation_task_source().queue(
                task!(image_decoder_unsupported_type: move |cx| {
                    this.root().close_decoder(
                        cx,
                        Error::NotSupported(Some("the image type is not supported".to_owned())),
                    );
                }),
            );
            return Ok(decoder);
        }

        match (&init.data, buffer) {
            // Step 14. If init.data is a BufferSource: assign a copy of init.data to
            // [[encoded data]], assign true to [[complete]], resolve [[completed promise]]
            // and decode the track metadata.
            (_, Some(buffer)) => decoder.data_complete(cx, buffer),
            // Step 13. If init.data is of type ReadableStream: read the whole stream, as
            // described by the Fetch Stream Data Loop algorithm.
            (ImageBufferSource::ReadableStream(stream), None) => {
                let reader = stream.acquire_default_reader(cx)?;
                let success_decoder = Trusted::new(&*decoder);
                let failure_decoder = Trusted::new(&*decoder);
                reader.read_all_bytes(
                    cx,
                    Rc::new(move |cx, bytes| {
                        let decoder = success_decoder.root();
                        if bytes.is_empty() {
                            decoder.close_decoder(
                                cx,
                                Error::Encoding(Some("the image stream is empty".to_owned())),
                            );
                        } else {
                            decoder.data_complete(cx, bytes);
                        }
                    }),
                    Rc::new(move |cx, _| {
                        // If the stream errors, run the Close ImageDecoder algorithm with a
                        // NotReadableError DOMException.
                        failure_decoder.root().close_decoder(
                            cx,
                            Error::NotReadable(Some("the image stream errored".to_owned())),
                        );
                    }),
                );
            },
            _ => unreachable!("BufferSource data is always copied"),
        }

        Ok(decoder)
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-type>
    fn Type(&self) -> DOMString {
        self.type_.clone()
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-complete>
    fn Complete(&self) -> bool {
        self.complete.get()
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-completed>
    fn Completed(&self, cx: &mut JSContext) -> RootedPromise {
        self.completed_promise.root(cx)
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-tracks>
    fn Tracks(&self) -> DomRoot<ImageTrackList> {
        DomRoot::from_ref(&*self.tracks)
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-decode>
    fn Decode(&self, cx: &mut CurrentRealm, options: &ImageDecodeOptions) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        // Step 1. If [[closed]] is true, return a Promise rejected with an InvalidStateError
        // DOMException.
        if self.closed.get() {
            promise.reject_error(
                cx,
                Error::InvalidState(Some("ImageDecoder is closed".to_owned())),
            );
            return promise;
        }
        // Step 2. If [[ImageTrackList]]'s [[selected index]] is '-1', return a Promise
        // rejected with an InvalidStateError DOMException. Until the tracks are established
        // there is nothing to select, and the decode waits for the track metadata instead.
        if self.tracks.is_established() && self.tracks.selected_index() < 0 {
            promise.reject_error(
                cx,
                Error::InvalidState(Some("no image track is selected".to_owned())),
            );
            return promise;
        }
        // Step 3. If options is undefined, assign a new ImageDecodeOptions to options.
        // Step 4. Let promise be a new Promise.
        // Step 5. Append promise to [[pending decode promises]].
        self.pending_decode_promises
            .borrow_mut()
            .push((promise.to_traced(), options.frameIndex));
        // Step 6. Queue a control message to decode the image with options, and promise.
        self.process_pending_decodes(cx);
        // Step 8. Return promise.
        promise
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-reset>
    fn Reset(&self, cx: &mut JSContext) {
        // Run the Reset ImageDecoder algorithm with an AbortError DOMException.
        self.reset_decoder(cx);
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-close>
    fn Close(&self, cx: &mut JSContext) {
        // Run the Close ImageDecoder algorithm with an AbortError DOMException.
        if !self.closed.get() {
            self.close_decoder(cx, Error::Abort(None));
        }
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagedecoder-istypesupported>
    fn IsTypeSupported(
        cx: &mut CurrentRealm,
        _global: &GlobalScope,
        type_: DOMString,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let type_ = type_.to_string();
        // Step 1. If type is not a valid image MIME type, return a Promise rejected with
        // TypeError.
        if !is_valid_image_mime_type(&type_) {
            promise.reject_error(
                cx,
                Error::Type(c"type is not a valid image MIME type".to_owned()),
            );
            return promise;
        }
        // Steps 2 to 4. Resolve the promise with whether the User Agent can decode type.
        promise.resolve_native(cx, &decoder_mime_type(&type_).is_some());
        promise
    }
}
