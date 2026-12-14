/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::MutableHandleValue;
use js::jsval::UndefinedValue;
use script_bindings::cell::DomRefCell;
use crate::dom::bindings::codegen::Bindings::NavigationHistoryEntryBinding::NavigationHistoryEntryMethods;
use crate::dom::bindings::reflector::DomGlobal;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::root::DomRoot;
use script_bindings::str::{DOMString, USVString};
use uuid::Uuid;

use crate::dom::bindings::structuredclone;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;
use servo_constellation_traits::StructuredSerializedData;

/// <https://html.spec.whatwg.org/multipage/nav-history-apis.html#navigationhistoryentry>
#[dom_struct]
pub(crate) struct NavigationHistoryEntry {
    eventtarget: EventTarget,
    url: DomRefCell<Option<USVString>>,
    key: DOMString,
    id: DOMString,
    index: Cell<i64>,
    same_document: Cell<bool>,
    #[no_trace]
    serialized_state: DomRefCell<Option<StructuredSerializedData>>,
}

impl NavigationHistoryEntry {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        url: Option<String>,
        key: Option<String>,
        index: i64,
        same_document: bool,
        state: Option<StructuredSerializedData>,
    ) -> DomRoot<Self> {
        let key_str = key.unwrap_or_else(|| Uuid::new_v4().to_string());
        let id_str = Uuid::new_v4().to_string();
        reflect_dom_object(
            cx,
            Box::new(Self {
                eventtarget: EventTarget::new_inherited(),
                url: DomRefCell::new(url.map(USVString)),
                key: DOMString::from(key_str),
                id: DOMString::from(id_str),
                index: Cell::new(index),
                same_document: Cell::new(same_document),
                serialized_state: DomRefCell::new(state),
            }),
            window,
        )
    }

    pub(crate) fn key_string(&self) -> String {
        self.key.to_string()
    }

    pub(crate) fn id_string(&self) -> String {
        self.id.to_string()
    }

    pub(crate) fn url_string(&self) -> Option<String> {
        self.url.borrow().as_ref().map(|u| u.0.clone())
    }

    pub(crate) fn set_index(&self, idx: i64) {
        self.index.set(idx);
    }

    pub(crate) fn set_serialized_state(&self, state: Option<StructuredSerializedData>) {
        *self.serialized_state.borrow_mut() = state;
    }

    pub(crate) fn clone_serialized_state(&self) -> Option<StructuredSerializedData> {
        self.serialized_state.borrow().as_ref().map(|s| {
            let mut copy = StructuredSerializedData::default();
            copy.serialized = s.serialized.clone();
            copy
        })
    }

    pub(crate) fn read_state(
        cx: &mut JSContext,
        global: &GlobalScope,
        state: &Option<StructuredSerializedData>,
        mut retval: MutableHandleValue,
    ) {
        if let Some(data) = state {
            let mut clone = StructuredSerializedData::default();
            clone.serialized = data.serialized.clone();
            if structuredclone::read(cx, global, clone, retval.reborrow()).is_ok() {
                return;
            }
        }
        retval.set(UndefinedValue());
    }
}

impl NavigationHistoryEntryMethods<crate::DomTypeHolder> for NavigationHistoryEntry {
    fn GetUrl(&self) -> Option<USVString> {
        self.url.borrow().clone()
    }

    fn Key(&self) -> DOMString {
        self.key.clone()
    }

    fn Id(&self) -> DOMString {
        self.id.clone()
    }

    fn Index(&self) -> i64 {
        self.index.get()
    }

    fn SameDocument(&self) -> bool {
        self.same_document.get()
    }

    fn GetState(&self, cx: &mut JSContext, retval: MutableHandleValue) {
        Self::read_state(cx, &self.global(), &self.serialized_state.borrow(), retval);
    }

    event_handler!(dispose, GetOndispose, SetOndispose);
}
