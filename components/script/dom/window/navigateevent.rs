/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::Heap;
use js::jsval::JSVal;
use js::rust::{HandleObject, HandleValue, MutableHandleValue};
use script_bindings::callback::TracedCallback;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_weak_referenceable_dom_object_with_proto;
use stylo_atoms::Atom;

use crate::dom::abort::abortcontroller::AbortController;
use crate::dom::abortsignal::AbortSignal;
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::NavigateEventBinding::{
    NavigateEventInit, NavigateEventMethods, NavigationFocusReset, NavigationInterceptHandler,
    NavigationInterceptOptions, NavigationScrollBehavior,
};
use crate::dom::bindings::codegen::Bindings::NavigationBinding::NavigationType;
use crate::dom::bindings::codegen::Bindings::WindowBinding::{ScrollBehavior, WindowMethods};
use crate::dom::bindings::error::{Error, ErrorResult};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{AsHandleValue, Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::event::Event;
use crate::dom::formdata::FormData;
use crate::dom::window::Window;
use crate::dom::window::navigation::NavigationApiMethodTracker;
use crate::dom::window::navigationdestination::NavigationDestination;

/// <https://html.spec.whatwg.org/multipage/#concept-navigateevent-interception-state>
#[derive(Clone, Copy, Debug, JSTraceable, MallocSizeOf, PartialEq)]
pub(crate) enum InterceptionState {
    None,
    Intercepted,
    Committed,
    Scrolled,
    Finished,
}

/// <https://html.spec.whatwg.org/multipage/#navigateevent>
#[dom_struct]
pub(crate) struct NavigateEvent {
    event: Event,
    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-navigationtype>
    navigation_type: NavigationType,
    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-destination>
    destination: Dom<NavigationDestination>,
    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-canintercept>
    can_intercept: bool,
    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-userinitiated>
    user_initiated: bool,
    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-hashchange>
    hash_change: bool,
    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-signal>
    signal: Dom<AbortSignal>,
    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-formdata>
    form_data: Option<Dom<FormData>>,
    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-downloadrequest>
    download_request: Option<DOMString>,
    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-info>
    #[ignore_malloc_size_of = "mozjs"]
    info: Heap<JSVal>,
    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-hasuavisualtransition>
    has_ua_visual_transition: bool,
    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-sourceelement>
    source_element: Option<Dom<Element>>,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigateevent-interception-state>
    interception_state: Cell<InterceptionState>,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigateevent-navigation-handler-list>
    navigation_handler_list: DomRefCell<Vec<TracedCallback<NavigationInterceptHandler>>>,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigateevent-focusreset>
    focus_reset_behavior: Cell<Option<NavigationFocusReset>>,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigateevent-scroll>
    scroll_behavior: Cell<Option<NavigationScrollBehavior>>,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigateevent-abort-controller>
    abort_controller: MutNullableDom<AbortController>,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigateevent-classic-history-api-state>
    classic_history_api_state: DomRefCell<Option<Vec<u8>>>,
    /// The [navigation API method tracker] of the navigation that this event was fired
    /// for. The specification passes it along with the event to the algorithms that run
    /// once the promises of the handlers settle; here it is kept with the event.
    ///
    /// [navigation API method tracker]: https://html.spec.whatwg.org/multipage/#navigation-api-method-tracker
    #[ignore_malloc_size_of = "Rc"]
    api_method_tracker: DomRefCell<Option<Rc<NavigationApiMethodTracker>>>,
}

/// The values that a [`NavigateEvent`] is initialized with.
pub(crate) struct NavigateEventValues<'a> {
    pub(crate) cancelable: bool,
    pub(crate) navigation_type: NavigationType,
    pub(crate) destination: &'a NavigationDestination,
    pub(crate) can_intercept: bool,
    pub(crate) user_initiated: bool,
    pub(crate) hash_change: bool,
    pub(crate) signal: &'a AbortSignal,
    pub(crate) form_data: Option<&'a FormData>,
    pub(crate) download_request: Option<DOMString>,
    pub(crate) info: HandleValue<'a>,
    pub(crate) has_ua_visual_transition: bool,
    pub(crate) source_element: Option<&'a Element>,
}

