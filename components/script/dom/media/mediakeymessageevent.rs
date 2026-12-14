/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ptr;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::JSObject;
use js::rust::HandleObject;
use js::typedarray::{ArrayBufferU8, HeapArrayBuffer};
use script_bindings::reflector::reflect_dom_object_with_proto;
use stylo_atoms::Atom;

use crate::dom::bindings::buffer_source::create_buffer_source;
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::MediaKeyMessageEventBinding::{
    MediaKeyMessageEventInit, MediaKeyMessageEventMethods, MediaKeyMessageType,
};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::trace::RootedTraceableBox;
use crate::dom::event::Event;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct MediaKeyMessageEvent {
    event: Event,
    message_type: MediaKeyMessageType,
    message: Vec<u8>,
}

impl MediaKeyMessageEvent {
    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        message_type: MediaKeyMessageType,
        message: Vec<u8>,
    ) -> DomRoot<Self> {
        let ev = reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                event: Event::new_inherited(),
                message_type,
                message,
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
        message_type: MediaKeyMessageType,
        message: Vec<u8>,
    ) -> DomRoot<Self> {
        Self::new_with_proto(
            cx,
            global,
            None,
            type_,
            bubbles,
            cancelable,
            message_type,
            message,
        )
    }
}

impl MediaKeyMessageEventMethods<crate::DomTypeHolder> for MediaKeyMessageEvent {
    /// <https://w3c.github.io/encrypted-media/#dom-mediakeymessageevent-mediakeymessageevent>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &MediaKeyMessageEventInit,
    ) -> DomRoot<Self> {
        let message = init.message.to_vec().unwrap_or_default();
        Self::new_with_proto(
            cx,
            window.as_global_scope(),
            proto,
            Atom::from(type_),
            init.parent.bubbles,
            init.parent.cancelable,
            init.messageType,
            message,
        )
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeymessageevent-messagetype>
    fn MessageType(&self) -> MediaKeyMessageType {
        self.message_type
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeymessageevent-message>
    fn Message(&self, cx: &mut JSContext) -> RootedTraceableBox<HeapArrayBuffer> {
        rooted!(&in(cx) let mut array_buffer = ptr::null_mut::<JSObject>());
        create_buffer_source::<ArrayBufferU8>(cx, &self.message, array_buffer.handle_mut())
            .expect("failed to allocate MediaKeyMessageEvent ArrayBuffer")
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
