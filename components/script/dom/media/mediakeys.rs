/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::RootedPromise;
use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::MediaKeySystemAccessBinding::MediaKeySessionType;
use crate::dom::bindings::codegen::Bindings::MediaKeysBinding::MediaKeysMethods;
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::embedded_content::htmlmediaelement::HTMLMediaElement;
use crate::dom::media::mediakeysession::MediaKeySession;
use crate::dom::promise::Promise;

#[dom_struct]
pub(crate) struct MediaKeys {
    reflector_: Reflector,
    key_system: String,
    server_certificate: DomRefCell<Option<Vec<u8>>>,
    /// Sessions created from this `MediaKeys`; their usable keys decrypt attached media.
    sessions: DomRefCell<Vec<Dom<MediaKeySession>>>,
    /// Media elements whose `mediaKeys` attribute is this object.
    attached_elements: DomRefCell<Vec<Dom<HTMLMediaElement>>>,
}

impl MediaKeys {
    fn new_inherited(key_system: String) -> Self {
        Self {
            reflector_: Reflector::new(),
            key_system,
            server_certificate: DomRefCell::new(None),
            sessions: DomRefCell::new(Vec::new()),
            attached_elements: DomRefCell::new(Vec::new()),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        key_system: String,
    ) -> DomRoot<Self> {
        reflect_dom_object(cx, Box::new(Self::new_inherited(key_system)), global)
    }

    /// The usable content key for `kid` from any open session, if one has been licensed.
    pub(crate) fn key_for(&self, kid: &[u8; 16]) -> Option<[u8; 16]> {
        self.sessions
            .borrow()
            .iter()
            .find_map(|session| session.usable_key(kid))
    }

    pub(crate) fn attach_media_element(&self, element: &HTMLMediaElement) {
        let mut elements = self.attached_elements.borrow_mut();
        if !elements.iter().any(|e| &**e == element) {
            elements.push(Dom::from_ref(element));
        }
    }

    pub(crate) fn detach_media_element(&self, element: &HTMLMediaElement) {
        self.attached_elements
            .borrow_mut()
            .retain(|e| &**e != element);
    }

    /// Called by a session after `update()`/`close()`/`remove()` changed its usable keys, so
    /// media blocked on a missing key can resume (<https://w3c.github.io/encrypted-media/#attempt-to-resume-playback-if-necessary>).
    pub(crate) fn keys_changed(&self) {
        let elements: Vec<DomRoot<HTMLMediaElement>> = self
            .attached_elements
            .borrow()
            .iter()
            .map(|e| DomRoot::from_ref(&**e))
            .collect();
        for element in elements {
            element.attempt_to_resume_encrypted_media();
        }
    }
}

impl MediaKeysMethods<crate::DomTypeHolder> for MediaKeys {
    /// <https://w3c.github.io/encrypted-media/#dom-mediakeys-createsession>
    fn CreateSession(
        &self,
        cx: &mut JSContext,
        session_type: MediaKeySessionType,
    ) -> Fallible<DomRoot<MediaKeySession>> {
        if session_type != MediaKeySessionType::Temporary {
            return Err(Error::NotSupported(Some(
                "ClearKey only supports temporary sessions".to_owned(),
            )));
        }
        let session = MediaKeySession::new(
            cx,
            &self.global(),
            self.key_system.clone(),
            session_type,
            self,
        );
        self.sessions.borrow_mut().push(Dom::from_ref(&*session));
        Ok(session)
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeys-setservercertificate>
    fn SetServerCertificate(
        &self,
        cx: &mut CurrentRealm,
        server_certificate: ArrayBufferViewOrArrayBuffer,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let bytes = get_buffer_source_slice(&server_certificate, &cx.no_gc()).to_vec();
        if bytes.is_empty() {
            promise.reject_error(
                cx,
                Error::Type(c"serverCertificate must not be empty".to_owned()),
            );
            return promise;
        }
        *self.server_certificate.borrow_mut() = Some(bytes);
        // Per W3C EME §9.1.4: ClearKey does not use server certificates, so resolve false.
        promise.resolve_native(cx, &false);
        promise
    }
}
