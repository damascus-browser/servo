/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::HandleObject;
use script_bindings::reflector::{reflect_dom_object, reflect_dom_object_with_proto};
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;

use crate::dom::bindings::codegen::Bindings::WebTransportErrorBinding::{
    WebTransportErrorMethods, WebTransportErrorOptions, WebTransportErrorSource,
};
use crate::dom::types::{DOMException, GlobalScope};

/// <https://w3c.github.io/webtransport/#web-transport-error-interface>
#[dom_struct]
pub(crate) struct WebTransportError {
    dom_exception: DOMException,
    /// <https://w3c.github.io/webtransport/#dom-webtransporterror-source-slot>
    source: WebTransportErrorSource,
    /// <https://w3c.github.io/webtransport/#dom-webtransporterror-streamerrorcode-slot>
    stream_error_code: Option<u32>,
}

impl WebTransportError {
    fn new_inherited(
        message: DOMString,
        source: WebTransportErrorSource,
        stream_error_code: Option<u32>,
    ) -> Self {
        Self {
            dom_exception: DOMException::new_inherited(
                message,
                DOMString::from_static("WebTransportError"),
            ),
            source,
            stream_error_code,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        message: &str,
        source: WebTransportErrorSource,
        stream_error_code: Option<u32>,
    ) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self::new_inherited(
                DOMString::from(message),
                source,
                stream_error_code,
            )),
            global,
        )
    }

    pub(crate) fn stream_error_code(&self) -> Option<u32> {
        self.stream_error_code
    }
}

impl WebTransportErrorMethods<crate::DomTypeHolder> for WebTransportError {
    /// <https://w3c.github.io/webtransport/#dom-webtransporterror-webtransporterror>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        message: DOMString,
        options: &WebTransportErrorOptions,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(
                message,
                options.source,
                options.streamErrorCode,
            )),
            global,
            proto,
        )
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransporterror-source>
    fn Source(&self) -> WebTransportErrorSource {
        self.source
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransporterror-streamerrorcode>
    fn GetStreamErrorCode(&self) -> Option<u32> {
        self.stream_error_code
    }
}
