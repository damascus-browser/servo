/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleValue;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::QueuingStrategyBinding::QueuingStrategy;
use crate::dom::bindings::codegen::Bindings::WebTransportBinding::WebTransportSendOptions;
use crate::dom::bindings::codegen::Bindings::WebTransportDatagramDuplexStreamBinding::WebTransportDatagramDuplexStreamMethods;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::globalscope::GlobalScope;
use crate::dom::stream::countqueuingstrategy::extract_size_algorithm;
use crate::dom::stream::readablestream::ReadableStream;
use crate::dom::stream::readablestreamdefaultcontroller::ReadableStreamDefaultController;
use crate::dom::stream::underlyingsourcecontainer::UnderlyingSourceType;
use crate::dom::stream::writablestream::WritableStream;
use crate::dom::webtransport::WebTransport;
use crate::dom::webtransport::webtransportdatagramswritable::WebTransportDatagramsWritable;

/// The initial value of `incomingMaxBufferedDatagrams`, which the specification leaves to
/// the implementation: room for a burst, while a page that is not reading keeps only
/// recent datagrams.
const DEFAULT_INCOMING_MAX_BUFFERED_DATAGRAMS: u32 = 32;

/// The initial value of `outgoingMaxBufferedDatagrams`, which the specification leaves to
/// the implementation.
const DEFAULT_OUTGOING_MAX_BUFFERED_DATAGRAMS: u32 = 1;

/// <https://w3c.github.io/webtransport/#duplex-stream>
#[dom_struct]
pub(crate) struct WebTransportDatagramDuplexStream {
    reflector_: Reflector,
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-transport-slot>
    transport: Dom<WebTransport>,
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-readable-slot>
    readable: Dom<ReadableStream>,
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-writables-slot>
    writables: DomRefCell<Vec<Dom<WebTransportDatagramsWritable>>>,
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-incomingdatagramsqueue-slot>
    #[ignore_malloc_size_of = "Instant"]
    incoming_queue: RefCell<VecDeque<(Vec<u8>, Instant)>>,
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-outgoingdatagramsqueue-slot>
    #[ignore_malloc_size_of = "Instant"]
    outgoing_queue: RefCell<VecDeque<(Vec<u8>, Instant)>>,
    /// The datagrams written while the outgoing queue was full, in the order they were
    /// written, each with the time it was written and the id of the transport's pending
    /// operation that holds its write promise. Every writable of the session can have one.
    #[ignore_malloc_size_of = "Instant"]
    outgoing_blocked: RefCell<VecDeque<(u64, Vec<u8>, Instant)>>,
    /// Whether a datagram is with the transport and has not been reported sent.
    outgoing_in_flight: Cell<bool>,
    /// Whether the readable stream asked for a datagram while the queue was empty.
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-incomingdatagramspullpromise-slot>
    pull_pending: Cell<bool>,
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-outgoingmaxdatagramsize-slot>
    max_datagram_size: Cell<u32>,
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-incomingdatagramsexpirationduration-slot>
    incoming_max_age: Cell<Option<f64>>,
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-outgoingdatagramsexpirationduration-slot>
    outgoing_max_age: Cell<f64>,
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-incomingmaxbuffereddatagrams-slot>
    incoming_max_buffered_datagrams: Cell<u32>,
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-outgoingmaxbuffereddatagrams-slot>
    outgoing_max_buffered_datagrams: Cell<u32>,
}

