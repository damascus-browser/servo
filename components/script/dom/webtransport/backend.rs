/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The embedder-provided transport behind the [`WebTransport`] interface.
//!
//! Script does not open QUIC connections itself. The embedder registers a
//! [`WebTransportBackend`] once per process with [`set_webtransport_backend`]; every
//! `WebTransport` object then asks it for a session and exchanges streams and datagrams
//! with that session. This keeps the choice of network process, QUIC stack and privacy
//! policy with the embedder. When no backend is registered, sessions fail to connect.
//!
//! [`WebTransport`]: https://w3c.github.io/webtransport/#web-transport

use std::sync::{Arc, RwLock};

use servo_base::id::WebViewId;

/// A request to establish a WebTransport session.
/// <https://w3c.github.io/webtransport/#initialize-webtransport-over-http>
#[derive(Clone, Debug)]
pub struct WebTransportConnectRequest {
    /// The `https:` URL of the session, already validated by script.
    pub url: String,
    /// The URL of the top-level document of the client, if known.
    pub top_level_url: Option<String>,
    /// The serialized origin of the client (the document or worker that constructed the
    /// `WebTransport` object); `"null"` when that origin is opaque. The transport must send
    /// it as the `Origin` header of the session request, and an embedder can use it, with
    /// `top_level_url`, to keep public pages from reaching private-network servers.
    pub origin: String,
    /// The `WebView` of the client, if it has one.
    pub webview_id: Option<WebViewId>,
    /// SHA-256 digests from `serverCertificateHashes`. When this is not empty the backend
    /// must authenticate the server by these digests alone, under the constraints of
    /// <https://w3c.github.io/webtransport/#custom-certificate-requirements>, and must not
    /// fall back to the Web PKI.
    pub server_certificate_hashes: Vec<[u8; 32]>,
}

/// Something that happened to a session, reported by the backend from any thread.
#[derive(Clone, Debug)]
pub enum WebTransportSessionEvent {
    /// The session is established.
    Opened {
        /// The largest datagram payload the session can send, in bytes.
        max_datagram_size: u32,
    },
    /// A datagram arrived.
    Datagram(Vec<u8>),
    /// The peer opened a stream.
    ///
    /// Flow control: the backend announces a bounded number of streams of each kind and
    /// then waits for [`WebTransportSession::grant_incoming_stream_credit`], leaving further
    /// streams unaccepted so that the transport's stream limit pushes back on the peer.
    IncomingStream { stream_id: u64, bidirectional: bool },
    /// Bytes arrived on a stream. `fin` marks the end of the stream.
    ///
    /// Flow control: the backend delivers a bounded number of bytes per stream and then
    /// stops reading the stream until [`WebTransportSession::grant_stream_credit`] returns
    /// credit, so that the transport's flow control pushes back on the peer. Script holds
    /// what it was given until the page reads it, and returns credit as the page does.
    StreamData {
        stream_id: u64,
        data: Vec<u8>,
        fin: bool,
    },
    /// The peer aborted sending on a stream (RESET_STREAM).
    StreamReset { stream_id: u64, code: u32 },
    /// The peer asked us to stop sending on a stream (STOP_SENDING).
    StreamStopped { stream_id: u64, code: u32 },
    /// The session ended in an orderly way.
    Closed { code: u32, reason: String },
    /// The session failed, or could not be established. `message` is for the embedder's
    /// and the engine's logs: script never shows it to the page, which only learns that
    /// the session failed.
    Failed { message: String },
}

/// Receives the events of one session. May be called from any thread.
pub type WebTransportEventSink = Box<dyn Fn(WebTransportSessionEvent) + Send + Sync>;

/// Called once with the outcome of handing bytes to the transport. An error text is for
/// logs only and is never shown to the page.
///
/// For stream data the transport calls it when the bytes are with the network stack, which
/// can take as long as the peer takes to read: the page's write promise is pending until
/// then, and that is the backpressure of the stream. The transport calls it with an error
/// when the stream or the session ends first.
pub type WebTransportSendCallback = Box<dyn FnOnce(Result<(), String>) + Send>;

/// One WebTransport session, as owned by a `WebTransport` object.
///
/// Dropping the session must release it: a session that is still open is closed with
/// code 0, and its event sink is dropped.
pub trait WebTransportSession: Send {
    /// Open an outgoing stream and return the id that names it in later calls and events.
    fn open_stream(&self, bidirectional: bool) -> u64;
    /// Send bytes on a stream. `fin` ends the stream after `data`.
    fn send_stream_data(
        &self,
        stream_id: u64,
        data: Vec<u8>,
        fin: bool,
        done: WebTransportSendCallback,
    );
    /// Abort sending on a stream (RESET_STREAM).
    fn reset_stream(&self, stream_id: u64, code: u32);
    /// Abort receiving on a stream (STOP_SENDING).
    fn stop_sending(&self, stream_id: u64, code: u32);
    /// The page consumed `bytes` bytes of a stream: the transport may deliver that many
    /// more. See the flow control notes on [`WebTransportSessionEvent::StreamData`].
    fn grant_stream_credit(&self, stream_id: u64, bytes: u32);
    /// The page took `count` streams out of the incoming streams of one kind: the transport
    /// may announce that many more. See [`WebTransportSessionEvent::IncomingStream`].
    fn grant_incoming_stream_credit(&self, bidirectional: bool, count: u32);
    /// Send a datagram.
    fn send_datagram(&self, payload: Vec<u8>, done: WebTransportSendCallback);
    /// Close the session. No event is reported for a close made here.
    fn close(&self, code: u32, reason: String);
}

/// Creates sessions on behalf of script.
pub trait WebTransportBackend: Send + Sync {
    /// Start connecting. The outcome arrives through `events` as
    /// [`WebTransportSessionEvent::Opened`] or [`WebTransportSessionEvent::Failed`].
    fn connect(
        &self,
        request: WebTransportConnectRequest,
        events: WebTransportEventSink,
    ) -> Box<dyn WebTransportSession>;
}

static BACKEND: RwLock<Option<Arc<dyn WebTransportBackend>>> = RwLock::new(None);

/// Register the process-wide WebTransport backend, replacing any previous one.
pub fn set_webtransport_backend(backend: Arc<dyn WebTransportBackend>) {
    if let Ok(mut guard) = BACKEND.write() {
        *guard = Some(backend);
    }
}

pub(crate) fn webtransport_backend() -> Option<Arc<dyn WebTransportBackend>> {
    BACKEND.read().ok().and_then(|guard| guard.clone())
}
