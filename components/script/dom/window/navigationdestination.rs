/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsval::NullValue;
use js::rust::MutableHandleValue;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::NavigationDestinationBinding::NavigationDestinationMethods;
use crate::dom::bindings::codegen::Bindings::NavigationHistoryEntryBinding::NavigationHistoryEntryMethods;
use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::window::Window;
use crate::dom::window::navigationhistoryentry::{
    NavigationHistoryEntry, deserialize_navigation_api_state,
};

/// The serialized [state](https://html.spec.whatwg.org/multipage/#concept-navigationdestination-state)
/// of a [`NavigationDestination`].
#[derive(Clone, JSTraceable, MallocSizeOf)]
pub(crate) enum NavigationDestinationState {
    /// `StructuredSerializeForStorage(null)`, the state of a destination of a navigation
    /// that does not set the navigation API state.
    Null,
    /// A navigation API state, which is the serialization of `undefined` when it is `None`.
    NavigationApiState(Option<Vec<u8>>),
}

/// <https://html.spec.whatwg.org/multipage/#navigationdestination>
#[dom_struct]
pub(crate) struct NavigationDestination {
    reflector_: Reflector,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigationdestination-url>
    #[no_trace]
    url: ServoUrl,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigationdestination-entry>
    entry: Option<Dom<NavigationHistoryEntry>>,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigationdestination-state>
    state: NavigationDestinationState,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigationdestination-samedocument>
    is_same_document: bool,
}

impl NavigationDestination {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        url: ServoUrl,
        entry: Option<&NavigationHistoryEntry>,
        state: NavigationDestinationState,
        is_same_document: bool,
    ) -> DomRoot<NavigationDestination> {
        reflect_dom_object(
            cx,
            Box::new(NavigationDestination {
                reflector_: Reflector::new(),
                url,
                entry: entry.map(Dom::from_ref),
                state,
                is_same_document,
            }),
            window,
        )
    }

    pub(crate) fn url(&self) -> &ServoUrl {
        &self.url
    }

    pub(crate) fn entry(&self) -> Option<DomRoot<NavigationHistoryEntry>> {
        self.entry.as_ref().map(|entry| entry.as_rooted())
    }

    pub(crate) fn is_same_document(&self) -> bool {
        self.is_same_document
    }
}

impl NavigationDestinationMethods<crate::DomTypeHolder> for NavigationDestination {
    /// <https://html.spec.whatwg.org/multipage/#dom-navigationdestination-url>
    fn Url(&self) -> USVString {
        USVString(self.url.as_str().to_owned())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationdestination-key>
    fn Key(&self) -> DOMString {
        // Step 1. If this's entry is null, then return the empty string.
        // Step 2. Return this's entry's key.
        self.entry
            .as_ref()
            .map_or_else(DOMString::new, |entry| entry.Key())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationdestination-id>
    fn Id(&self) -> DOMString {
        // Step 1. If this's entry is null, then return the empty string.
        // Step 2. Return this's entry's ID.
        self.entry
            .as_ref()
            .map_or_else(DOMString::new, |entry| entry.Id())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationdestination-index>
    fn Index(&self) -> i64 {
        // Step 1. If this's entry is null, then return −1.
        // Step 2. Return this's entry's index.
        self.entry.as_ref().map_or(-1, |entry| entry.Index())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationdestination-samedocument>
    fn SameDocument(&self) -> bool {
        self.is_same_document
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationdestination-getstate>
    fn GetState(&self, cx: &mut JSContext, mut retval: MutableHandleValue) -> Fallible<()> {
        // The getState() method steps are to return StructuredDeserialize(this's state).
        match &self.state {
            NavigationDestinationState::Null => {
                retval.set(NullValue());
                Ok(())
            },
            NavigationDestinationState::NavigationApiState(state) => {
                deserialize_navigation_api_state(cx, &self.global(), state.clone(), retval)
            },
        }
    }
}
