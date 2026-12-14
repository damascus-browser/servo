/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://fs.spec.whatwg.org/#api-filesystemfilehandle

dictionary FileSystemCreateWritableOptions {
  boolean keepExistingData = false;
};

[Exposed=(Window,Worker), SecureContext]
interface FileSystemFileHandle : FileSystemHandle {
  [NewObject] Promise<File> getFile();
  [NewObject] Promise<FileSystemWritableFileStream> createWritable(
    optional FileSystemCreateWritableOptions options = {}
  );
};
