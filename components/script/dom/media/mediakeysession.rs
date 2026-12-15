/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_weak_referenceable_dom_object;
use stylo_atoms::Atom;

use crate::dom::{RootedPromise, TracedPromise};
use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::MediaKeyMessageEventBinding::MediaKeyMessageType;
use crate::dom::bindings::codegen::Bindings::MediaKeySessionBinding::{
    MediaKeySessionClosedReason, MediaKeySessionMethods,
};
use crate::dom::bindings::codegen::Bindings::MediaKeyStatusMapBinding::MediaKeyStatus;
use crate::dom::bindings::codegen::Bindings::MediaKeySystemAccessBinding::MediaKeySessionType;
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::media::clearkey;
use crate::dom::media::mediakeymessageevent::MediaKeyMessageEvent;
use crate::dom::media::mediakeys::MediaKeys;
use crate::dom::media::mediakeystatusmap::MediaKeyStatusMap;
use crate::dom::promise::Promise;

static NEXT_CLEARKEY_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[dom_struct]
pub(crate) struct MediaKeySession {
    eventtarget: EventTarget,
    key_system: String,
    session_type: MediaKeySessionType,
    session_id: DomRefCell<DOMString>,
    expiration: Cell<f64>,
    #[ignore_malloc_size_of = "Promise"]
    closed_promise: TracedPromise,
    key_statuses: Dom<MediaKeyStatusMap>,
    /// The `MediaKeys` that created this session; notified when usable keys change.
    media_keys: Dom<MediaKeys>,
    #[ignore_malloc_size_of = "ClearKey keys"]
    keys: DomRefCell<HashMap<Vec<u8>, [u8; 16]>>,
    initialized: Cell<bool>,
    callable: Cell<bool>,
    closed_flag: Cell<bool>,
}

