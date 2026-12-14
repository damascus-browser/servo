/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/webcodecs/#encodedvideochunk-interface

[Exposed=(Window,DedicatedWorker), Pref="dom_webcodecs_enabled"]
interface EncodedVideoChunk {
  constructor(EncodedVideoChunkInit init);
  readonly attribute EncodedVideoChunkType type;
  readonly attribute long long timestamp;           // microseconds
  readonly attribute unsigned long long? duration;  // microseconds
  readonly attribute unsigned long byteLength;

  [Throws] undefined copyTo(BufferSource destination);
};

dictionary EncodedVideoChunkInit {
  required EncodedVideoChunkType type;
  required [EnforceRange] long long timestamp;  // microseconds
  [EnforceRange] unsigned long long duration;   // microseconds
  required BufferSource data;
};

enum EncodedVideoChunkType {
  "key",
  "delta",
};
