/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use content_security_policy as csp;
use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::{ConversionResult, FromJSValConvertible};
use js::jsval::UndefinedValue;
use js::rust::{HandleObject, HandleValue};
use rustc_hash::FxHashMap;
use script_bindings::cell::DomRefCell;
use script_bindings::conversions::root_from_handlevalue;
use script_bindings::reflector::{Reflector, reflect_weak_referenceable_dom_object_with_proto};
use servo_url::ServoUrl;

use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::QueuingStrategyBinding::QueuingStrategy;
use crate::dom::bindings::codegen::Bindings::ReadableStreamBinding::ReadableStreamType;
use crate::dom::bindings::codegen::Bindings::WebTransportBinding::{
    WebTransportCloseInfo, WebTransportCongestionControl, WebTransportMethods, WebTransportOptions,
    WebTransportReliabilityMode, WebTransportSendStreamOptions,
};
use crate::dom::bindings::codegen::Bindings::WebTransportErrorBinding::WebTransportErrorSource;
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::conversions::ToJSValConvertible;
use crate::dom::bindings::error::{Error, ErrorToJsval, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::USVString;
use crate::dom::csp::GlobalCspReporting;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::stream::countqueuingstrategy::extract_size_algorithm;
use crate::dom::stream::readablestream::ReadableStream;
use crate::dom::stream::readablestreamdefaultcontroller::ReadableStreamDefaultController;
use crate::dom::stream::underlyingsourcecontainer::UnderlyingSourceType;
use crate::dom::stream::writablestream::WritableStream;
use crate::dom::webtransport::backend::{
    WebTransportConnectRequest, WebTransportEventSink, WebTransportSendCallback,
    WebTransportSession, WebTransportSessionEvent, webtransport_backend,
};
use crate::dom::webtransport::webtransportbidirectionalstream::WebTransportBidirectionalStream;
use crate::dom::webtransport::webtransportdatagramduplexstream::WebTransportDatagramDuplexStream;
use crate::dom::webtransport::webtransporterror::WebTransportError;
use crate::dom::webtransport::webtransportreceivestream::WebTransportReceiveStream;
use crate::dom::webtransport::webtransportsendstream::WebTransportSendStream;
use crate::realms::enter_auto_realm;
use crate::tasks::task_source::SendableTaskSource;

/// The longest close reason sent to the peer, in bytes.
/// <https://w3c.github.io/webtransport/#dom-webtransport-close>
const MAX_CLOSE_REASON_BYTES: usize = 1024;

/// The most datagrams that may wait in the task queue for this object to handle them.
/// Datagrams are unreliable: while the script thread is too busy to keep up, the ones that
/// arrive over this limit are dropped instead of piling up without bound.
const MAX_QUEUED_DATAGRAM_EVENTS: usize = 128;

/// The most sessions, connecting or connected, one global may have. A page has no use for
/// more, and each costs the embedder's network process a UDP socket.
const MAX_SESSIONS_PER_GLOBAL: usize = 32;

/// What the page is told when a session cannot be established or is lost. The reason the
/// transport gives (which may say, for example, that a privacy rule blocked the host) stays
/// in the logs.
const SESSION_NOT_ESTABLISHED: &str = "The WebTransport session could not be established";
const SESSION_LOST: &str = "The WebTransport session was lost";

/// Which writable side of a session an underlying sink writes to.
#[derive(Clone, Copy, Debug, MallocSizeOf, PartialEq)]
pub(crate) enum WebTransportSink {
    /// The sending half of the stream with this transport-level id.
    Stream(u64),
    /// The session's datagrams.
    Datagrams,
}

/// <https://w3c.github.io/webtransport/#dom-webtransport-state-slot>
#[derive(Clone, Copy, Debug, JSTraceable, MallocSizeOf, PartialEq)]
enum State {
    Connecting,
    Connected,
    Closed,
    Failed,
}

/// A `createBidirectionalStream()` or `createUnidirectionalStream()` call made while the
/// session was still connecting.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct PendingStreamRequest {
    promise: TracedPromise,
    bidirectional: bool,
}

/// A write, close or datagram handed to the session whose outcome is not known yet.
/// <https://w3c.github.io/webtransport/#dom-webtransportsendstream-pendingoperation-slot>
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct PendingSend {
    promise: TracedPromise,
    #[no_trace]
    sink: WebTransportSink,
    /// Whether this operation ends the stream.
    fin: bool,
}

/// <https://w3c.github.io/webtransport/#web-transport>
#[dom_struct]
pub(crate) struct WebTransport {
    reflector_: Reflector,
    /// <https://w3c.github.io/webtransport/#dom-webtransport-state-slot>
    state: Cell<State>,
    /// <https://w3c.github.io/webtransport/#dom-webtransport-ready-slot>
    ready: TracedPromise,
    /// <https://w3c.github.io/webtransport/#dom-webtransport-closed-slot>
    closed: TracedPromise,
    /// <https://w3c.github.io/webtransport/#dom-webtransport-draining-slot>
    draining: TracedPromise,
    /// <https://w3c.github.io/webtransport/#dom-webtransport-datagrams-slot>
    datagrams: MutNullableDom<WebTransportDatagramDuplexStream>,
    /// <https://w3c.github.io/webtransport/#dom-webtransport-incomingbidirectionalstreams-slot>
    incoming_bidirectional_streams: MutNullableDom<ReadableStream>,
    /// <https://w3c.github.io/webtransport/#dom-webtransport-incomingunidirectionalstreams-slot>
    incoming_unidirectional_streams: MutNullableDom<ReadableStream>,
    /// <https://w3c.github.io/webtransport/#dom-webtransport-sendstreams-slot>
    send_streams: DomRefCell<FxHashMap<u64, Dom<WebTransportSendStream>>>,
    /// <https://w3c.github.io/webtransport/#dom-webtransport-receivestreams-slot>
    receive_streams: DomRefCell<FxHashMap<u64, Dom<WebTransportReceiveStream>>>,
    /// Stream requests waiting for the session to be established.
    pending_stream_requests: DomRefCell<Vec<PendingStreamRequest>>,
    /// Bidirectional streams the peer opened that the page has not pulled out of
    /// `incomingBidirectionalStreams` yet. The transport only announces streams within the
    /// credit it was granted, which bounds this queue.
    pending_incoming_bidirectional: DomRefCell<VecDeque<Dom<WebTransportBidirectionalStream>>>,
    /// The same for `incomingUnidirectionalStreams`.
    pending_incoming_unidirectional: DomRefCell<VecDeque<Dom<WebTransportReceiveStream>>>,
    /// Whether `incomingBidirectionalStreams` asked for a stream while none was waiting.
    incoming_bidirectional_pull_pending: Cell<bool>,
    /// The same for `incomingUnidirectionalStreams`.
    incoming_unidirectional_pull_pending: Cell<bool>,
    /// The number of datagram events queued for this object and not handled yet.
    #[no_trace]
    #[conditional_malloc_size_of]
    queued_datagram_events: Arc<AtomicUsize>,
    /// Operations handed to the session and not yet acknowledged, by operation id.
    pending_sends: DomRefCell<FxHashMap<u64, PendingSend>>,
    next_send_id: Cell<u64>,
    /// <https://w3c.github.io/webtransport/#dom-webtransport-session-slot>
    #[no_trace]
    #[ignore_malloc_size_of = "Embedder-provided trait object"]
    session: RefCell<Option<Box<dyn WebTransportSession>>>,
}

