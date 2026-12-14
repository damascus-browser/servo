/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::{HandleValue, MutableHandleValue};
use js::jsapi::Heap;
use js::jsval::{JSVal, UndefinedValue};
use js::rust::HandleObject;
use script_bindings::callback::TracedCallback;
use script_bindings::cell::DomRefCell;
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::NavigateEventBinding::{
    NavigateEventInit, NavigateEventMethods, NavigationInterceptHandler, NavigationInterceptOptions,
};
use crate::dom::bindings::codegen::Bindings::NavigationBinding::NavigationType;
use script_bindings::error::{Error, ErrorResult};
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::{Dom, DomRoot};
use script_bindings::str::DOMString;
use stylo_atoms::Atom;

use crate::dom::abortsignal::AbortSignal;
use crate::dom::element::Element;
use crate::dom::event::Event;
use crate::dom::formdata::FormData;
use crate::dom::window::Window;
use crate::dom::window::navigationdestination::NavigationDestination;

/// <https://html.spec.whatwg.org/multipage/nav-history-apis.html#navigateevent>
#[dom_struct]
pub(crate) struct NavigateEvent {
    event: Event,
    navigation_type: NavigationType,
    destination: Dom<NavigationDestination>,
    can_intercept: bool,
    user_initiated: bool,
    hash_change: bool,
    signal: Dom<AbortSignal>,
    form_data: Option<Dom<FormData>>,
    download_request: Option<DOMString>,
    #[ignore_malloc_size_of = "mozjs"]
    info: Heap<JSVal>,
    has_ua_visual_transition: bool,
    source_element: Option<Dom<Element>>,
    intercepted: Cell<bool>,
    handlers: DomRefCell<Vec<TracedCallback<NavigationInterceptHandler>>>,
}

impl NavigateEvent {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        navigation_type: NavigationType,
        destination: &NavigationDestination,
        can_intercept: bool,
        user_initiated: bool,
        hash_change: bool,
        signal: &AbortSignal,
        info: HandleValue,
    ) -> DomRoot<Self> {
        Self::new_with_proto(
            cx,
            window,
            None,
            type_,
            bubbles,
            cancelable,
            navigation_type,
            destination,
            can_intercept,
            user_initiated,
            hash_change,
            signal,
            None,
            None,
            info,
            false,
            None,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        navigation_type: NavigationType,
        destination: &NavigationDestination,
        can_intercept: bool,
        user_initiated: bool,
        hash_change: bool,
        signal: &AbortSignal,
        form_data: Option<&FormData>,
        download_request: Option<DOMString>,
        info: HandleValue,
        has_ua_visual_transition: bool,
        source_element: Option<&Element>,
    ) -> DomRoot<Self> {
        let ev = reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                event: Event::new_inherited(),
                navigation_type,
                destination: Dom::from_ref(destination),
                can_intercept,
                user_initiated,
                hash_change,
                signal: Dom::from_ref(signal),
                form_data: form_data.map(Dom::from_ref),
                download_request,
                info: Heap::default(),
                has_ua_visual_transition,
                source_element: source_element.map(Dom::from_ref),
                intercepted: Cell::new(false),
                handlers: DomRefCell::new(Vec::new()),
            }),
            window,
            proto,
        );
        ev.info.set(info.get());
        ev.upcast::<Event>().init_event(type_, bubbles, cancelable);
        ev
    }

    pub(crate) fn was_intercepted(&self) -> bool {
        self.intercepted.get()
    }

    pub(crate) fn take_handlers(&self) -> Vec<TracedCallback<NavigationInterceptHandler>> {
        std::mem::take(&mut *self.handlers.borrow_mut())
    }
}

impl NavigateEventMethods<crate::DomTypeHolder> for NavigateEvent {
    #[expect(unsafe_code)]
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &NavigateEventInit,
    ) -> DomRoot<Self> {
        let info = unsafe { HandleValue::from_raw(init.info.handle()) };
        Self::new_with_proto(
            cx,
            window,
            proto,
            Atom::from(type_),
            init.parent.bubbles,
            init.parent.cancelable,
            init.navigationType,
            &init.destination,
            init.canIntercept,
            init.userInitiated,
            init.hashChange,
            &init.signal,
            init.formData.as_deref(),
            init.downloadRequest.clone(),
            info,
            init.hasUAVisualTransition,
            init.sourceElement.as_deref(),
        )
    }

    fn NavigationType(&self) -> NavigationType {
        self.navigation_type
    }

    fn Destination(&self) -> DomRoot<NavigationDestination> {
        DomRoot::from_ref(&*self.destination)
    }

    fn CanIntercept(&self) -> bool {
        self.can_intercept
    }

    fn UserInitiated(&self) -> bool {
        self.user_initiated
    }

    fn HashChange(&self) -> bool {
        self.hash_change
    }

    fn Signal(&self) -> DomRoot<AbortSignal> {
        DomRoot::from_ref(&*self.signal)
    }

    fn GetFormData(&self) -> Option<DomRoot<FormData>> {
        self.form_data.as_ref().map(|f| DomRoot::from_ref(&**f))
    }

    fn GetDownloadRequest(&self) -> Option<DOMString> {
        self.download_request.clone()
    }

    fn Info(&self, _cx: &mut JSContext, mut retval: MutableHandleValue) {
        let v = self.info.get();
        if v.is_undefined() {
            retval.set(UndefinedValue());
        } else {
            retval.set(v);
        }
    }

    fn HasUAVisualTransition(&self) -> bool {
        self.has_ua_visual_transition
    }

    fn GetSourceElement(&self) -> Option<DomRoot<Element>> {
        self.source_element
            .as_ref()
            .map(|e| DomRoot::from_ref(&**e))
    }

    fn Intercept(&self, _cx: &mut JSContext, options: &NavigationInterceptOptions) -> ErrorResult {
        if !self.can_intercept {
            return Err(Error::Security(Some(
                "Cannot intercept a navigation that is not interceptable".into(),
            )));
        }
        if self.upcast::<Event>().DefaultPrevented() {
            return Err(Error::InvalidState(Some(
                "Cannot intercept a canceled NavigateEvent".into(),
            )));
        }
        self.intercepted.set(true);
        if let Some(ref handler) = options.handler {
            self.handlers.borrow_mut().push(handler.clone());
        }
        Ok(())
    }

    fn Scroll(&self) -> ErrorResult {
        if !self.intercepted.get() {
            return Err(Error::InvalidState(Some(
                "Cannot call scroll() on a non-intercepted NavigateEvent".into(),
            )));
        }
        Ok(())
    }

    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