impl MediaKeySession {
    fn new_inherited(
        closed_promise: &RootedPromise,
        key_statuses: &MediaKeyStatusMap,
        key_system: String,
        session_type: MediaKeySessionType,
        media_keys: &MediaKeys,
    ) -> Self {
        Self {
            eventtarget: EventTarget::new_inherited(),
            key_system,
            session_type,
            session_id: DomRefCell::new(DOMString::new()),
            expiration: Cell::new(f64::NAN),
            closed_promise: closed_promise.to_traced(),
            key_statuses: Dom::from_ref(key_statuses),
            media_keys: Dom::from_ref(media_keys),
            keys: DomRefCell::new(HashMap::new()),
            initialized: Cell::new(false),
            callable: Cell::new(false),
            closed_flag: Cell::new(false),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        key_system: String,
        session_type: MediaKeySessionType,
        media_keys: &MediaKeys,
    ) -> DomRoot<Self> {
        // The promise stays rooted until the session that refers to it has its reflector:
        // creating the status map and the reflector can trigger a collection.
        let closed_promise = Promise::new(cx, global);
        let key_statuses = MediaKeyStatusMap::new(cx, global);
        reflect_weak_referenceable_dom_object(
            cx,
            Rc::new(Self::new_inherited(
                &closed_promise,
                &key_statuses,
                key_system,
                session_type,
                media_keys,
            )),
            global,
        )
    }

    /// The usable AES-128 content key for `kid`, if this session holds one
    /// (<https://w3c.github.io/encrypted-media/#dfn-usable-for-decryption>).
    pub(crate) fn usable_key(&self, kid: &[u8; 16]) -> Option<[u8; 16]> {
        if self.closed_flag.get() {
            return None;
        }
        self.keys.borrow().get(&kid[..]).copied()
    }
}

impl MediaKeySessionMethods<crate::DomTypeHolder> for MediaKeySession {
    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysession-sessionid>
    fn SessionId(&self) -> DOMString {
        self.session_id.borrow().clone()
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysession-expiration>
    fn Expiration(&self) -> f64 {
        self.expiration.get()
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysession-closed>
    fn Closed(&self, cx: &mut JSContext) -> RootedPromise {
        self.closed_promise.root(cx)
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysession-keystatuses>
    fn KeyStatuses(&self) -> DomRoot<MediaKeyStatusMap> {
        DomRoot::from_ref(&self.key_statuses)
    }

    // https://w3c.github.io/encrypted-media/#dom-mediakeysession-onkeystatuseschange
    event_handler!(keystatuseschange, GetOnkeystatuseschange, SetOnkeystatuseschange);

    // https://w3c.github.io/encrypted-media/#dom-mediakeysession-onmessage
    event_handler!(message, GetOnmessage, SetOnmessage);

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysession-generaterequest>
    fn GenerateRequest(
        &self,
        cx: &mut CurrentRealm,
        init_data_type: DOMString,
        init_data: ArrayBufferViewOrArrayBuffer,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if self.closed_flag.get() {
            promise.reject_error(
                cx,
                Error::InvalidState(Some("MediaKeySession is closed".to_owned())),
            );
            return promise;
        }
        if self.initialized.get() {
            promise.reject_error(
                cx,
                Error::InvalidState(Some(
                    "MediaKeySession has already been initialized".to_owned(),
                )),
            );
            return promise;
        }
        let init_type_str = init_data_type.to_string();
        if init_type_str.is_empty() {
            promise.reject_error(
                cx,
                Error::Type(c"initDataType must not be empty".to_owned()),
            );
            return promise;
        }
        let raw_init_data = get_buffer_source_slice(&init_data, &cx.no_gc()).to_vec();
        let kids = match clearkey::parse_init_data(&init_type_str, &raw_init_data) {
            Ok(kids) => kids,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        self.initialized.set(true);
        self.callable.set(true);
        let id_num = NEXT_CLEARKEY_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        *self.session_id.borrow_mut() = DOMString::from(format!("clearkey-{id_num}"));

        let session_type_str = match self.session_type {
            MediaKeySessionType::Temporary => "temporary",
            MediaKeySessionType::Persistent_license => "persistent-license",
        };
        let message_bytes = clearkey::build_license_request(&kids, session_type_str);

        promise.resolve_native(cx, &());

        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(eme_license_request_message: move |cx| {
                let this = this.root();
                if this.closed_flag.get() {
                    return;
                }
                let event = MediaKeyMessageEvent::new(
                    cx,
                    &this.global(),
                    Atom::from("message"),
                    false,
                    false,
                    MediaKeyMessageType::License_request,
                    message_bytes,
                );
                event.upcast::<Event>().fire(cx, this.upcast::<EventTarget>());
            }));

        promise
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysession-load>
    fn Load(&self, cx: &mut CurrentRealm, session_id: DOMString) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if session_id.is_empty() {
            promise.reject_error(cx, Error::Type(c"sessionId must not be empty".to_owned()));
            return promise;
        }
        // ClearKey temporary sessions do not support persistent loading.
        promise.resolve_native(cx, &false);
        promise
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysession-update>
    fn Update(
        &self,
        cx: &mut CurrentRealm,
        response: ArrayBufferViewOrArrayBuffer,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if self.closed_flag.get() || !self.callable.get() {
            promise.reject_error(
                cx,
                Error::InvalidState(Some(
                    "MediaKeySession is not callable (call generateRequest first)".to_owned(),
                )),
            );
            return promise;
        }
        let raw_response = get_buffer_source_slice(&response, &cx.no_gc()).to_vec();
        let parsed_keys = match clearkey::parse_clearkey_jwk_set(&raw_response) {
            Ok(map) => map,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        {
            let mut key_store = self.keys.borrow_mut();
            for (kid, key) in parsed_keys {
                key_store.insert(kid.clone(), key);
                self.key_statuses.set_status(kid, MediaKeyStatus::Usable);
            }
        }

        promise.resolve_native(cx, &());
        self.media_keys.keys_changed();

        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(eme_keystatuseschange: move |cx| {
                let this = this.root();
                if this.closed_flag.get() {
                    return;
                }
                this.upcast::<EventTarget>()
                    .fire_event(cx, Atom::from("keystatuseschange"));
            }));

        promise
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysession-close>
    fn Close(&self, cx: &mut CurrentRealm) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if !self.callable.get() {
            promise.reject_error(
                cx,
                Error::InvalidState(Some("MediaKeySession is not callable".to_owned())),
            );
            return promise;
        }
        if !self.closed_flag.replace(true) {
            self.keys.borrow_mut().clear();
            self.key_statuses.clear();
            self.media_keys.keys_changed();
            self.closed_promise
                .root(cx)
                .resolve_native(cx, &MediaKeySessionClosedReason::Closed_by_application);
        }
        promise.resolve_native(cx, &());
        promise
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysession-remove>
    fn Remove(&self, cx: &mut CurrentRealm) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if self.closed_flag.get() || !self.callable.get() {
            promise.reject_error(
                cx,
                Error::InvalidState(Some("MediaKeySession is not callable".to_owned())),
            );
            return promise;
        }
        let had_keys = !self.keys.borrow().is_empty();
        self.keys.borrow_mut().clear();
        self.key_statuses.clear();
        self.media_keys.keys_changed();
        promise.resolve_native(cx, &());
        if had_keys {
            let this = Trusted::new(self);
            self.global()
                .task_manager()
                .media_element_task_source()
                .queue(task!(eme_remove_keystatuseschange: move |cx| {
                    let this = this.root();
                    this.upcast::<EventTarget>()
                        .fire_event(cx, Atom::from("keystatuseschange"));
                }));
        }
        promise
    }
}
