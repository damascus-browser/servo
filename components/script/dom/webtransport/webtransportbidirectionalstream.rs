/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::WebTransportBidirectionalStreamBinding::WebTransportBidirectionalStreamMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::globalscope::GlobalScope;
use crate::dom::webtransport::webtransportreceivestream::WebTransportReceiveStream;
use crate::dom::webtransport::webtransportsendstream::WebTransportSendStream;

/// <https://w3c.github.io/webtransport/#bidirectional-stream>
#[dom_struct]
pub(crate) struct WebTransportBidirectionalStream {
    reflector_: Reflector,
    /// <https://w3c.github.io/webtransport/#dom-webtransportbidirectionalstream-readable-slot>
    readable: Dom<WebTransportReceiveStream>,
    /// <https://w3c.github.io/webtransport/#dom-webtransportbidirectionalstream-writable-slot>
    writable: Dom<WebTransportSendStream>,
}

impl WebTransportBidirectionalStream {
    /// <https://w3c.github.io/webtransport/#bidirectionalstream-create>
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        readable: &WebTransportReceiveStream,
        writable: &WebTransportSendStream,
    ) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                readable: Dom::from_ref(readable),
                writable: Dom::from_ref(writable),
            }),
            global,
        )
    }
}

impl WebTransportBidirectionalStreamMethods<crate::DomTypeHolder>
    for WebTransportBidirectionalStream
{
    /// <https://w3c.github.io/webtransport/#dom-webtransportbidirectionalstream-readable>
    fn Readable(&self) -> DomRoot<WebTransportReceiveStream> {
        DomRoot::from_ref(&*self.readable)
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransportbidirectionalstream-writable>
    fn Writable(&self) -> DomRoot<WebTransportSendStream> {
        DomRoot::from_ref(&*self.writable)
    }
}
