/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsval::UndefinedValue;
use js::rust::{HandleValue, MutableHandleValue};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object;
use servo_constellation_traits::{NavigationApiEntry, StructuredSerializedData};

use crate::dom::bindings::codegen::Bindings::NavigationHistoryEntryBinding::NavigationHistoryEntryMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::bindings::structuredclone;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;

/// <https://html.spec.whatwg.org/multipage/#navigationhistoryentry>
#[dom_struct]
pub(crate) struct NavigationHistoryEntry {
    eventtarget: EventTarget,
    /// What the constellation, which owns the session history, last told this document
    /// about the [session history entry] of this object.
    ///
    /// [session history entry]: https://html.spec.whatwg.org/multipage/#nhe-she
    #[no_trace]
    session_history_entry: DomRefCell<NavigationApiEntry>,
    /// The index of this object in the entry list of its `Navigation`, if it is in it.
    index: Cell<Option<usize>>,
}

impl NavigationHistoryEntry {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        session_history_entry: NavigationApiEntry,
    ) -> DomRoot<NavigationHistoryEntry> {
        reflect_dom_object(
            cx,
            Box::new(NavigationHistoryEntry {
                eventtarget: EventTarget::new_inherited(),
                session_history_entry: DomRefCell::new(session_history_entry),
                index: Cell::new(None),
            }),
            window,
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#she-navigation-api-key>
    pub(crate) fn session_history_entry_key(&self) -> String {
        self.session_history_entry.borrow().key.clone()
    }

    /// <https://html.spec.whatwg.org/multipage/#she-navigation-api-id>
    pub(crate) fn session_history_entry_id(&self) -> String {
        self.session_history_entry.borrow().id.clone()
    }

    /// <https://html.spec.whatwg.org/multipage/#she-navigation-api-state>
    pub(crate) fn session_history_entry_state(&self) -> Option<Vec<u8>> {
        self.session_history_entry.borrow().state.clone()
    }

    pub(crate) fn set_session_history_entry_state(&self, state: Option<Vec<u8>>) {
        self.session_history_entry.borrow_mut().state = state;
    }

    /// Record what the constellation knows about the session history entry of this object.
    pub(crate) fn update_session_history_entry(&self, session_history_entry: NavigationApiEntry) {
        *self.session_history_entry.borrow_mut() = session_history_entry;
    }

    pub(crate) fn set_index(&self, index: Option<usize>) {
        self.index.set(index);
    }

    fn document_is_fully_active(&self) -> bool {
        self.global().as_window().Document().is_fully_active()
    }
}

/// <https://html.spec.whatwg.org/multipage/#structureddeserialize>, of a navigation API
/// state, which is the serialization of `undefined` when it is `None`.
pub(crate) fn deserialize_navigation_api_state(
    cx: &mut JSContext,
    global: &GlobalScope,
    state: Option<Vec<u8>>,
    mut retval: MutableHandleValue,
) -> Fallible<()> {
    let Some(serialized) = state else {
        retval.set(UndefinedValue());
        return Ok(());
    };
    let data: StructuredSerializedData = postcard::from_bytes(&serialized)
        .map_err(|_| Error::DataClone(Some("Invalid navigation API state".into())))?;
    structuredclone::read(cx, global, data, retval).map(|_| ())
}

/// `StructuredSerializeForStorage(value)` for a navigation API state, where the
/// serialization of `undefined` is `None`. The bytes hold everything that the structured
/// serialization of the value is made of, not only what SpiderMonkey wrote.
pub(crate) fn serialize_navigation_api_state(
    cx: &mut JSContext,
    value: HandleValue,
) -> Fallible<Option<Vec<u8>>> {
    if value.is_undefined() {
        return Ok(None);
    }
    let data = structuredclone::write(cx, value, None)?;
    postcard::to_allocvec(&data)
        .map(Some)
        .map_err(|_| Error::DataClone(Some("Navigation API state cannot be stored".into())))
}

impl NavigationHistoryEntryMethods<crate::DomTypeHolder> for NavigationHistoryEntry {
    /// <https://html.spec.whatwg.org/multipage/#dom-navigationhistoryentry-url>
    fn GetUrl(&self) -> Option<USVString> {
        // Step 2. If document is not fully active, then return the empty string.
        if !self.document_is_fully_active() {
            return Some(USVString(String::new()));
        }
        // FIXME: Step 4. Return null if she's document does not equal document, and she's
        // document state's request referrer policy is "no-referrer" or "origin". The
        // referrer policy of the other documents of the session history is not known here.
        // Step 5. Return she's URL, serialized.
        Some(USVString(
            self.session_history_entry.borrow().url.as_str().to_owned(),
        ))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationhistoryentry-key>
    fn Key(&self) -> DOMString {
        if !self.document_is_fully_active() {
            return DOMString::new();
        }
        DOMString::from(self.session_history_entry_key())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationhistoryentry-id>
    fn Id(&self) -> DOMString {
        if !self.document_is_fully_active() {
            return DOMString::new();
        }
        DOMString::from(self.session_history_entry_id())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationhistoryentry-index>
    fn Index(&self) -> i64 {
        if !self.document_is_fully_active() {
            return -1;
        }
        self.index.get().map_or(-1, |index| index as i64)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationhistoryentry-samedocument>
    fn SameDocument(&self) -> bool {
        // Step 2. If document is not fully active, then return false.
        if !self.document_is_fully_active() {
            return false;
        }
        // Step 3. Return true if this's session history entry's document equals document,
        // and false otherwise.
        self.session_history_entry.borrow().pipeline_id == self.global().pipeline_id()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigationhistoryentry-getstate>
    fn GetState(&self, cx: &mut JSContext, mut retval: MutableHandleValue) -> Fallible<()> {
        // Step 1. If this's relevant global object's associated Document is not fully
        // active, then return undefined.
        if !self.document_is_fully_active() {
            retval.set(UndefinedValue());
            return Ok(());
        }
        // Step 2. Return StructuredDeserialize(this's session history entry's navigation
        // API state). Rethrow any exceptions.
        let state = self.session_history_entry_state();
        deserialize_navigation_api_state(cx, &self.global(), state, retval)
    }

    // https://html.spec.whatwg.org/multipage/#handler-navigationhistoryentry-ondispose
    event_handler!(dispose, GetOndispose, SetOndispose);
}
