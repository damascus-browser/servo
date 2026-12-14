/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::codegen::GenericBindings::NavigationBinding::NavigationType;
use script_bindings::codegen::GenericBindings::NavigationTransitionBinding::NavigationTransitionMethods;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::{Dom, DomRoot};

use crate::dom::window::Window;
use crate::dom::window::navigationhistoryentry::NavigationHistoryEntry;
use crate::dom::{RootedPromise, TracedPromise};

/// <https://html.spec.whatwg.org/multipage/nav-history-apis.html#navigationtransition>
#[dom_struct]
pub(crate) struct NavigationTransition {
    reflector_: Reflector,
    navigation_type: NavigationType,
    from: Dom<NavigationHistoryEntry>,
    finished: TracedPromise,
}

impl NavigationTransition {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        navigation_type: NavigationType,
        from: &NavigationHistoryEntry,
        finished: RootedPromise,
    ) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                navigation_type,
                from: Dom::from_ref(from),
                finished: finished.to_traced(),
            }),
            window,
        )
    }
}

impl NavigationTransitionMethods<crate::DomTypeHolder> for NavigationTransition {
    fn NavigationType(&self) -> NavigationType {
        self.navigation_type
    }

    fn From(&self) -> DomRoot<NavigationHistoryEntry> {
        DomRoot::from_ref(&*self.from)
    }

    fn Finished(&self, cx: &mut JSContext) -> RootedPromise {
        self.finished.root(cx)
    }
}
