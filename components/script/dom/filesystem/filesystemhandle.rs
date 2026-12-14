/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::{Path, PathBuf};

use dom_struct::dom_struct;
use js::realm::CurrentRealm;
use script_bindings::reflector::Reflector;

use crate::dom::RootedPromise;
use crate::dom::bindings::codegen::Bindings::FileSystemHandleBinding::{
    FileSystemHandleKind, FileSystemHandleMethods,
};
use crate::dom::bindings::str::USVString;
use crate::dom::promise::Promise;

#[dom_struct]
pub(crate) struct FileSystemHandle {
    reflector_: Reflector,
    kind: FileSystemHandleKind,
    name: USVString,
    origin_root: PathBuf,
    fs_path: PathBuf,
}

impl FileSystemHandle {
    pub(crate) fn new_inherited(
        kind: FileSystemHandleKind,
        name: USVString,
        origin_root: PathBuf,
        fs_path: PathBuf,
    ) -> Self {
        Self {
            reflector_: Reflector::new(),
            kind,
            name,
            origin_root,
            fs_path,
        }
    }

    pub(crate) fn kind(&self) -> FileSystemHandleKind {
        self.kind
    }

    pub(crate) fn origin_root(&self) -> &Path {
        &self.origin_root
    }

    pub(crate) fn fs_path(&self) -> &Path {
        &self.fs_path
    }
}

impl FileSystemHandleMethods<crate::DomTypeHolder> for FileSystemHandle {
    /// <https://fs.spec.whatwg.org/#dom-filesystemhandle-kind>
    fn Kind(&self) -> FileSystemHandleKind {
        self.kind
    }

    /// <https://fs.spec.whatwg.org/#dom-filesystemhandle-name>
    fn Name(&self) -> USVString {
        self.name.clone()
    }

    /// <https://fs.spec.whatwg.org/#dom-filesystemhandle-issameentry>
    fn IsSameEntry(&self, cx: &mut CurrentRealm, other: &FileSystemHandle) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let same = self.kind == other.kind &&
            self.origin_root == other.origin_root &&
            self.fs_path == other.fs_path;
        promise.resolve_native(cx, &same);
        promise
    }
}
