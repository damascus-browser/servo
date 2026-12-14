/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::reflect_dom_object;

use crate::dom::abort::abortsignal::AbortAlgorithm;
use crate::dom::bindings::codegen::Bindings::QueuingStrategyBinding::QueuingStrategy;
use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::globalscope::GlobalScope;
use crate::dom::stream::countqueuingstrategy::extract_size_algorithm;
use crate::dom::stream::writablestream::WritableStream;
use crate::dom::stream::writablestreamdefaultcontroller::{
    UnderlyingSinkTypeRef, WritableStreamDefaultController,
};
use crate::dom::webtransport::{WebTransport, WebTransportSink};

/// <https://w3c.github.io/webtransport/#send-stream>
#[dom_struct]
pub(crate) struct WebTransportSendStream {
    stream: WritableStream,
}

impl WebTransportSendStream {
    /// <https://w3c.github.io/webtransport/#webtransportsendstream-create>
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        transport: &WebTransport,
        stream_id: u64,
    ) -> Fallible<DomRoot<Self>> {
        let stream = reflect_dom_object(
            cx,
            Box::new(Self {
                stream: WritableStream::new_inherited(),
            }),
            global,
        );
        // Set up stream with writeAlgorithm set to writeAlgorithm, closeAlgorithm set to
        // closeAlgorithm, abortAlgorithm set to abortAlgorithm.
        let size_algorithm = extract_size_algorithm(cx, &QueuingStrategy::empty());
        let controller = WritableStreamDefaultController::new(
            cx,
            global,
            UnderlyingSinkTypeRef::WebTransport(transport, WebTransportSink::Stream(stream_id)),
            1.0,
            size_algorithm,
        );
        controller.setup(cx, global, stream.upcast())?;
        // Add steps to the controller's signal that abort the stream while a write or the
        // close is pending. Without them an abort would wait for that operation, which a
        // peer that does not read can hold up forever.
        controller
            .signal()
            .add(&AbortAlgorithm::WebTransportSendStream(
                Dom::from_ref(transport),
                stream_id,
            ));
        Ok(stream)
    }
}
