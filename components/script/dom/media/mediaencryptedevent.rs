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
use crate::dom::bindings::codegen::Bindings::MediaEncryptedEventBinding::{
    MediaEncryptedEventInit, MediaEncryptedEventMethods,
};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::trace::RootedTraceableBox;
use crate::dom::event::Event;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct MediaEncryptedEvent {
    event: Event,
    init_data_type: DOMString,
    init_data: Option<Vec<u8>>,
}

impl MediaEncryptedEvent {
    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        init_data_type: DOMString,
        init_data: Option<Vec<u8>>,
    ) -> DomRoot<Self> {
        let ev = reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                event: Event::new_inherited(),
                init_data_type,
                init_data,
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
        init_data_type: DOMString,
        init_data: Option<Vec<u8>>,
    ) -> DomRoot<Self> {
        Self::new_with_proto(
            cx,
            global,
            None,
            type_,
            bubbles,
            cancelable,
            init_data_type,
            init_data,
        )
    }
}

impl MediaEncryptedEventMethods<crate::DomTypeHolder> for MediaEncryptedEvent {
    /// <https://w3c.github.io/encrypted-media/#dom-mediaencryptedevent-mediaencryptedevent>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &MediaEncryptedEventInit,
    ) -> DomRoot<Self> {
        let init_data = init.initData.as_ref().and_then(|buf| buf.to_vec());
        Self::new_with_proto(
            cx,
            window.as_global_scope(),
            proto,
            Atom::from(type_),
            init.parent.bubbles,
            init.parent.cancelable,
            init.initDataType.clone(),
            init_data,
        )
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediaencryptedevent-initdatatype>
    fn InitDataType(&self) -> DOMString {
        self.init_data_type.clone()
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediaencryptedevent-initdata>
    fn GetInitData(&self, cx: &mut JSContext) -> Option<RootedTraceableBox<HeapArrayBuffer>> {
        self.init_data.as_ref().and_then(|bytes| {
            rooted!(&in(cx) let mut array_buffer = ptr::null_mut::<JSObject>());
            create_buffer_source::<ArrayBufferU8>(cx, bytes, array_buffer.handle_mut()).ok()
        })
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
