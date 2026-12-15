/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this file,
 * You can obtain one at http://mozilla.org/MPL/2.0/.
 *
 * The origin of this IDL file is
 * https://streams.spec.whatwg.org/#ts-class-definition
 */

[Exposed=*, Transferable]
interface TransformStream {
  // `transformer` is `optional object` in the specification. It is declared as `any` so that
  // it reaches the implementation as a handle to the rooted argument slot instead of as a raw
  // pointer that converting the queuing strategies, which can run script, would leave dangling.
  // The implementation rejects values that are neither an object nor undefined.
  [Throws]
  constructor(optional any transformer,
              optional QueuingStrategy writableStrategy = {},
              optional QueuingStrategy readableStrategy = {});

  readonly attribute ReadableStream readable;
  readonly attribute WritableStream writable;
};
