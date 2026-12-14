/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/encrypted-media/#mediakeys-interface

[Exposed=Window, SecureContext]
interface MediaKeys {
  [Throws] MediaKeySession createSession(optional MediaKeySessionType sessionType = "temporary");
  [NewObject] Promise<boolean> setServerCertificate(BufferSource serverCertificate);
};