impl NavigateEvent {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        type_: Atom,
        values: NavigateEventValues,
    ) -> DomRoot<NavigateEvent> {
        Self::new_with_proto(cx, window, None, type_, false, values)
    }

    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: bool,
        values: NavigateEventValues,
    ) -> DomRoot<NavigateEvent> {
        let event = reflect_weak_referenceable_dom_object_with_proto(
            cx,
            Rc::new(NavigateEvent {
                event: Event::new_inherited(),
                navigation_type: values.navigation_type,
                destination: Dom::from_ref(values.destination),
                can_intercept: values.can_intercept,
                user_initiated: values.user_initiated,
                hash_change: values.hash_change,
                signal: Dom::from_ref(values.signal),
                form_data: values.form_data.map(Dom::from_ref),
                download_request: values.download_request,
                info: Heap::default(),
                has_ua_visual_transition: values.has_ua_visual_transition,
                source_element: values.source_element.map(Dom::from_ref),
                interception_state: Cell::new(InterceptionState::None),
                navigation_handler_list: Default::default(),
                focus_reset_behavior: Cell::new(None),
                scroll_behavior: Cell::new(None),
                abort_controller: Default::default(),
                classic_history_api_state: Default::default(),
                api_method_tracker: Default::default(),
            }),
            window,
            proto,
        );
        event.info.set(values.info.get());
        event
            .upcast::<Event>()
            .init_event(type_, bubbles, values.cancelable);
        event
    }

    pub(crate) fn navigation_type(&self) -> NavigationType {
        self.navigation_type
    }

    pub(crate) fn destination(&self) -> DomRoot<NavigationDestination> {
        self.destination.as_rooted()
    }

    pub(crate) fn signal(&self) -> DomRoot<AbortSignal> {
        self.signal.as_rooted()
    }

    pub(crate) fn interception_state(&self) -> InterceptionState {
        self.interception_state.get()
    }

    pub(crate) fn set_interception_state(&self, state: InterceptionState) {
        self.interception_state.set(state);
    }

    pub(crate) fn navigation_handler_list(
        &self,
    ) -> Vec<TracedCallback<NavigationInterceptHandler>> {
        self.navigation_handler_list.borrow().clone()
    }

    pub(crate) fn abort_controller(&self) -> Option<DomRoot<AbortController>> {
        self.abort_controller.get()
    }

    pub(crate) fn set_abort_controller(&self, abort_controller: &AbortController) {
        self.abort_controller.set(Some(abort_controller));
    }

    pub(crate) fn classic_history_api_state(&self) -> Option<Vec<u8>> {
        self.classic_history_api_state.borrow().clone()
    }

    pub(crate) fn set_classic_history_api_state(&self, state: Option<Vec<u8>>) {
        *self.classic_history_api_state.borrow_mut() = state;
    }

    pub(crate) fn api_method_tracker(&self) -> Option<Rc<NavigationApiMethodTracker>> {
        self.api_method_tracker.borrow().clone()
    }

    pub(crate) fn set_api_method_tracker(&self, tracker: Option<&Rc<NavigationApiMethodTracker>>) {
        *self.api_method_tracker.borrow_mut() = tracker.cloned();
    }

    /// <https://html.spec.whatwg.org/multipage/#navigateevent-perform-shared-checks>
    fn perform_shared_checks(&self) -> ErrorResult {
        // Step 1. If event's relevant global object's associated Document is not fully
        // active, then throw an "InvalidStateError" DOMException.
        if !self.global().as_window().Document().is_fully_active() {
            return Err(Error::InvalidState(Some(
                "The document is not fully active".into(),
            )));
        }
        // Step 2. If event's isTrusted attribute was initialized to false, then throw a
        // "SecurityError" DOMException.
        if !self.event.IsTrusted() {
            return Err(Error::Security(Some(
                "The navigate event was not fired by the user agent".into(),
            )));
        }
        // Step 3. If event's canceled flag is set, then throw an "InvalidStateError"
        // DOMException.
        if self.event.DefaultPrevented() {
            return Err(Error::InvalidState(Some(
                "The navigate event was canceled".into(),
            )));
        }
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#navigateevent-finish>
    pub(crate) fn finish(&self, cx: &mut JSContext, did_fulfill: bool) {
        match self.interception_state.get() {
            // Step 2. If event's interception state is "intercepted": only precommit
            // handlers can cancel a navigation before it is committed.
            InterceptionState::Intercepted => {
                self.interception_state.set(InterceptionState::Finished);
                return;
            },
            // Step 3. If event's interception state is "none", then return.
            InterceptionState::None | InterceptionState::Finished => return,
            InterceptionState::Committed | InterceptionState::Scrolled => {},
        }
        // FIXME: Step 4. Potentially reset the focus given event.
        // Step 5. If didFulfill is true, then potentially process scroll behavior given
        // event.
        if did_fulfill {
            self.potentially_process_scroll_behavior(cx);
        }
        // Step 6. Set event's interception state to "finished".
        self.interception_state.set(InterceptionState::Finished);
    }

    /// <https://html.spec.whatwg.org/multipage/#potentially-process-scroll-behavior>
    fn potentially_process_scroll_behavior(&self, cx: &mut JSContext) {
        // Step 2. If event's interception state is "scrolled", then return.
        if self.interception_state.get() == InterceptionState::Scrolled {
            return;
        }
        // Step 3. If event's scroll behavior is "manual", then return.
        if self.scroll_behavior.get() == Some(NavigationScrollBehavior::Manual) {
            return;
        }
        // Step 4. Process scroll behavior given event.
        self.process_scroll_behavior(cx);
    }

    /// <https://html.spec.whatwg.org/multipage/#process-scroll-behavior>
    fn process_scroll_behavior(&self, cx: &mut JSContext) {
        // Step 2. Set event's interception state to "scrolled".
        self.interception_state.set(InterceptionState::Scrolled);
        // Step 3. If event's navigationType was initialized to "traverse", then restore
        // scroll position data given event's relevant global object's navigable's active
        // session history entry.
        if self.navigation_type == NavigationType::Traverse {
            // FIXME: Scroll positions are not persisted in session history entries.
            return;
        }
        // Step 4. Otherwise:
        let global = self.global();
        let window = global.as_window();
        let document = window.Document();
        match document.url().fragment() {
            // Step 4.3. Otherwise, scroll to the fragment given document.
            Some(fragment) if document.select_indicated_part(cx, fragment).is_some() => {
                document.scroll_to_the_fragment(cx, fragment);
            },
            // Step 4.2. If document's indicated part is null, then scroll to the beginning
            // of the document given document.
            _ => window.scroll(cx, 0.0, 0.0, ScrollBehavior::Instant),
        }
    }
}

