/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://fs.spec.whatwg.org/#api-filesystemhandle

enum FileSystemHandleKind {
  "file",
  "directory"
};

[Exposed=(Window,Worker), SecureContext]
interface FileSystemHandle {
  readonly attribute FileSystemHandleKind kind;
  readonly attribute USVString name;
  [NewObject] Promise<boolean> isSameEntry(FileSystemHandle other);
};