impl WebTransportDatagramDuplexStream {
    /// <https://w3c.github.io/webtransport/#webtransportdatagramduplexstream-create>
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        transport: &WebTransport,
        byte_stream: bool,
    ) -> Fallible<DomRoot<Self>> {
        let source = UnderlyingSourceType::WebTransportDatagrams(transport);
        let readable = if byte_stream {
            // If datagramsReadableType is "bytes", set up with byte reading support
            // incomingDatagrams with pullAlgorithm set to pullDatagramsAlgorithm, and
            // highWaterMark set to 0.
            ReadableStream::new_with_external_underlying_byte_source(cx, global, source)?
        } else {
            // Otherwise, set up incomingDatagrams with pullAlgorithm set to
            // pullDatagramsAlgorithm, and highWaterMark set to 0.
            let stream = ReadableStream::new_with_proto(cx, global, None);
            let size_algorithm = extract_size_algorithm(cx, &QueuingStrategy::empty());
            let controller =
                ReadableStreamDefaultController::new(cx, global, source, 0.0, size_algorithm);
            controller.setup(cx, &stream)?;
            stream
        };
        Ok(reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                transport: Dom::from_ref(transport),
                readable: Dom::from_ref(&*readable),
                writables: Default::default(),
                incoming_queue: Default::default(),
                outgoing_queue: Default::default(),
                outgoing_blocked: Default::default(),
                outgoing_in_flight: Cell::new(false),
                pull_pending: Cell::new(false),
                max_datagram_size: Cell::new(0),
                incoming_max_age: Cell::new(None),
                outgoing_max_age: Cell::new(f64::INFINITY),
                incoming_max_buffered_datagrams: Cell::new(DEFAULT_INCOMING_MAX_BUFFERED_DATAGRAMS),
                outgoing_max_buffered_datagrams: Cell::new(DEFAULT_OUTGOING_MAX_BUFFERED_DATAGRAMS),
            }),
            global,
        ))
    }

    pub(crate) fn readable(&self) -> DomRoot<ReadableStream> {
        DomRoot::from_ref(&*self.readable)
    }

    pub(crate) fn max_datagram_size(&self) -> u32 {
        self.max_datagram_size.get()
    }

    pub(crate) fn set_max_datagram_size(&self, size: u32) {
        self.max_datagram_size.set(size);
    }

    /// <https://w3c.github.io/webtransport/#receivedatagrams>
    pub(crate) fn receive(&self, cx: &mut JSContext, datagram: Vec<u8>) {
        {
            let mut queue = self.incoming_queue.borrow_mut();
            // Enqueue the datagram with its arrival time.
            queue.push_back((datagram, Instant::now()));
            // Let toBeRemoved be the length of queue minus incomingMaxBufferedDatagrams. If
            // toBeRemoved is positive, repeat dequeuing queue toBeRemoved times.
            let limit = self.incoming_max_buffered_datagrams.get().max(1) as usize;
            while queue.len() > limit {
                queue.pop_front();
            }
        }
        // If a read is waiting, hand it a datagram now.
        if self.pull_pending.get() {
            self.pull(cx);
        }
    }

    /// <https://w3c.github.io/webtransport/#pulldatagrams>
    pub(crate) fn pull(&self, cx: &mut JSContext) {
        let datagram = {
            let mut queue = self.incoming_queue.borrow_mut();
            // Drop the datagrams that have waited longer than incomingMaxAge.
            if let Some(max_age) = self.incoming_max_age.get() {
                let max_age =
                    Duration::try_from_secs_f64(max_age / 1000.0).unwrap_or(Duration::MAX);
                while queue
                    .front()
                    .is_some_and(|(_, arrival)| arrival.elapsed() > max_age)
                {
                    queue.pop_front();
                }
            }
            queue.pop_front()
        };
        match datagram {
            // If the queue is empty, wait for the next datagram.
            None => self.pull_pending.set(true),
            Some((bytes, _)) => {
                self.pull_pending.set(false);
                if self.readable.is_readable() {
                    self.readable.enqueue_native(cx, bytes);
                }
            },
        }
    }

    /// Whether the outgoing queue has room under `outgoingMaxBufferedDatagrams`.
    fn outgoing_has_room(&self) -> bool {
        self.outgoing_queue.borrow().len() <
            self.outgoing_max_buffered_datagrams.get().max(1) as usize
    }

    /// <https://w3c.github.io/webtransport/#writedatagrams>
    ///
    /// Queue a datagram for sending. Returns it when the queue is full: its write then waits,
    /// see [`Self::block_outgoing`].
    pub(crate) fn enqueue_outgoing(&self, datagram: Vec<u8>) -> Result<(), Vec<u8>> {
        // A datagram does not overtake the ones that are already waiting for room.
        if !self.outgoing_has_room() || !self.outgoing_blocked.borrow().is_empty() {
            return Err(datagram);
        }
        self.outgoing_queue
            .borrow_mut()
            .push_back((datagram, Instant::now()));
        Ok(())
    }

    /// Hold a datagram whose write is pending as operation `id` until the queue has room.
    pub(crate) fn block_outgoing(&self, id: u64, datagram: Vec<u8>) {
        self.outgoing_blocked
            .borrow_mut()
            .push_back((id, datagram, Instant::now()));
    }

    /// Move the datagram that has been held longest into the queue if there is room now, and
    /// return the id of its pending operation, which is then complete.
    pub(crate) fn admit_blocked_outgoing(&self) -> Option<u64> {
        if !self.outgoing_has_room() {
            return None;
        }
        let (id, datagram, written) = self.outgoing_blocked.borrow_mut().pop_front()?;
        self.outgoing_queue
            .borrow_mut()
            .push_back((datagram, written));
        Some(id)
    }

    /// <https://w3c.github.io/webtransport/#senddatagrams>
    ///
    /// Take the next datagram to send, dropping those that waited longer than
    /// `outgoingMaxAge`. Returns `None` while one is still with the transport.
    pub(crate) fn dequeue_outgoing(&self) -> Option<Vec<u8>> {
        if self.outgoing_in_flight.get() {
            return None;
        }
        let max_age = Duration::try_from_secs_f64(self.outgoing_max_age.get() / 1000.0)
            .unwrap_or(Duration::MAX);
        let mut queue = self.outgoing_queue.borrow_mut();
        while let Some((datagram, written)) = queue.pop_front() {
            if written.elapsed() <= max_age {
                self.outgoing_in_flight.set(true);
                return Some(datagram);
            }
        }
        None
    }

    /// The transport reported the datagram it had as sent, or as dropped.
    pub(crate) fn outgoing_sent(&self) {
        self.outgoing_in_flight.set(false);
    }

    /// Forget the datagrams that were not sent, as the session is over.
    fn clear_outgoing(&self) {
        self.outgoing_queue.borrow_mut().clear();
        self.outgoing_blocked.borrow_mut().clear();
    }

    /// The writables, taken out of the set as the cleanup of the transport does.
    fn take_writables(&self) -> Vec<DomRoot<WebTransportDatagramsWritable>> {
        self.writables
            .borrow_mut()
            .drain(..)
            .map(|writable| DomRoot::from_ref(&*writable))
            .collect()
    }

    /// Error both sides, as when the session fails.
    pub(crate) fn error(&self, cx: &mut JSContext, global: &GlobalScope, error: HandleValue) {
        self.incoming_queue.borrow_mut().clear();
        self.clear_outgoing();
        for writable in self.take_writables() {
            if let Some(controller) = writable.upcast::<WritableStream>().get_controller() {
                controller.error_if_needed(cx, error, global);
            }
        }
        if self.readable.has_byte_controller() {
            self.readable.get_byte_controller().error(cx, error);
        } else {
            self.readable.get_default_controller().error(cx, error);
        }
    }

    /// The session ended in an orderly way: error the writables with `error` and close the
    /// readable side.
    pub(crate) fn close(&self, cx: &mut JSContext, global: &GlobalScope, error: HandleValue) {
        self.incoming_queue.borrow_mut().clear();
        self.clear_outgoing();
        for writable in self.take_writables() {
            if let Some(controller) = writable.upcast::<WritableStream>().get_controller() {
                controller.error_if_needed(cx, error, global);
            }
        }
        if self.readable.is_readable() {
            self.readable.controller_close_native(cx);
        }
    }
}

