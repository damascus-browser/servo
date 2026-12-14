/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::MutableHandleValue;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::NavigationDestinationBinding::NavigationDestinationMethods;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use script_bindings::str::{DOMString, USVString};
use servo_constellation_traits::StructuredSerializedData;

use crate::dom::bindings::reflector::DomGlobal;

use crate::dom::window::Window;
use crate::dom::window::navigationhistoryentry::NavigationHistoryEntry;

/// <https://html.spec.whatwg.org/multipage/nav-history-apis.html#navigationdestination>
#[dom_struct]
pub(crate) struct NavigationDestination {
    reflector_: Reflector,
    url: USVString,
    key: DOMString,
    id: DOMString,
    index: i64,
    same_document: bool,
    #[no_trace]
    serialized_state: DomRefCell<Option<StructuredSerializedData>>,
}

impl NavigationDestination {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        url: String,
        key: String,
        id: String,
        index: i64,
        same_document: bool,
        state: Option<StructuredSerializedData>,
    ) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                url: USVString(url),
                key: DOMString::from(key),
                id: DOMString::from(id),
                index,
                same_document,
                serialized_state: DomRefCell::new(state),
            }),
            window,
        )
    }
}

impl NavigationDestinationMethods<crate::DomTypeHolder> for NavigationDestination {
    fn Url(&self) -> USVString {
        self.url.clone()
    }

    fn Key(&self) -> DOMString {
        self.key.clone()
    }

    fn Id(&self) -> DOMString {
        self.id.clone()
    }

    fn Index(&self) -> i64 {
        self.index
    }

    fn SameDocument(&self) -> bool {
        self.same_document
    }

    fn GetState(&self, cx: &mut JSContext, retval: MutableHandleValue) {
        NavigationHistoryEntry::read_state(
            cx,
            &self.global(),
            &self.serialized_state.borrow(),
            retval,
        );
    }
}
