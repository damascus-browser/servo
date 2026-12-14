/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object;
use servo_media::streams::MediaStreamType;
use servo_media::streams::registry::MediaStreamId;

use crate::dom::bindings::codegen::Bindings::MediaStreamTrackBinding::{
    MediaStreamTrackMethods, MediaStreamTrackState,
};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::htmlcanvaselement::{CanvasCaptureSource, HTMLCanvasElement};
use crate::dom::media::mediarecorder::MediaRecorder;

#[dom_struct]
pub(crate) struct MediaStreamTrack {
    eventtarget: EventTarget,
    #[no_trace]
    id: MediaStreamId,
    #[no_trace]
    ty: MediaStreamType,
    /// The canvas whose content this track captures, if it was created by
    /// [`HTMLCanvasElement::CaptureStream`].
    canvas: MutNullableDom<HTMLCanvasElement>,
    /// The source feeding the content of `canvas` to the media backend. It is shared
    /// with the clones of this track and released when the last of them is stopped
    /// or collected.
    #[no_trace]
    #[ignore_malloc_size_of = "Rc"]
    canvas_source: DomRefCell<Option<Rc<CanvasCaptureSource>>>,
    /// Whether the track has ended, see
    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-readystate>.
    ended: Cell<bool>,
    /// The [`MediaRecorder`]s which are currently recording this track. They have to
    /// be told when the track ends.
    active_recorders: DomRefCell<Vec<Dom<MediaRecorder>>>,
}

impl MediaStreamTrack {
    pub(crate) fn new_inherited(id: MediaStreamId, ty: MediaStreamType) -> MediaStreamTrack {
        MediaStreamTrack {
            eventtarget: EventTarget::new_inherited(),
            id,
            ty,
            canvas: Default::default(),
            canvas_source: DomRefCell::new(None),
            ended: Cell::new(false),
            active_recorders: DomRefCell::new(vec![]),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
        id: MediaStreamId,
        ty: MediaStreamType,
    ) -> DomRoot<MediaStreamTrack> {
        reflect_dom_object(
            cx,
            Box::new(MediaStreamTrack::new_inherited(id, ty)),
            global,
        )
    }

    pub(crate) fn id(&self) -> MediaStreamId {
        self.id
    }

    pub(crate) fn ty(&self) -> MediaStreamType {
        self.ty
    }

    /// Whether the `readyState` of this track is `ended`.
    pub(crate) fn is_ended(&self) -> bool {
        self.ended.get()
    }

    pub(crate) fn register_recorder(&self, recorder: &MediaRecorder) {
        self.active_recorders
            .borrow_mut()
            .push(Dom::from_ref(recorder));
    }

    pub(crate) fn unregister_recorder(&self, recorder: &MediaRecorder) {
        self.active_recorders
            .borrow_mut()
            .retain(|other| *other != recorder);
    }

    pub(crate) fn set_canvas_source(
        &self,
        canvas: &HTMLCanvasElement,
        source: Rc<CanvasCaptureSource>,
    ) {
        self.canvas.set(Some(canvas));
        *self.canvas_source.borrow_mut() = Some(source);
    }

    /// Ask the source of this track for a frame showing its current content, so that
    /// a consumer about to attach to the track does not start with a stale frame.
    pub(crate) fn request_frame(&self) {
        if let Some(canvas) = self.canvas.get() {
            canvas.capture_frame_for_streams(true);
        }
    }
}

impl MediaStreamTrackMethods<crate::DomTypeHolder> for MediaStreamTrack {
    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-kind>
    fn Kind(&self) -> DOMString {
        match self.ty {
            MediaStreamType::Video => DOMString::from_static("video"),
            MediaStreamType::Audio => DOMString::from_static("audio"),
        }
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-id>
    fn Id(&self) -> DOMString {
        self.id.id().to_string().into()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-readystate>
    fn ReadyState(&self) -> MediaStreamTrackState {
        if self.ended.get() {
            MediaStreamTrackState::Ended
        } else {
            MediaStreamTrackState::Live
        }
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-clone>
    fn Clone(&self, cx: &mut js::context::JSContext) -> DomRoot<MediaStreamTrack> {
        let track = MediaStreamTrack::new(cx, &self.global(), self.id, self.ty);
        track.canvas.set(self.canvas.get().as_deref());
        *track.canvas_source.borrow_mut() = self.canvas_source.borrow().clone();
        // "set trackClone's [[ReadyState]] to track's [[ReadyState]] value"
        track.ended.set(self.ended.get());
        track
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-stop>
    fn Stop(&self) {
        // Step 2. If track's [[ReadyState]] is "ended", then abort these steps.
        if self.ended.get() {
            return;
        }
        // Step 4. Set track's [[ReadyState]] to "ended". No `ended` event is fired
        // when a track is ended by stop().
        self.ended.set(true);
        // Step 3. Notify track's source that track is ended. A source with no live
        // track left is stopped: the canvas is not captured anymore and the media
        // backend stream is released.
        self.canvas.set(None);
        self.canvas_source.borrow_mut().take();
        // <https://w3c.github.io/mediacapture-record/#dom-mediarecorder-start>
        // An ended track produces nothing more for the recordings it is part of, and
        // "If all recorded tracks become ended, then stop gathering data [...]"
        let recorders: Vec<DomRoot<MediaRecorder>> = self
            .active_recorders
            .borrow()
            .iter()
            .map(|recorder| DomRoot::from_ref(&**recorder))
            .collect();
        for recorder in recorders {
            recorder.recorded_track_ended(self);
        }
    }
}
