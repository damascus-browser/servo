/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/webtransport/#web-transport

[Exposed=(Window,Worker), SecureContext, Pref="dom_webtransport_enabled"]
interface WebTransport {
  [Throws] constructor(USVString url, optional WebTransportOptions options = {});

  readonly attribute Promise<undefined> ready;
  readonly attribute WebTransportReliabilityMode reliability;
  readonly attribute WebTransportCongestionControl congestionControl;
  readonly attribute Promise<WebTransportCloseInfo> closed;
  readonly attribute Promise<undefined> draining;
  undefined close(optional WebTransportCloseInfo closeInfo = {});

  readonly attribute WebTransportDatagramDuplexStream datagrams;

  Promise<WebTransportBidirectionalStream> createBidirectionalStream(
      optional WebTransportSendStreamOptions options = {});
  /* a ReadableStream of WebTransportBidirectionalStream objects */
  readonly attribute ReadableStream incomingBidirectionalStreams;

  Promise<WebTransportSendStream> createUnidirectionalStream(
      optional WebTransportSendStreamOptions options = {});
  /* a ReadableStream of WebTransportReceiveStream objects */
  readonly attribute ReadableStream incomingUnidirectionalStreams;
};

enum WebTransportReliabilityMode {
  "pending",
  "reliable-only",
  "supports-unreliable",
};

// https://w3c.github.io/webtransport/#dictdef-webtransporthash
dictionary WebTransportHash {
  required DOMString algorithm;
  required BufferSource value;
};

// https://w3c.github.io/webtransport/#dictdef-webtransportoptions
dictionary WebTransportOptions {
  boolean allowPooling = false;
  boolean requireUnreliable = false;
  sequence<WebTransportHash> serverCertificateHashes = [];
  WebTransportCongestionControl congestionControl = "default";
  ReadableStreamType datagramsReadableType;
};

enum WebTransportCongestionControl {
  "default",
  "throughput",
  "low-latency",
};

// https://w3c.github.io/webtransport/#dictdef-webtransportcloseinfo
dictionary WebTransportCloseInfo {
  unsigned long closeCode = 0;
  USVString reason = "";
};

// https://w3c.github.io/webtransport/#dictdef-webtransportsendoptions
dictionary WebTransportSendOptions {
  // Send groups and send orders are not implemented.
  // WebTransportSendGroup? sendGroup = null;
  // long long sendOrder = 0;
};

// https://w3c.github.io/webtransport/#dictdef-webtransportsendstreamoptions
dictionary WebTransportSendStreamOptions : WebTransportSendOptions {
  // Not implemented: the transport does not tell script how many streams the peer allows,
  // so a stream is always created at once and its data waits for the peer's stream limit,
  // as with waitUntilAvailable set.
  // boolean waitUntilAvailable = false;
};
