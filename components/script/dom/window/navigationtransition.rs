/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::NavigationBinding::NavigationType;
use crate::dom::bindings::codegen::Bindings::NavigationTransitionBinding::NavigationTransitionMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::promise::{RootedPromise, TracedPromise};
use crate::dom::window::Window;
use crate::dom::window::navigationdestination::NavigationDestination;
use crate::dom::window::navigationhistoryentry::NavigationHistoryEntry;

/// <https://html.spec.whatwg.org/multipage/#navigationtransition>
#[dom_struct]
pub(crate) struct NavigationTransition {
    reflector_: Reflector,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigationtransition-navigationtype>
    navigation_type: NavigationType,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigationtransition-from>
    from_entry: Dom<NavigationHistoryEntry>,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigationtransition-destination>
    destination: Dom<NavigationDestination>,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigationtransition-committed>
    committed_promise: TracedPromise,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigationtransition-finished>
    finished_promise: TracedPromise,
}

impl NavigationTransition {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        navigation_type: NavigationType,
        from_entry: &NavigationHistoryEntry,
        destination: &NavigationDestination,
        committed_promise: &RootedPromise,
        finished_promise: &RootedPromise,
    ) -> DomRoot<NavigationTransition> {
        reflect_dom_object(
            cx,
            Box::new(NavigationTransition {
                reflector_: Reflector::new(),
                navigation_type,
                from_entry: Dom::from_ref(from_entry),
                destination: Dom::from_ref(destination),
                committed_promise: committed_promise.to_traced(),
                finished_promise: finished_promise.to_traced(),
            }),
            window,
        )
    }

    pub(crate) fn committed_promise(&self, cx: &JSContext) -> RootedPromise {
        self.committed_promise.root(cx)
    }

    pub(crate) fn finished_promise(&self, cx: &JSContext) -> RootedPromise {
        self.finished_promise.root(cx)
    }
}

impl NavigationTransitionMethods<crate::DomTypeHolder> for NavigationTransition {
    /// <https://html.spec.whatwg.org/multipage/#dom-navigationtransition-navigationtype>
    fn NavigationType(&self) -> NavigationType {
        self.navigation_type
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationtransition-from>
    fn From(&self) -> DomRoot<NavigationHistoryEntry> {
        self.from_entry.as_rooted()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationtransition-to>
    fn To(&self) -> DomRoot<NavigationDestination> {
        self.destination.as_rooted()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationtransition-committed>
    fn Committed(&self, cx: &JSContext) -> RootedPromise {
        self.committed_promise.root(cx)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationtransition-finished>
    fn Finished(&self, cx: &JSContext) -> RootedPromise {
        self.finished_promise.root(cx)
    }
}
