/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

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
    /// Bytes the transport delivered that the page has not asked for yet. The transport
    /// only delivers within the credit it was granted, which bounds this buffer.
    buffered: RefCell<VecDeque<Vec<u8>>>,
    /// Whether the peer ended the stream (FIN). The stream closes once `buffered` is read.
    fin_received: Cell<bool>,
    /// Whether the stream asked for bytes while `buffered` was empty.
    pull_pending: Cell<bool>,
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
                buffered: Default::default(),
                fin_received: Cell::new(false),
                pull_pending: Cell::new(false),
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

    /// The transport delivered bytes, the end of the stream, or both. Returns the number
    /// of bytes handed to the page by this call, for which credit is due to the transport.
    pub(crate) fn receive(&self, cx: &mut JSContext, data: Vec<u8>, fin: bool) -> usize {
        if !self.upcast::<ReadableStream>().is_readable() {
            return 0;
        }
        if !data.is_empty() {
            self.buffered.borrow_mut().push_back(data);
        }
        if fin {
            self.fin_received.set(true);
        }
        if self.pull_pending.get() {
            return self.pull(cx);
        }
        self.close_if_finished(cx);
        0
    }

    /// The pull algorithm: hand the page the next buffered chunk, or remember that it is
    /// waiting for one. Returns the number of bytes handed over.
    /// <https://w3c.github.io/webtransport/#webtransportreceivestream-create>
    pub(crate) fn pull(&self, cx: &mut JSContext) -> usize {
        let stream = self.upcast::<ReadableStream>();
        if !stream.is_readable() {
            return 0;
        }
        let chunk = self.buffered.borrow_mut().pop_front();
        let handed_over = match chunk {
            Some(bytes) => {
                self.pull_pending.set(false);
                let length = bytes.len();
                stream.enqueue_native(cx, bytes);
                length
            },
            None => {
                self.pull_pending.set(true);
                0
            },
        };
        self.close_if_finished(cx);
        handed_over
    }

    /// Whether the peer ended the stream and the page was handed all of its bytes.
    pub(crate) fn is_finished(&self) -> bool {
        self.fin_received.get() && self.buffered.borrow().is_empty()
    }

    /// Close the stream once the peer's FIN is the only thing left to deliver.
    fn close_if_finished(&self, cx: &mut JSContext) {
        let stream = self.upcast::<ReadableStream>();
        if self.is_finished() && stream.is_readable() {
            stream.controller_close_native(cx);
        }
    }

    /// Drop what is buffered: the stream was aborted, or its session ended.
    pub(crate) fn discard_buffered(&self) {
        self.buffered.borrow_mut().clear();
    }
}
