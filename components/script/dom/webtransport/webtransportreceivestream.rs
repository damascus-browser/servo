/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::reflect_dom_object;

use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;
use crate::dom::stream::readablebytestreamcontroller::ReadableByteStreamController;
use crate::dom::stream::readablestream::ReadableStream;
use crate::dom::stream::underlyingsourcecontainer::UnderlyingSourceType;
use crate::dom::webtransport::WebTransport;

/// <https://w3c.github.io/webtransport/#receive-stream>
#[dom_struct]
pub(crate) struct WebTransportReceiveStream {
    stream: ReadableStream,
}

impl WebTransportReceiveStream {
    /// <https://w3c.github.io/webtransport/#webtransportreceivestream-create>
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        transport: &WebTransport,
        stream_id: u64,
    ) -> Fallible<DomRoot<Self>> {
        let stream = reflect_dom_object(
            cx,
            Box::new(Self {
                stream: ReadableStream::new_inherited(),
            }),
            global,
        );
        // Set up stream with byte reading support with pullAlgorithm set to pullAlgorithm,
        // cancelAlgorithm set to cancelAlgorithm, and highWaterMark set to 0.
        let controller = ReadableByteStreamController::new(
            cx,
            UnderlyingSourceType::WebTransportReceive(transport, stream_id),
            0.0,
            global,
        );
        controller.setup(cx, global, stream.upcast())?;
        Ok(stream)
    }
}