impl WebTransport {
    fn new_inherited(
        ready: &RootedPromise,
        closed: &RootedPromise,
        draining: &RootedPromise,
    ) -> Self {
        Self {
            reflector_: Reflector::new(),
            state: Cell::new(State::Connecting),
            ready: ready.to_traced(),
            closed: closed.to_traced(),
            draining: draining.to_traced(),
            datagrams: Default::default(),
            incoming_bidirectional_streams: Default::default(),
            incoming_unidirectional_streams: Default::default(),
            send_streams: DomRefCell::new(FxHashMap::default()),
            receive_streams: DomRefCell::new(FxHashMap::default()),
            pending_stream_requests: Default::default(),
            pending_incoming_bidirectional: Default::default(),
            pending_incoming_unidirectional: Default::default(),
            incoming_bidirectional_pull_pending: Cell::new(false),
            incoming_unidirectional_pull_pending: Cell::new(false),
            queued_datagram_events: Arc::new(AtomicUsize::new(0)),
            pending_sends: DomRefCell::new(FxHashMap::default()),
            next_send_id: Cell::new(0),
            session: RefCell::new(None),
        }
    }

    pub(crate) fn is_closed_or_failed(&self) -> bool {
        matches!(self.state.get(), State::Closed | State::Failed)
    }

    fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        byte_datagrams: bool,
    ) -> Fallible<DomRoot<Self>> {
        let ready = Promise::new(cx, global);
        let closed = Promise::new(cx, global);
        let draining = Promise::new(cx, global);
        let transport = reflect_weak_referenceable_dom_object_with_proto(
            cx,
            Rc::new(Self::new_inherited(&ready, &closed, &draining)),
            global,
            proto,
        );
        // Let incomingDatagrams and outgoingDatagrams be the two sides of datagrams.
        let datagrams =
            WebTransportDatagramDuplexStream::new(cx, global, &transport, byte_datagrams)?;
        transport.datagrams.set(Some(&datagrams));
        // Let incomingBidirectionalStreams and incomingUnidirectionalStreams be new
        // ReadableStreams, set up with pullAlgorithm set to pullBidirectionalStreamAlgorithm
        // (pullUnidirectionalStreamAlgorithm), and highWaterMark set to 0.
        for bidirectional in [true, false] {
            let incoming = ReadableStream::new_with_proto(cx, global, None);
            let size_algorithm = extract_size_algorithm(cx, &QueuingStrategy::empty());
            let controller = ReadableStreamDefaultController::new(
                cx,
                global,
                UnderlyingSourceType::WebTransportIncomingStreams(&transport, bidirectional),
                0.0,
                size_algorithm,
            );
            controller.setup(cx, &incoming)?;
            if bidirectional {
                transport
                    .incoming_bidirectional_streams
                    .set(Some(&incoming));
            } else {
                transport
                    .incoming_unidirectional_streams
                    .set(Some(&incoming));
            }
        }
        global.track_webtransport(&transport);
        Ok(transport)
    }

    /// A sink that forwards the session's events to this object on the networking task source.
    fn event_sink(&self, global: &GlobalScope) -> WebTransportEventSink {
        let target = Mutex::new((
            Trusted::new(self),
            global.task_manager().networking_task_source().to_sendable(),
        ));
        let queued_datagrams = self.queued_datagram_events.clone();
        Box::new(move |event| {
            let Ok(guard) = target.lock() else {
                return;
            };
            let is_datagram = matches!(event, WebTransportSessionEvent::Datagram(_));
            if is_datagram &&
                queued_datagrams.fetch_add(1, Ordering::AcqRel) >= MAX_QUEUED_DATAGRAM_EVENTS
            {
                // The script thread is not keeping up: drop the datagram.
                queued_datagrams.fetch_sub(1, Ordering::AcqRel);
                return;
            }
            let transport = guard.0.clone();
            let queued_datagrams = queued_datagrams.clone();
            guard.1.queue(task!(webtransport_session_event: move |cx| {
                if is_datagram {
                    queued_datagrams.fetch_sub(1, Ordering::AcqRel);
                }
                transport.root().handle_event(cx, event);
            }));
        })
    }

    /// Queue a task that fails the session, for failures found before a session exists.
    /// `message` is shown to the page: it must only say what the page could know anyway.
    fn queue_failure(&self, global: &GlobalScope, message: String) {
        let transport = Trusted::new(self);
        global.task_manager().networking_task_source().queue(
            task!(webtransport_connect_failed: move |cx| {
                transport.root().fail(cx, &message);
            }),
        );
    }

    /// <https://w3c.github.io/webtransport/#initialize-webtransport-over-http>
    fn connect(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        url: ServoUrl,
        server_certificate_hashes: Vec<[u8; 32]>,
        has_unusable_hashes_only: bool,
    ) {
        // If the page asked for certificate pinning and none of the digests can be checked,
        // no certificate can match. Falling back to the Web PKI here would silently drop
        // the pinning the page asked for.
        if has_unusable_hashes_only {
            return self.queue_failure(
                global,
                "None of the serverCertificateHashes can be verified".to_owned(),
            );
        }

        // Run "should request be blocked by Content Security Policy?" for the session
        // request. It has an empty destination, so connect-src governs it.
        let csp_request = csp::Request {
            url: url.clone().into_url(),
            current_url: url.clone().into_url(),
            origin: global.origin().immutable().clone().into_url_origin(),
            redirect_count: 0,
            destination: csp::Destination::None,
            initiator: csp::Initiator::None,
            nonce: String::new(),
            integrity_metadata: String::new(),
            parser_metadata: csp::ParserMetadata::None,
        };
        if let Some(csp_list) = global.policy_container().csp_list.as_ref() {
            let (result, violations) = csp_list.should_request_be_blocked(&csp_request);
            if !violations.is_empty() {
                global.report_csp_violations(cx, violations, None, None);
            }
            if result == csp::CheckResult::Blocked {
                return self.queue_failure(
                    global,
                    "Refused to connect: blocked by Content Security Policy".to_owned(),
                );
            }
        }

        // This object is already among the global's live sessions.
        if global.live_webtransport_count() > MAX_SESSIONS_PER_GLOBAL {
            return self.queue_failure(
                global,
                "Too many WebTransport sessions in this context".to_owned(),
            );
        }

        let Some(backend) = webtransport_backend() else {
            return self.queue_failure(
                global,
                "WebTransport is not available: the embedder provides no transport".to_owned(),
            );
        };
        let request = WebTransportConnectRequest {
            url: url.into_string(),
            top_level_url: global.top_level_creation_url().map(ServoUrl::into_string),
            origin: global
                .origin()
                .immutable()
                .ascii_serialization()
                .into_owned(),
            webview_id: global.webview_id(),
            server_certificate_hashes,
        };
        let session = backend.connect(request, self.event_sink(global));
        *self.session.borrow_mut() = Some(session);
    }

    /// Create a `WebTransportError` for this object's realm.
    fn new_error(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        message: &str,
        source: WebTransportErrorSource,
        stream_error_code: Option<u32>,
        rval: js::rust::MutableHandleValue,
    ) {
        let error = WebTransportError::new(cx, global, message, source, stream_error_code);
        error.to_jsval(cx, rval);
    }

    /// Fail the session with a `WebTransportError` that carries `message`.
    fn fail(&self, cx: &mut JSContext, message: &str) {
        let global = self.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();
        if matches!(self.state.get(), State::Closed | State::Failed) {
            return;
        }
        rooted!(&in(cx) let mut error = UndefinedValue());
        self.new_error(
            cx,
            &global,
            message,
            WebTransportErrorSource::Session,
            None,
            error.handle_mut(),
        );
        self.cleanup(cx, &global, error.handle(), None);
    }

    /// React to something the session reported.
    fn handle_event(&self, cx: &mut JSContext, event: WebTransportSessionEvent) {
        let global = self.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();
        if matches!(self.state.get(), State::Closed | State::Failed) {
            return;
        }
        match event {
            WebTransportSessionEvent::Opened { max_datagram_size } => {
                if self.state.get() != State::Connecting {
                    return;
                }
                // Set transport.[[State]] to "connected" and resolve transport.[[Ready]].
                self.state.set(State::Connected);
                if let Some(datagrams) = self.datagrams.get() {
                    datagrams.set_max_datagram_size(max_datagram_size);
                }
                self.ready.root(cx).resolve_native(cx, &());
                for (promise, bidirectional) in self.take_pending_stream_requests(cx) {
                    self.create_stream(cx, &global, &promise, bidirectional);
                }
            },
            WebTransportSessionEvent::Datagram(datagram) => {
                if self.state.get() == State::Connected &&
                    let Some(datagrams) = self.datagrams.get()
                {
                    datagrams.receive(cx, datagram);
                }
            },
            WebTransportSessionEvent::IncomingStream {
                stream_id,
                bidirectional,
            } => self.handle_incoming_stream(cx, &global, stream_id, bidirectional),
            WebTransportSessionEvent::StreamData {
                stream_id,
                data,
                fin,
            } => {
                let stream = self
                    .receive_streams
                    .borrow()
                    .get(&stream_id)
                    .map(|stream| DomRoot::from_ref(&**stream));
                let Some(stream) = stream else {
                    return;
                };
                // The bytes wait in the stream until the page reads them. Credit goes back
                // to the transport for what a waiting read took at once.
                let handed_over = stream.receive(cx, data, fin);
                self.after_receive_stream_progress(stream_id, &stream, handed_over);
            },
            WebTransportSessionEvent::StreamReset { stream_id, code } => {
                let Some(stream) = self.remove_receive_stream(stream_id) else {
                    return;
                };
                rooted!(&in(cx) let mut error = UndefinedValue());
                self.new_error(
                    cx,
                    &global,
                    "The peer aborted the stream",
                    WebTransportErrorSource::Stream,
                    Some(code),
                    error.handle_mut(),
                );
                stream.discard_buffered();
                stream
                    .upcast::<ReadableStream>()
                    .get_byte_controller()
                    .error(cx, error.handle());
            },
            WebTransportSessionEvent::StreamStopped { stream_id, code } => {
                // Root the stream before it leaves the traced map.
                let stream = self
                    .send_streams
                    .borrow()
                    .get(&stream_id)
                    .map(|stream| DomRoot::from_ref(&**stream));
                self.send_streams.borrow_mut().remove(&stream_id);
                let Some(stream) = stream else {
                    return;
                };
                rooted!(&in(cx) let mut error = UndefinedValue());
                self.new_error(
                    cx,
                    &global,
                    "The peer stopped reading the stream",
                    WebTransportErrorSource::Stream,
                    Some(code),
                    error.handle_mut(),
                );
                self.reject_pending_sends(
                    cx,
                    Some(WebTransportSink::Stream(stream_id)),
                    error.handle(),
                );
                if let Some(controller) = stream.upcast::<WritableStream>().get_controller() {
                    controller.error_if_needed(cx, error.handle(), &global);
                }
            },
            WebTransportSessionEvent::Closed { code, reason } => {
                rooted!(&in(cx) let mut error = UndefinedValue());
                self.new_error(
                    cx,
                    &global,
                    "The WebTransport session was closed by the peer",
                    WebTransportErrorSource::Session,
                    None,
                    error.handle_mut(),
                );
                if self.state.get() == State::Connecting {
                    // A session that ends before it is established has failed.
                    self.cleanup(cx, &global, error.handle(), None);
                } else {
                    self.cleanup(cx, &global, error.handle(), Some((code, reason)));
                }
            },
            WebTransportSessionEvent::Failed { message } => {
                // The transport's reason is not for the page.
                log::warn!("WebTransport session failed: {message}");
                let message = if self.state.get() == State::Connecting {
                    SESSION_NOT_ESTABLISHED
                } else {
                    SESSION_LOST
                };
                rooted!(&in(cx) let mut error = UndefinedValue());
                self.new_error(
                    cx,
                    &global,
                    message,
                    WebTransportErrorSource::Session,
                    None,
                    error.handle_mut(),
                );
                self.cleanup(cx, &global, error.handle(), None);
            },
        }
    }

    /// Return credit to the transport for `handed_over` bytes of a receive stream that the
    /// page took, and forget the stream once all of it was delivered.
    fn after_receive_stream_progress(
        &self,
        stream_id: u64,
        stream: &WebTransportReceiveStream,
        handed_over: usize,
    ) {
        if stream.is_finished() {
            self.receive_streams.borrow_mut().remove(&stream_id);
        } else if handed_over > 0 &&
            let Some(session) = self.session.borrow().as_ref()
        {
            session.grant_stream_credit(stream_id, handed_over.try_into().unwrap_or(u32::MAX));
        }
    }

    /// The pull algorithm of a receive stream.
    /// <https://w3c.github.io/webtransport/#webtransportreceivestream-create>
    pub(crate) fn pull_receive_stream(&self, cx: &mut JSContext, stream_id: u64) {
        let stream = self
            .receive_streams
            .borrow()
            .get(&stream_id)
            .map(|stream| DomRoot::from_ref(&**stream));
        if let Some(stream) = stream {
            let handed_over = stream.pull(cx);
            self.after_receive_stream_progress(stream_id, &stream, handed_over);
        }
    }

    /// The pull algorithm of `incomingBidirectionalStreams` and of
    /// `incomingUnidirectionalStreams`: hand the page the next stream the peer opened, or
    /// remember that it is waiting for one.
    /// <https://w3c.github.io/webtransport/#pullbidirectionalstream>
    /// <https://w3c.github.io/webtransport/#pullunidirectionalstream>
    pub(crate) fn pull_incoming_stream(&self, cx: &mut JSContext, bidirectional: bool) {
        let (incoming, pull_pending) = if bidirectional {
            (
                self.incoming_bidirectional_streams.get(),
                &self.incoming_bidirectional_pull_pending,
            )
        } else {
            (
                self.incoming_unidirectional_streams.get(),
                &self.incoming_unidirectional_pull_pending,
            )
        };
        let Some(incoming) = incoming.filter(|incoming| incoming.is_readable()) else {
            return;
        };
        rooted!(&in(cx) let mut chunk = UndefinedValue());
        // The stream is rooted before it leaves the traced queue.
        let found = if bidirectional {
            let stream = self
                .pending_incoming_bidirectional
                .borrow()
                .front()
                .map(|stream| DomRoot::from_ref(&**stream));
            self.pending_incoming_bidirectional.borrow_mut().pop_front();
            stream.map(|stream| stream.to_jsval(cx, chunk.handle_mut()))
        } else {
            let stream = self
                .pending_incoming_unidirectional
                .borrow()
                .front()
                .map(|stream| DomRoot::from_ref(&**stream));
            self.pending_incoming_unidirectional
                .borrow_mut()
                .pop_front();
            stream.map(|stream| stream.to_jsval(cx, chunk.handle_mut()))
        };
        if found.is_none() {
            pull_pending.set(true);
            return;
        }
        pull_pending.set(false);
        let _ = incoming
            .get_default_controller()
            .enqueue(cx, chunk.handle());
        // The page took a stream: the transport may announce one more.
        if let Some(session) = self.session.borrow().as_ref() {
            session.grant_incoming_stream_credit(bidirectional, 1);
        }
    }

    /// The peer opened a stream: wrap it and queue it for the matching incoming stream.
    fn handle_incoming_stream(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        stream_id: u64,
        bidirectional: bool,
    ) {
        if self.state.get() != State::Connected {
            return;
        }
        let Ok(receive) = WebTransportReceiveStream::new(cx, global, self, stream_id) else {
            return;
        };
        self.receive_streams
            .borrow_mut()
            .insert(stream_id, Dom::from_ref(&*receive));
        let pull_pending = if bidirectional {
            let Ok(send) = WebTransportSendStream::new(cx, global, self, stream_id) else {
                return;
            };
            self.send_streams
                .borrow_mut()
                .insert(stream_id, Dom::from_ref(&*send));
            let stream = WebTransportBidirectionalStream::new(cx, global, &receive, &send);
            self.pending_incoming_bidirectional
                .borrow_mut()
                .push_back(Dom::from_ref(&*stream));
            self.incoming_bidirectional_pull_pending.get()
        } else {
            self.pending_incoming_unidirectional
                .borrow_mut()
                .push_back(Dom::from_ref(&*receive));
            self.incoming_unidirectional_pull_pending.get()
        };
        // If the page is waiting for a stream, hand it over now.
        if pull_pending {
            self.pull_incoming_stream(cx, bidirectional);
        }
    }

    /// Open an outgoing stream on the established session and resolve `promise` with it.
    /// <https://w3c.github.io/webtransport/#dom-webtransport-createbidirectionalstream>
    fn create_stream(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        promise: &RootedPromise,
        bidirectional: bool,
    ) {
        let stream_id = match self.session.borrow().as_ref() {
            Some(session) if self.state.get() == State::Connected => {
                session.open_stream(bidirectional)
            },
            _ => {
                return promise.reject_error(
                    cx,
                    Error::InvalidState(Some("The WebTransport session is not open".into())),
                );
            },
        };
        let send = match WebTransportSendStream::new(cx, global, self, stream_id) {
            Ok(send) => send,
            Err(error) => return promise.reject_error(cx, error),
        };
        self.send_streams
            .borrow_mut()
            .insert(stream_id, Dom::from_ref(&*send));
        if !bidirectional {
            return promise.resolve_native(cx, &send);
        }
        let receive = match WebTransportReceiveStream::new(cx, global, self, stream_id) {
            Ok(receive) => receive,
            Err(error) => return promise.reject_error(cx, error),
        };
        self.receive_streams
            .borrow_mut()
            .insert(stream_id, Dom::from_ref(&*receive));
        let stream = WebTransportBidirectionalStream::new(cx, global, &receive, &send);
        promise.resolve_native(cx, &stream);
    }

    /// The steps shared by `createBidirectionalStream()` and `createUnidirectionalStream()`.
    fn request_stream(&self, cx: &mut JSContext, bidirectional: bool) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);
        match self.state.get() {
            // If transport.[[State]] is "closed" or "failed", return a new rejected promise
            // with an InvalidStateError.
            State::Closed | State::Failed => promise.reject_error(
                cx,
                Error::InvalidState(Some("The WebTransport session is closed".into())),
            ),
            // Wait for the session to be established.
            State::Connecting => {
                self.pending_stream_requests
                    .borrow_mut()
                    .push(PendingStreamRequest {
                        promise: promise.to_traced(),
                        bidirectional,
                    })
            },
            State::Connected => self.create_stream(cx, &global, &promise, bidirectional),
        }
        promise
    }

    /// Reject the pending operations of `sink`, or all of them when `sink` is `None`.
    fn reject_pending_sends(
        &self,
        cx: &mut JSContext,
        sink: Option<WebTransportSink>,
        error: HandleValue,
    ) {
        let rejected: Vec<RootedPromise> = {
            let mut pending = self.pending_sends.borrow_mut();
            let ids: Vec<u64> = pending
                .iter()
                .filter(|(_, send)| sink.is_none_or(|sink| send.sink == sink))
                .map(|(id, _)| *id)
                .collect();
            ids.iter()
                .filter_map(|id| pending.remove(id))
                .map(|send| send.promise.root(cx))
                .collect()
        };
        for promise in rejected {
            promise.reject(cx, error);
        }
    }

    /// <https://w3c.github.io/webtransport/#webtransport-cleanup>
    fn cleanup(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        error: HandleValue,
        close_info: Option<(u32, String)>,
    ) {
        // Let sendStreams and receiveStreams be copies of the transport's sets, and empty
        // the sets.
        let send_streams: Vec<DomRoot<WebTransportSendStream>> = self
            .send_streams
            .borrow_mut()
            .drain()
            .map(|(_, stream)| DomRoot::from_ref(&*stream))
            .collect();
        let receive_streams: Vec<DomRoot<WebTransportReceiveStream>> = self
            .receive_streams
            .borrow_mut()
            .drain()
            .map(|(_, stream)| DomRoot::from_ref(&*stream))
            .collect();

        // If closeInfo is given, set transport.[[State]] to "closed". Otherwise, set it to
        // "failed".
        self.state.set(if close_info.is_some() {
            State::Closed
        } else {
            State::Failed
        });
        // Release the session. A session that is still connecting is aborted by this.
        self.session.borrow_mut().take();

        // For each stream in sendStreams: if it has a pending operation, reject it with
        // error; then error the stream with error.
        self.reject_pending_sends(cx, None, error);
        for stream in send_streams {
            if let Some(controller) = stream.upcast::<WritableStream>().get_controller() {
                controller.error_if_needed(cx, error, global);
            }
        }
        // For each stream in receiveStreams, error the stream with error.
        self.pending_incoming_bidirectional.borrow_mut().clear();
        self.pending_incoming_unidirectional.borrow_mut().clear();
        for stream in receive_streams {
            stream.discard_buffered();
            stream
                .upcast::<ReadableStream>()
                .get_byte_controller()
                .error(cx, error);
        }
        for (promise, _) in self.take_pending_stream_requests(cx) {
            promise.reject_error(
                cx,
                Error::InvalidState(Some("The WebTransport session is closed".into())),
            );
        }

        let ready = self.ready.root(cx);
        let closed = self.closed.root(cx);
        let incoming_streams = [
            self.incoming_bidirectional_streams.get(),
            self.incoming_unidirectional_streams.get(),
        ];
        match close_info {
            Some((code, reason)) => {
                // Resolve closed with closeInfo.
                let info = WebTransportCloseInfo {
                    closeCode: code,
                    reason: USVString(reason),
                };
                closed.resolve_native(cx, &info);
                // Close incomingBidirectionalStreams and incomingUnidirectionalStreams.
                for incoming in incoming_streams.into_iter().flatten() {
                    if incoming.is_readable() {
                        incoming.controller_close_native(cx);
                    }
                }
                // Close the datagram streams.
                if let Some(datagrams) = self.datagrams.get() {
                    datagrams.close(cx, global, error);
                }
            },
            None => {
                // Reject closed with error, and set closed.[[PromiseIsHandled]] to true.
                closed.reject(cx, error);
                closed.set_promise_is_handled(cx);
                // Reject ready with error, and set ready.[[PromiseIsHandled]] to true.
                ready.reject(cx, error);
                ready.set_promise_is_handled(cx);
                // Error incomingBidirectionalStreams and incomingUnidirectionalStreams.
                for incoming in incoming_streams.into_iter().flatten() {
                    incoming.get_default_controller().error(cx, error);
                }
                // Error the datagram streams.
                if let Some(datagrams) = self.datagrams.get() {
                    datagrams.error(cx, global, error);
                }
            },
        }
    }

    /// Release the session when the global goes away.
    /// <https://w3c.github.io/webtransport/#web-transport-context-cleanup-steps>
    pub(crate) fn context_cleanup(&self) {
        if matches!(self.state.get(), State::Closed | State::Failed) {
            return;
        }
        self.state.set(State::Failed);
        if let Some(session) = self.session.borrow_mut().take() {
            session.close(0, String::new());
        }
    }

    /// <https://w3c.github.io/webtransport/#senddatagrams>
    ///
    /// Hand the next queued datagram to the session, one at a time, and complete the write
    /// that was waiting for room in the queue.
    fn send_datagrams(&self, cx: &mut JSContext) {
        let Some(datagrams) = self.datagrams.get() else {
            return;
        };
        loop {
            let admitted = datagrams.admit_blocked_outgoing();
            if let Some(id) = admitted {
                self.finish_pending_send(cx, id, Ok(()));
            }
            let Some(datagram) = datagrams.dequeue_outgoing() else {
                if admitted.is_some() {
                    continue;
                }
                break;
            };
            let session = self.session.borrow();
            let Some(session) = session.as_ref() else {
                datagrams.outgoing_sent();
                break;
            };
            let transport = Trusted::new(self);
            let task_source: SendableTaskSource = self
                .global()
                .task_manager()
                .networking_task_source()
                .to_sendable();
            // Datagrams are unreliable: one the session could not send is dropped.
            session.send_datagram(
                datagram,
                Box::new(move |_result| {
                    task_source.queue(task!(webtransport_datagram_sent: move |cx| {
                        let transport = transport.root();
                        if let Some(datagrams) = transport.datagrams.get() {
                            datagrams.outgoing_sent();
                        }
                        transport.send_datagrams(cx);
                    }));
                }),
            );
        }
    }

    /// The steps a send stream adds to the abort signal of its controller.
    /// <https://w3c.github.io/webtransport/#webtransportsendstream-create>
    pub(crate) fn send_stream_abort_signaled(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        stream_id: u64,
        reason: HandleValue,
    ) {
        let sink = WebTransportSink::Stream(stream_id);
        // If stream.[[PendingOperation]] is null, abort these steps: the stream's abort
        // algorithm runs at once.
        let pending = self
            .pending_sends
            .borrow()
            .values()
            .any(|send| send.sink == sink);
        if !pending {
            return;
        }
        // Abort stream with reason, and reject the pending operation with reason. The write
        // or close that was pending no longer holds up the abort of the stream.
        let _ = self.sink_abort(cx, global, sink, reason);
    }

    /// Remember `promise` as a pending operation and return its id.
    fn add_pending_send(&self, promise: &RootedPromise, sink: WebTransportSink, fin: bool) -> u64 {
        let id = self.next_send_id.get();
        self.next_send_id.set(id + 1);
        self.pending_sends.borrow_mut().insert(
            id,
            PendingSend {
                promise: promise.to_traced(),
                sink,
                fin,
            },
        );
        id
    }

    /// Remember `promise` until the session reports the outcome of an operation, and
    /// return the callback that reports it.
    fn register_pending_send(
        &self,
        promise: &RootedPromise,
        sink: WebTransportSink,
        fin: bool,
    ) -> WebTransportSendCallback {
        let id = self.add_pending_send(promise, sink, fin);
        let transport = Trusted::new(self);
        let task_source: SendableTaskSource = self
            .global()
            .task_manager()
            .networking_task_source()
            .to_sendable();
        Box::new(move |result| {
            task_source.queue(task!(webtransport_send_done: move |cx| {
                transport.root().finish_pending_send(cx, id, result);
            }));
        })
    }

    /// Take the stream requests that wait for the session, with their promises rooted
    /// before they leave the traced list: settling one of them runs code that can trigger
    /// a collection, and nothing else may refer to the promises that are still to be
    /// settled.
    fn take_pending_stream_requests(&self, cx: &mut JSContext) -> Vec<(RootedPromise, bool)> {
        let pending = self
            .pending_stream_requests
            .borrow()
            .iter()
            .map(|request| (request.promise.root(cx), request.bidirectional))
            .collect();
        self.pending_stream_requests.borrow_mut().clear();
        pending
    }

    /// Remove a stream from transport.[[ReceiveStreams]], rooting it before it leaves the
    /// traced map.
    fn remove_receive_stream(&self, stream_id: u64) -> Option<DomRoot<WebTransportReceiveStream>> {
        let stream = self
            .receive_streams
            .borrow()
            .get(&stream_id)
            .map(|stream| DomRoot::from_ref(&**stream));
        self.receive_streams.borrow_mut().remove(&stream_id);
        stream
    }

    /// The session handed the bytes of a pending operation to the network, or failed to.
    fn finish_pending_send(&self, cx: &mut JSContext, id: u64, result: Result<(), String>) {
        // The promise is rooted before the operation leaves the traced map.
        let send = self
            .pending_sends
            .borrow()
            .get(&id)
            .map(|send| (send.promise.root(cx), send.sink, send.fin));
        let Some((promise, sink, fin)) = send else {
            // The operation was already rejected by an abort or by cleanup.
            return;
        };
        self.pending_sends.borrow_mut().remove(&id);
        let global = self.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();
        if fin && let WebTransportSink::Stream(stream_id) = sink {
            self.send_streams.borrow_mut().remove(&stream_id);
        }
        match (result, sink) {
            // Datagrams are unreliable: one that could not be sent is dropped, not an error.
            (Ok(()), _) | (Err(_), WebTransportSink::Datagrams) => promise.resolve_native(cx, &()),
            (Err(message), WebTransportSink::Stream(_)) => {
                // The transport's reason is not for the page.
                log::warn!("WebTransport stream write failed: {message}");
                rooted!(&in(cx) let mut error = UndefinedValue());
                self.new_error(
                    cx,
                    &global,
                    "The data could not be sent on the stream",
                    WebTransportErrorSource::Stream,
                    None,
                    error.handle_mut(),
                );
                promise.reject(cx, error.handle());
            },
        }
    }

    /// The error code to abort a stream with for `reason`: the `streamErrorCode` of a
    /// `WebTransportError`, and 0 for anything else.
    fn abort_code(cx: &mut JSContext, reason: HandleValue) -> u32 {
        root_from_handlevalue::<WebTransportError>(cx, reason)
            .ok()
            .and_then(|error| error.stream_error_code())
            .unwrap_or(0)
    }

    /// The write algorithm of a send stream and of the datagrams' writable side.
    /// <https://w3c.github.io/webtransport/#webtransportsendstream-write>
    /// <https://w3c.github.io/webtransport/#writedatagrams>
    pub(crate) fn sink_write(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        sink: WebTransportSink,
        chunk: HandleValue,
    ) -> RootedPromise {
        let promise = Promise::new(cx, global);
        // If chunk is not a BufferSource, return a promise rejected with a TypeError.
        let bytes = match ArrayBufferViewOrArrayBuffer::from_jsval(cx, chunk, ()) {
            Ok(ConversionResult::Success(source)) => {
                get_buffer_source_slice(&source, cx.no_gc()).to_vec()
            },
            _ => {
                promise.reject_error(
                    cx,
                    Error::Type(
                        c"The chunk is not an ArrayBuffer or an ArrayBufferView".to_owned(),
                    ),
                );
                return promise;
            },
        };
        let session = self.session.borrow();
        let Some(session) = session
            .as_ref()
            .filter(|_| self.state.get() == State::Connected)
        else {
            match sink {
                // A datagram written before the session is established, or after it has
                // ended, is dropped.
                WebTransportSink::Datagrams => promise.resolve_native(cx, &()),
                WebTransportSink::Stream(_) => promise.reject_error(
                    cx,
                    Error::InvalidState(Some("The WebTransport session is not open".into())),
                ),
            }
            return promise;
        };
        match sink {
            WebTransportSink::Datagrams => {
                // If the datagram is longer than the maximum datagram size, return a
                // promise resolved with undefined.
                let max = self.datagrams.get().map_or(0, |d| d.max_datagram_size());
                if bytes.len() > max as usize {
                    promise.resolve_native(cx, &());
                    return promise;
                }
                let Some(datagrams) = self.datagrams.get() else {
                    promise.resolve_native(cx, &());
                    return promise;
                };
                match datagrams.enqueue_outgoing(bytes) {
                    // The datagram is queued: the write is done.
                    Ok(()) => promise.resolve_native(cx, &()),
                    // The queue holds outgoingMaxBufferedDatagrams datagrams: the write
                    // stays pending until one of them is sent or expires.
                    Err(bytes) => {
                        let id = self.add_pending_send(&promise, sink, false);
                        datagrams.block_outgoing(id, bytes);
                    },
                }
                drop(session);
                self.send_datagrams(cx);
            },
            WebTransportSink::Stream(stream_id) => {
                let done = self.register_pending_send(&promise, sink, false);
                session.send_stream_data(stream_id, bytes, false, done);
            },
        }
        promise
    }

    /// The close algorithm of a send stream and of the datagrams' writable side.
    /// <https://w3c.github.io/webtransport/#webtransportsendstream-close>
    pub(crate) fn sink_close(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        sink: WebTransportSink,
    ) -> RootedPromise {
        let promise = Promise::new(cx, global);
        let WebTransportSink::Stream(stream_id) = sink else {
            promise.resolve_native(cx, &());
            return promise;
        };
        let session = self.session.borrow();
        let Some(session) = session
            .as_ref()
            .filter(|_| self.state.get() == State::Connected)
        else {
            promise.reject_error(
                cx,
                Error::InvalidState(Some("The WebTransport session is not open".into())),
            );
            return promise;
        };
        // Send STREAM with the FIN bit set, and resolve once it is handed to the network.
        let done = self.register_pending_send(&promise, sink, true);
        session.send_stream_data(stream_id, Vec::new(), true, done);
        promise
    }

    /// The abort algorithm of a send stream and of the datagrams' writable side.
    /// <https://w3c.github.io/webtransport/#webtransportsendstream-abort>
    pub(crate) fn sink_abort(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        sink: WebTransportSink,
        reason: HandleValue,
    ) -> RootedPromise {
        if let WebTransportSink::Stream(stream_id) = sink {
            // Remove stream from transport.[[SendStreams]].
            self.send_streams.borrow_mut().remove(&stream_id);
            // If stream.[[PendingOperation]] is not null, reject it with reason.
            self.reject_pending_sends(cx, Some(sink), reason);
            // Let code be reason's streamErrorCode if reason is a WebTransportError, and 0
            // otherwise. Send RESET_STREAM with code.
            let code = Self::abort_code(cx, reason);
            if let Some(session) = self.session.borrow().as_ref() {
                session.reset_stream(stream_id, code);
            }
        }
        Promise::new_resolved(cx, global, ())
    }

    /// The cancel algorithm of a receive stream.
    /// <https://w3c.github.io/webtransport/#webtransportreceivestream-cancel>
    pub(crate) fn cancel_receive_stream(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        stream_id: u64,
        reason: HandleValue,
    ) -> RootedPromise {
        // Remove stream from transport.[[ReceiveStreams]].
        if let Some(stream) = self.remove_receive_stream(stream_id) {
            stream.discard_buffered();
        }
        // Let code be reason's streamErrorCode if reason is a WebTransportError, and 0
        // otherwise. Send STOP_SENDING with code.
        let code = Self::abort_code(cx, reason);
        if let Some(session) = self.session.borrow().as_ref() {
            session.stop_sending(stream_id, code);
        }
        Promise::new_resolved(cx, global, ())
    }

    /// The pull algorithm of the datagrams' readable side.
    /// <https://w3c.github.io/webtransport/#pulldatagrams>
    pub(crate) fn pull_datagrams(&self, cx: &mut JSContext) {
        if let Some(datagrams) = self.datagrams.get() {
            datagrams.pull(cx);
        }
    }
}

