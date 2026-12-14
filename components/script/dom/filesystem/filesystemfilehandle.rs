/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fs;
use std::path::PathBuf;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::reflector::reflect_dom_object;

use servo_constellation_traits::BlobImpl;

use crate::dom::RootedPromise;
use crate::dom::bindings::codegen::Bindings::FileSystemFileHandleBinding::{
    FileSystemCreateWritableOptions, FileSystemFileHandleMethods,
};
use crate::dom::bindings::codegen::Bindings::FileSystemHandleBinding::{
    FileSystemHandleKind, FileSystemHandleMethods,
};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::file::file::File;
use crate::dom::filesystem::filesystemhandle::FileSystemHandle;
use crate::dom::filesystem::filesystemwritablefilestream::FileSystemWritableFileStream;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::Promise;

#[dom_struct]
pub(crate) struct FileSystemFileHandle {
    handle: FileSystemHandle,
}

impl FileSystemFileHandle {
    fn new_inherited(name: USVString, origin_root: PathBuf, fs_path: PathBuf) -> Self {
        Self {
            handle: FileSystemHandle::new_inherited(
                FileSystemHandleKind::File,
                name,
                origin_root,
                fs_path,
            ),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        name: USVString,
        origin_root: PathBuf,
        fs_path: PathBuf,
    ) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self::new_inherited(name, origin_root, fs_path)),
            global,
        )
    }
}

impl FileSystemFileHandleMethods<crate::DomTypeHolder> for FileSystemFileHandle {
    /// <https://fs.spec.whatwg.org/#dom-filesystemfilehandle-getfile>
    fn GetFile(&self, cx: &mut CurrentRealm) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let path = self.handle.fs_path();
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(_) => {
                promise.reject_error(
                    cx,
                    Error::NotFound(Some("OPFS file does not exist".to_owned())),
                );
                return promise;
            },
        };
        if meta.file_type().is_symlink() {
            promise.reject_error(
                cx,
                Error::Security(Some("Symlinks are not allowed inside OPFS".to_owned())),
            );
            return promise;
        }
        if !meta.is_file() {
            promise.reject_error(
                cx,
                Error::TypeMismatch(Some("OPFS entry is not a file".to_owned())),
            );
            return promise;
        }
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) => {
                promise.reject_error(
                    cx,
                    Error::NotReadable(Some(format!("Failed to read OPFS file: {err}"))),
                );
                return promise;
            },
        };
        let modified = meta.modified().ok();
        let blob_impl = BlobImpl::new_from_bytes(bytes, String::new());
        let name = DOMString::from(self.handle.Name().0);
        let file = File::new(cx, &self.global(), blob_impl, name, modified);
        promise.resolve_native(cx, &file);
        promise
    }

    /// <https://fs.spec.whatwg.org/#dom-filesystemfilehandle-createwritable>
    fn CreateWritable(
        &self,
        cx: &mut CurrentRealm,
        options: &FileSystemCreateWritableOptions,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let path = self.handle.fs_path().to_path_buf();
        let initial_bytes = if options.keepExistingData {
            match fs::read(&path) {
                Ok(b) => b,
                Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let stream = FileSystemWritableFileStream::new(
            cx,
            &self.global(),
            self.handle.origin_root().to_path_buf(),
            path,
            initial_bytes,
        );
        promise.resolve_native(cx, &stream);
        promise
    }
}
