/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::NavigationBinding::NavigationType;
use crate::dom::bindings::codegen::Bindings::NavigationCurrentEntryChangeEventBinding::{
    NavigationCurrentEntryChangeEventInit, NavigationCurrentEntryChangeEventMethods,
};
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::{Dom, DomRoot};
use script_bindings::str::DOMString;
use stylo_atoms::Atom;

use crate::dom::event::Event;
use crate::dom::window::Window;
use crate::dom::window::navigationhistoryentry::NavigationHistoryEntry;

/// <https://html.spec.whatwg.org/multipage/nav-history-apis.html#navigationcurrententrychangeevent>
#[dom_struct]
pub(crate) struct NavigationCurrentEntryChangeEvent {
    event: Event,
    navigation_type: Option<NavigationType>,
    from: Dom<NavigationHistoryEntry>,
}

impl NavigationCurrentEntryChangeEvent {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        navigation_type: Option<NavigationType>,
        from: &NavigationHistoryEntry,
    ) -> DomRoot<Self> {
        Self::new_with_proto(cx, window, None, type_, bubbles, cancelable, navigation_type, from)
    }

    #[expect(clippy::too_many_arguments)]
    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        navigation_type: Option<NavigationType>,
        from: &NavigationHistoryEntry,
    ) -> DomRoot<Self> {
        let ev = reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                event: Event::new_inherited(),
                navigation_type,
                from: Dom::from_ref(from),
            }),
            window,
            proto,
        );
        ev.upcast::<Event>().init_event(type_, bubbles, cancelable);
        ev
    }
}

impl NavigationCurrentEntryChangeEventMethods<crate::DomTypeHolder>
    for NavigationCurrentEntryChangeEvent
{
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &NavigationCurrentEntryChangeEventInit,
    ) -> DomRoot<Self> {
        Self::new_with_proto(
            cx,
            window,
            proto,
            Atom::from(type_),
            init.parent.bubbles,
            init.parent.cancelable,
            init.navigationType,
            &init.from,
        )
    }

    fn GetNavigationType(&self) -> Option<NavigationType> {
        self.navigation_type
    }

    fn From(&self) -> DomRoot<NavigationHistoryEntry> {
        DomRoot::from_ref(&*self.from)
    }

    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