impl WebTransportMethods<crate::DomTypeHolder> for WebTransport {
    /// <https://w3c.github.io/webtransport/#dom-webtransport-webtransport>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        url: USVString,
        options: &WebTransportOptions,
    ) -> Fallible<DomRoot<Self>> {
        // Let baseURL be this's relevant settings object's API base URL.
        // Let url be the URL record resulting from parsing url with baseURL.
        // If url is failure, throw a SyntaxError exception.
        let url = ServoUrl::parse_with_base(Some(&global.api_base_url()), &url.0)
            .map_err(|_| Error::Syntax(Some("The URL is not valid".into())))?;
        // If url's scheme is not https, throw a SyntaxError exception.
        if url.scheme() != "https" {
            return Err(Error::Syntax(Some(
                "The URL's scheme must be 'https'".into(),
            )));
        }
        // If url's fragment is not null, throw a SyntaxError exception.
        if url.fragment().is_some() {
            return Err(Error::Syntax(Some(
                "The URL must not have a fragment".into(),
            )));
        }
        // Let newConnection be "no" if options's allowPooling is true; otherwise
        // "yes-and-dedicated".
        // Let serverCertificateHashes be options's serverCertificateHashes.
        // If newConnection is "no" and serverCertificateHashes is not empty, then throw a
        // NotSupportedError exception.
        let hashes = &options.serverCertificateHashes;
        if options.allowPooling && !hashes.is_empty() {
            return Err(Error::NotSupported(Some(
                "serverCertificateHashes cannot be used with allowPooling".into(),
            )));
        }
        // <https://w3c.github.io/webtransport/#verify-a-certificate-hash>: only "sha-256"
        // is defined, and a SHA-256 digest is 32 bytes. Hashes of any other shape can
        // never match a certificate and are left out.
        let mut usable_hashes = Vec::new();
        for hash in hashes {
            if !hash.algorithm.str().eq_ignore_ascii_case("sha-256") {
                continue;
            }
            if let Ok(digest) =
                <[u8; 32]>::try_from(get_buffer_source_slice(&hash.value, cx.no_gc()))
            {
                usable_hashes.push(digest);
            }
        }
        let has_unusable_hashes_only = !hashes.is_empty() && usable_hashes.is_empty();

        // Let datagramsReadableType be options's datagramsReadableType.
        let byte_datagrams = options.datagramsReadableType == Some(ReadableStreamType::Bytes);
        let transport = WebTransport::new(cx, global, proto, byte_datagrams)?;
        transport.connect(cx, global, url, usable_hashes, has_unusable_hashes_only);
        Ok(transport)
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransport-ready>
    fn Ready(&self, cx: &JSContext) -> RootedPromise {
        self.ready.root(cx)
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransport-reliability>
    fn Reliability(&self) -> WebTransportReliabilityMode {
        match self.state.get() {
            State::Connecting => WebTransportReliabilityMode::Pending,
            // Sessions are only ever established over HTTP/3, which carries datagrams.
            _ => WebTransportReliabilityMode::Supports_unreliable,
        }
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransport-congestioncontrol>
    fn CongestionControl(&self) -> WebTransportCongestionControl {
        // The congestion control preference is a hint, and the transport does not act on
        // it. Report the algorithm in use, which is always the default one.
        WebTransportCongestionControl::Default
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransport-closed>
    fn Closed(&self, cx: &JSContext) -> RootedPromise {
        self.closed.root(cx)
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransport-draining>
    fn Draining(&self, cx: &JSContext) -> RootedPromise {
        self.draining.root(cx)
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransport-close>
    fn Close(&self, cx: &mut JSContext, close_info: &WebTransportCloseInfo) {
        let global = self.global();
        match self.state.get() {
            // If transport.[[State]] is "closed" or "failed", then abort these steps.
            State::Closed | State::Failed => {},
            // If transport.[[State]] is "connecting": let error be a WebTransportError
            // whose source is "session", and cleanup transport with error.
            State::Connecting => {
                rooted!(&in(cx) let mut error = UndefinedValue());
                self.new_error(
                    cx,
                    &global,
                    "The WebTransport session was closed before it was established",
                    WebTransportErrorSource::Session,
                    None,
                    error.handle_mut(),
                );
                self.cleanup(cx, &global, error.handle(), None);
            },
            State::Connected => {
                // Let reasonString be the maximal code unit prefix of closeInfo.reason
                // whose UTF-8 encoding is at most 1024 bytes long.
                let mut reason = close_info.reason.0.clone();
                if reason.len() > MAX_CLOSE_REASON_BYTES {
                    let mut end = MAX_CLOSE_REASON_BYTES;
                    while !reason.is_char_boundary(end) {
                        end -= 1;
                    }
                    reason.truncate(end);
                }
                // Terminate the session with closeInfo.closeCode and reasonString.
                if let Some(session) = self.session.borrow().as_ref() {
                    session.close(close_info.closeCode, reason.clone());
                }
                // Cleanup transport with AbortError and closeInfo.
                rooted!(&in(cx) let mut error = UndefinedValue());
                Error::Abort(Some("The WebTransport session is closed".into())).to_jsval(
                    cx,
                    &global,
                    error.handle_mut(),
                );
                self.cleanup(
                    cx,
                    &global,
                    error.handle(),
                    Some((close_info.closeCode, reason)),
                );
            },
        }
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransport-datagrams>
    fn Datagrams(&self) -> DomRoot<WebTransportDatagramDuplexStream> {
        self.datagrams
            .get()
            .expect("datagrams is set when the transport is created")
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransport-createbidirectionalstream>
    fn CreateBidirectionalStream(
        &self,
        cx: &mut JSContext,
        _options: &WebTransportSendStreamOptions,
    ) -> RootedPromise {
        self.request_stream(cx, true)
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransport-incomingbidirectionalstreams>
    fn IncomingBidirectionalStreams(&self) -> DomRoot<ReadableStream> {
        self.incoming_bidirectional_streams
            .get()
            .expect("incomingBidirectionalStreams is set when the transport is created")
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransport-createunidirectionalstream>
    fn CreateUnidirectionalStream(
        &self,
        cx: &mut JSContext,
        _options: &WebTransportSendStreamOptions,
    ) -> RootedPromise {
        self.request_stream(cx, false)
    }

    /// <https://w3c.github.io/webtransport/#dom-webtransport-incomingunidirectionalstreams>
    fn IncomingUnidirectionalStreams(&self) -> DomRoot<ReadableStream> {
        self.incoming_unidirectional_streams
            .get()
            .expect("incomingUnidirectionalStreams is set when the transport is created")
    }
}
