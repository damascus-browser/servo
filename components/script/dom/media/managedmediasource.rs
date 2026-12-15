/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_weak_referenceable_dom_object_with_proto;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::ManagedMediaSourceBinding::ManagedMediaSourceMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::media::mediasource::MediaSource;
use crate::dom::media::sourcebufferlist::SourceBufferList;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct ManagedMediaSource {
    mediasource: MediaSource,
    streaming: Cell<bool>,
}

impl ManagedMediaSource {
    pub(crate) fn new_inherited(
        source_buffers: &SourceBufferList,
        active_source_buffers: &SourceBufferList,
    ) -> Self {
        Self {
            mediasource: MediaSource::new_inherited(source_buffers, active_source_buffers),
            streaming: Cell::new(false),
        }
    }

    pub(crate) fn set_streaming_state(&self, active: bool) {
        if self.streaming.get() == active {
            return;
        }
        self.streaming.set(active);
        let this = Trusted::new(self);
        let event_name = if active {
            Atom::from("startstreaming")
        } else {
            Atom::from("endstreaming")
        };
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(mse_managed_streaming_change: move |cx| {
                let this = this.root();
                this.upcast::<EventTarget>().fire_event(cx, event_name);
            }));
    }
}

impl ManagedMediaSourceMethods<crate::DomTypeHolder> for ManagedMediaSource {
    /// <https://w3c.github.io/media-source/#dom-managedmediasource-constructor>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        let global = window.upcast::<GlobalScope>();
        // The lists stay rooted until the new object has its reflector, see
        // `MediaSource::new_inherited`.
        let source_buffers = SourceBufferList::new(cx, global);
        let active_source_buffers = SourceBufferList::new(cx, global);
        reflect_weak_referenceable_dom_object_with_proto(
            cx,
            Rc::new(Self::new_inherited(&source_buffers, &active_source_buffers)),
            window,
            proto,
        )
    }

    /// <https://w3c.github.io/media-source/#dom-managedmediasource-streaming>
    fn Streaming(&self) -> bool {
        self.streaming.get()
    }

    event_handler!(startstreaming, GetOnstartstreaming, SetOnstartstreaming);
    event_handler!(endstreaming, GetOnendstreaming, SetOnendstreaming);
}