impl WebTransportDatagramDuplexStreamMethods<crate::DomTypeHolder>
    for WebTransportDatagramDuplexStream
{
    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-createwritable>
    fn CreateWritable(
        &self,
        cx: &mut JSContext,
        _options: &WebTransportSendOptions,
    ) -> Fallible<DomRoot<WebTransportDatagramsWritable>> {
        // If transport.[[State]] is "closed" or "failed", throw an InvalidStateError.
        if self.transport.is_closed_or_failed() {
            return Err(Error::InvalidState(Some(
                "The WebTransport session is closed".into(),
            )));
        }
        // Return the result of creating a WebTransportDatagramsWritable with transport,
        // sendGroup and sendOrder.
        let writable = WebTransportDatagramsWritable::new(cx, &self.global(), &self.transport)?;
        self.writables.borrow_mut().push(Dom::from_ref(&*writable));
        Ok(writable)
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-readable>
    fn Readable(&self) -> DomRoot<ReadableStream> {
        self.readable()
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-maxdatagramsize>
    fn MaxDatagramSize(&self) -> u32 {
        self.max_datagram_size.get()
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-incomingmaxage>
    fn GetIncomingMaxAge(&self) -> Option<f64> {
        self.incoming_max_age.get()
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-incomingmaxage>
    fn SetIncomingMaxAge(&self, value: Option<f64>) -> ErrorResult {
        self.incoming_max_age.set(match value {
            // If value is negative or NaN, throw a RangeError.
            Some(value) if value.is_nan() || value < 0.0 => {
                return Err(Error::Range(
                    c"incomingMaxAge must not be negative or NaN".to_owned(),
                ));
            },
            // If value is 0, set value to null.
            Some(0.0) => None,
            other => other,
        });
        Ok(())
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-outgoingmaxage>
    fn OutgoingMaxAge(&self) -> f64 {
        self.outgoing_max_age.get()
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-outgoingmaxage>
    fn SetOutgoingMaxAge(&self, value: f64) -> ErrorResult {
        // If value is negative, 0, or NaN, throw a RangeError.
        if value.is_nan() || value <= 0.0 {
            return Err(Error::Range(c"outgoingMaxAge must be positive".to_owned()));
        }
        self.outgoing_max_age.set(value);
        Ok(())
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-incomingmaxbuffereddatagrams>
    fn IncomingMaxBufferedDatagrams(&self) -> u32 {
        self.incoming_max_buffered_datagrams.get()
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-incomingmaxbuffereddatagrams>
    fn SetIncomingMaxBufferedDatagrams(&self, value: u32) {
        // If value is < 1, set value to 1.
        self.incoming_max_buffered_datagrams.set(value.max(1));
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-outgoingmaxbuffereddatagrams>
    fn OutgoingMaxBufferedDatagrams(&self) -> u32 {
        self.outgoing_max_buffered_datagrams.get()
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransportdatagramduplexstream-outgoingmaxbuffereddatagrams>
    fn SetOutgoingMaxBufferedDatagrams(&self, value: u32) {
        // If value is < 1, set value to 1.
        self.outgoing_max_buffered_datagrams.set(value.max(1));
    }
}
