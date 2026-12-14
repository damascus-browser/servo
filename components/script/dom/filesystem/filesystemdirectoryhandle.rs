/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fs;
use std::path::PathBuf;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::reflector::reflect_dom_object;

use crate::dom::RootedPromise;
use crate::dom::bindings::codegen::Bindings::FileSystemDirectoryHandleBinding::{
    FileSystemDirectoryHandleMethods, FileSystemGetDirectoryOptions, FileSystemGetFileOptions,
    FileSystemRemoveOptions,
};
use crate::dom::bindings::codegen::Bindings::FileSystemHandleBinding::FileSystemHandleKind;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::USVString;
use crate::dom::filesystem::filesystemfilehandle::FileSystemFileHandle;
use crate::dom::filesystem::filesystemhandle::FileSystemHandle;
use crate::dom::filesystem::opfs;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::Promise;

#[dom_struct]
pub(crate) struct FileSystemDirectoryHandle {
    handle: FileSystemHandle,
}

impl FileSystemDirectoryHandle {
    fn new_inherited(name: USVString, origin_root: PathBuf, fs_path: PathBuf) -> Self {
        Self {
            handle: FileSystemHandle::new_inherited(
                FileSystemHandleKind::Directory,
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

impl FileSystemDirectoryHandleMethods<crate::DomTypeHolder> for FileSystemDirectoryHandle {
    /// <https://fs.spec.whatwg.org/#dom-filesystemdirectoryhandle-getfilehandle>
    fn GetFileHandle(
        &self,
        cx: &mut CurrentRealm,
        name: USVString,
        options: &FileSystemGetFileOptions,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let child = match opfs::resolve_child_path(
            self.handle.origin_root(),
            self.handle.fs_path(),
            &name.0,
        ) {
            Ok(p) => p,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        if let Ok(meta) = fs::symlink_metadata(&child) {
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
                    Error::TypeMismatch(Some(
                        "Entry exists as a directory, not a file".to_owned(),
                    )),
                );
                return promise;
            }
        } else if options.create {
            if let Err(err) = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .open(&child)
            {
                promise.reject_error(
                    cx,
                    Error::InvalidModification(Some(format!("Failed to create OPFS file: {err}"))),
                );
                return promise;
            }
        } else {
            promise.reject_error(
                cx,
                Error::NotFound(Some("OPFS file does not exist".to_owned())),
            );
            return promise;
        }

        let handle = FileSystemFileHandle::new(
            cx,
            &self.global(),
            name,
            self.handle.origin_root().to_path_buf(),
            child,
        );
        promise.resolve_native(cx, &handle);
        promise
    }

    /// <https://fs.spec.whatwg.org/#dom-filesystemdirectoryhandle-getdirectoryhandle>
    fn GetDirectoryHandle(
        &self,
        cx: &mut CurrentRealm,
        name: USVString,
        options: &FileSystemGetDirectoryOptions,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let child = match opfs::resolve_child_path(
            self.handle.origin_root(),
            self.handle.fs_path(),
            &name.0,
        ) {
            Ok(p) => p,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        if let Ok(meta) = fs::symlink_metadata(&child) {
            if meta.file_type().is_symlink() {
                promise.reject_error(
                    cx,
                    Error::Security(Some("Symlinks are not allowed inside OPFS".to_owned())),
                );
                return promise;
            }
            if !meta.is_dir() {
                promise.reject_error(
                    cx,
                    Error::TypeMismatch(Some(
                        "Entry exists as a file, not a directory".to_owned(),
                    )),
                );
                return promise;
            }
        } else if options.create {
            if let Err(err) = fs::create_dir(&child) {
                promise.reject_error(
                    cx,
                    Error::InvalidModification(Some(format!(
                        "Failed to create OPFS directory: {err}"
                    ))),
                );
                return promise;
            }
        } else {
            promise.reject_error(
                cx,
                Error::NotFound(Some("OPFS directory does not exist".to_owned())),
            );
            return promise;
        }

        let handle = FileSystemDirectoryHandle::new(
            cx,
            &self.global(),
            name,
            self.handle.origin_root().to_path_buf(),
            child,
        );
        promise.resolve_native(cx, &handle);
        promise
    }

    /// <https://fs.spec.whatwg.org/#dom-filesystemdirectoryhandle-removeentry>
    fn RemoveEntry(
        &self,
        cx: &mut CurrentRealm,
        name: USVString,
        options: &FileSystemRemoveOptions,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let child = match opfs::resolve_child_path(
            self.handle.origin_root(),
            self.handle.fs_path(),
            &name.0,
        ) {
            Ok(p) => p,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        let meta = match fs::symlink_metadata(&child) {
            Ok(m) => m,
            Err(_) => {
                promise.reject_error(
                    cx,
                    Error::NotFound(Some("OPFS entry does not exist".to_owned())),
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

        let res = if meta.is_dir() {
            if options.recursive {
                fs::remove_dir_all(&child)
            } else {
                fs::remove_dir(&child)
            }
        } else {
            fs::remove_file(&child)
        };

        match res {
            Ok(()) => promise.resolve_native(cx, &()),
            Err(err) => promise.reject_error(
                cx,
                Error::InvalidModification(Some(format!("Failed to remove OPFS entry: {err}"))),
            ),
        }
        promise
    }

    /// <https://fs.spec.whatwg.org/#dom-filesystemdirectoryhandle-resolve>
    fn Resolve(
        &self,
        cx: &mut CurrentRealm,
        possible_descendant: &FileSystemHandle,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if self.handle.origin_root() != possible_descendant.origin_root() {
            let none: Option<Vec<USVString>> = None;
            promise.resolve_native(cx, &none);
            return promise;
        }
        let segments = opfs::relative_segments(self.handle.fs_path(), possible_descendant.fs_path())
            .map(|parts| parts.into_iter().map(USVString).collect::<Vec<USVString>>());
        promise.resolve_native(cx, &segments);
        promise
    }
}
