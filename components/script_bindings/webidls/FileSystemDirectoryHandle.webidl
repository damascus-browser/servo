/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://fs.spec.whatwg.org/#api-filesystemdirectoryhandle

dictionary FileSystemGetFileOptions {
  boolean create = false;
};

dictionary FileSystemGetDirectoryOptions {
  boolean create = false;
};

dictionary FileSystemRemoveOptions {
  boolean recursive = false;
};

[Exposed=(Window,Worker), SecureContext]
interface FileSystemDirectoryHandle : FileSystemHandle {
  [NewObject] Promise<FileSystemFileHandle> getFileHandle(
    USVString name,
    optional FileSystemGetFileOptions options = {}
  );
  [NewObject] Promise<FileSystemDirectoryHandle> getDirectoryHandle(
    USVString name,
    optional FileSystemGetDirectoryOptions options = {}
  );
  [NewObject] Promise<undefined> removeEntry(
    USVString name,
    optional FileSystemRemoveOptions options = {}
  );
  [NewObject] Promise<sequence<USVString>?> resolve(FileSystemHandle possibleDescendant);
};
