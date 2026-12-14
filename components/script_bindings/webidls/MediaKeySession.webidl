/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/encrypted-media/#mediakeysession-interface

enum MediaKeySessionClosedReason {
  "internal-error",
  "closed-by-application",
  "release-acknowledged",
  "hardware-context-reset",
  "resource-evicted"
};

[Exposed=Window, SecureContext]
interface MediaKeySession : EventTarget {
  readonly attribute DOMString sessionId;
  readonly attribute unrestricted double expiration;
  readonly attribute Promise<MediaKeySessionClosedReason> closed;
  readonly attribute MediaKeyStatusMap keyStatuses;
  attribute EventHandler onkeystatuseschange;
  attribute EventHandler onmessage;
  [NewObject] Promise<undefined> generateRequest(DOMString initDataType, BufferSource initData);
  [NewObject] Promise<boolean> load(DOMString sessionId);
  [NewObject] Promise<undefined> update(BufferSource response);
  [NewObject] Promise<undefined> close();
  [NewObject] Promise<undefined> remove();
};