impl NavigateEventMethods<crate::DomTypeHolder> for NavigateEvent {
    /// <https://html.spec.whatwg.org/multipage/#navigateevent>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &NavigateEventInit,
    ) -> DomRoot<NavigateEvent> {
        Self::new_with_proto(
            cx,
            window,
            proto,
            Atom::from(type_),
            init.parent.bubbles,
            NavigateEventValues {
                cancelable: init.parent.cancelable,
                navigation_type: init.navigationType,
                destination: &init.destination,
                can_intercept: init.canIntercept,
                user_initiated: init.userInitiated,
                hash_change: init.hashChange,
                signal: &init.signal,
                form_data: init.formData.as_deref(),
                download_request: init.downloadRequest.clone(),
                info: init.info.as_handle_value(),
                has_ua_visual_transition: init.hasUAVisualTransition,
                source_element: init.sourceElement.as_deref(),
            },
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-navigationtype>
    fn NavigationType(&self) -> NavigationType {
        self.navigation_type
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-destination>
    fn Destination(&self) -> DomRoot<NavigationDestination> {
        self.destination.as_rooted()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-canintercept>
    fn CanIntercept(&self) -> bool {
        self.can_intercept
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-userinitiated>
    fn UserInitiated(&self) -> bool {
        self.user_initiated
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-hashchange>
    fn HashChange(&self) -> bool {
        self.hash_change
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-signal>
    fn Signal(&self) -> DomRoot<AbortSignal> {
        self.signal.as_rooted()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-formdata>
    fn GetFormData(&self) -> Option<DomRoot<FormData>> {
        self.form_data
            .as_ref()
            .map(|form_data| form_data.as_rooted())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-downloadrequest>
    fn GetDownloadRequest(&self) -> Option<DOMString> {
        self.download_request.clone()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-info>
    fn Info(&self, mut retval: MutableHandleValue) {
        retval.set(self.info.get())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-hasuavisualtransition>
    fn HasUAVisualTransition(&self) -> bool {
        self.has_ua_visual_transition
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-sourceelement>
    fn GetSourceElement(&self) -> Option<DomRoot<Element>> {
        self.source_element
            .as_ref()
            .map(|element| element.as_rooted())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-intercept>
    fn Intercept(&self, _cx: &mut JSContext, options: &NavigationInterceptOptions) -> ErrorResult {
        // Step 1. Perform shared checks given this.
        self.perform_shared_checks()?;
        // Step 2. If this's canIntercept attribute was initialized to false, then throw a
        // "SecurityError" DOMException.
        if !self.can_intercept {
            return Err(Error::Security(Some(
                "This navigation cannot be intercepted".into(),
            )));
        }
        // Step 3. If this's dispatch flag is unset, then throw an "InvalidStateError"
        // DOMException.
        if !self.event.dispatching() {
            return Err(Error::InvalidState(Some(
                "The navigate event is not being dispatched".into(),
            )));
        }
        // FIXME: Step 4. If options["precommitHandler"] exists... Precommit handlers are
        // not implemented, and are not part of the dictionary.
        // Step 5. Assert: this's interception state is either "none" or "intercepted".
        // Step 6. Set this's interception state to "intercepted".
        self.interception_state.set(InterceptionState::Intercepted);
        // Step 7. If options["handler"] exists, then append it to this's navigation
        // handler list.
        if let Some(handler) = options.handler.as_ref() {
            self.navigation_handler_list
                .borrow_mut()
                .push(handler.clone());
        }
        // Step 8. If options["focusReset"] exists, set this's focus reset behavior to it.
        if let Some(focus_reset) = options.focusReset {
            self.focus_reset_behavior.set(Some(focus_reset));
        }
        // Step 9. If options["scroll"] exists, set this's scroll behavior to it.
        if let Some(scroll) = options.scroll {
            self.scroll_behavior.set(Some(scroll));
        }
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigateevent-scroll>
    fn Scroll(&self, cx: &mut JSContext) -> ErrorResult {
        // Step 1. Perform shared checks given this.
        self.perform_shared_checks()?;
        // Step 2. If this's interception state is not "committed", then throw an
        // "InvalidStateError" DOMException.
        if self.interception_state.get() != InterceptionState::Committed {
            return Err(Error::InvalidState(Some(
                "The navigation has not been committed, or has already been scrolled".into(),
            )));
        }
        // Step 3. Process scroll behavior given this.
        self.process_scroll_behavior(cx);
        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
