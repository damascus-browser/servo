/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://streams.spec.whatwg.org/#readablestream

[Exposed=*, Transferable]
interface _ReadableStream {
  // `underlyingSource` is `optional object` in the specification. It is declared as `any` so that
  // it reaches the implementation as a handle to the rooted argument slot instead of as a raw
  // pointer that converting the queuing strategies, which can run script, would leave dangling.
  // The implementation rejects values that are neither an object nor undefined.
  [Throws]
  constructor(optional any underlyingSource, optional QueuingStrategy strategy = {});

  // [Throws]
  // static ReadableStream from(any asyncIterable);

  readonly attribute boolean locked;

  [NewObject]
  Promise<undefined> cancel(optional any reason);

  [Throws]
  ReadableStreamReader getReader(optional ReadableStreamGetReaderOptions options = {});

  [Throws]
  ReadableStream pipeThrough(ReadableWritablePair transform, optional StreamPipeOptions options = {});

  [NewObject]
  Promise<undefined> pipeTo(WritableStream destination, optional StreamPipeOptions options = {});

  [Throws]
  sequence<ReadableStream> tee();

  // [GenerateReturnMethod]
  // async iterable<any>(optional ReadableStreamIteratorOptions options = {});
};

enum ReadableStreamType { "bytes" };

enum ReadableStreamReaderMode { "byob" };

dictionary ReadableStreamGetReaderOptions {
  ReadableStreamReaderMode mode;
};

/*
dictionary ReadableStreamIteratorOptions {
  boolean preventCancel = false;
};
*/

dictionary ReadableWritablePair {
  required ReadableStream readable;
  required WritableStream writable;
};

dictionary StreamPipeOptions {
  boolean preventClose = false;
  boolean preventAbort = false;
  boolean preventCancel = false;
  AbortSignal signal;
};
