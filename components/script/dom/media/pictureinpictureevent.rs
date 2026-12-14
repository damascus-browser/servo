/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::PictureInPictureEventBinding::{
    PictureInPictureEventInit, PictureInPictureEventMethods,
};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::globalscope::GlobalScope;
use crate::dom::media::pictureinpicturewindow::PictureInPictureWindow;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct PictureInPictureEvent {
    event: Event,
    picture_in_picture_window: Dom<PictureInPictureWindow>,
}

impl PictureInPictureEvent {
    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        picture_in_picture_window: &PictureInPictureWindow,
    ) -> DomRoot<Self> {
        let ev = reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                event: Event::new_inherited(),
                picture_in_picture_window: Dom::from_ref(picture_in_picture_window),
            }),
            global,
            proto,
        );
        ev.upcast::<Event>().init_event(type_, bubbles, cancelable);
        ev
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        picture_in_picture_window: &PictureInPictureWindow,
    ) -> DomRoot<Self> {
        Self::new_with_proto(
            cx,
            global,
            None,
            type_,
            bubbles,
            cancelable,
            picture_in_picture_window,
        )
    }
}

impl PictureInPictureEventMethods<crate::DomTypeHolder> for PictureInPictureEvent {
    /// <https://w3c.github.io/picture-in-picture/#dom-pictureinpictureevent-pictureinpictureevent>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &PictureInPictureEventInit,
    ) -> DomRoot<Self> {
        Self::new_with_proto(
            cx,
            window.as_global_scope(),
            proto,
            Atom::from(type_),
            init.parent.bubbles,
            init.parent.cancelable,
            &init.pictureInPictureWindow,
        )
    }

    /// <https://w3c.github.io/picture-in-picture/#dom-pictureinpictureevent-pictureinpicturewindow>
    fn PictureInPictureWindow(&self) -> DomRoot<PictureInPictureWindow> {
        DomRoot::from_ref(&*self.picture_in_picture_window)
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
