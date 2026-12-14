/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/webtransport/#datagram-writable

[Exposed=(Window,Worker), SecureContext, Pref="dom_webtransport_enabled"]
interface WebTransportDatagramsWritable : WritableStream {
  // Send groups and send orders are not implemented.
  // attribute WebTransportSendGroup? sendGroup;
  // attribute long long sendOrder;
};
