/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://fs.spec.whatwg.org/#api-filesystemwritablefilestream

enum WriteCommandType {
  "write",
  "seek",
  "truncate"
};

dictionary WriteParams {
  required WriteCommandType type;
  unsigned long long? size;
  unsigned long long? position;
  (BufferSource or Blob or USVString)? data;
};

typedef (BufferSource or Blob or USVString or WriteParams) FileSystemWriteChunkType;

[Exposed=(Window,Worker), SecureContext]
interface FileSystemWritableFileStream {
  [NewObject] Promise<undefined> write(FileSystemWriteChunkType data);
  [NewObject] Promise<undefined> seek(unsigned long long position);
  [NewObject] Promise<undefined> truncate(unsigned long long size);
  [NewObject] Promise<undefined> close();
  [NewObject] Promise<undefined> abort(optional any reason);
};
