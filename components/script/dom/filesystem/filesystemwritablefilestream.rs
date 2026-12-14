/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::fs;
use std::path::PathBuf;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::RootedPromise;
use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::FileSystemWritableFileStreamBinding::{
    FileSystemWritableFileStreamMethods, WriteCommandType,
};
use crate::dom::bindings::codegen::UnionTypes::{
    ArrayBufferViewOrArrayBufferOrBlobOrUSVString,
    ArrayBufferViewOrArrayBufferOrBlobOrUSVStringOrWriteParams,
};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::Promise;

#[dom_struct]
pub(crate) struct FileSystemWritableFileStream {
    reflector_: Reflector,
    origin_root: PathBuf,
    target_path: PathBuf,
    buffer: DomRefCell<Vec<u8>>,
    position: Cell<u64>,
    closed: Cell<bool>,
}

impl FileSystemWritableFileStream {
    fn new_inherited(
        origin_root: PathBuf,
        target_path: PathBuf,
        initial_bytes: Vec<u8>,
    ) -> Self {
        Self {
            reflector_: Reflector::new(),
            origin_root,
            target_path,
            buffer: DomRefCell::new(initial_bytes),
            position: Cell::new(0),
            closed: Cell::new(false),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        origin_root: PathBuf,
        target_path: PathBuf,
        initial_bytes: Vec<u8>,
    ) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self::new_inherited(origin_root, target_path, initial_bytes)),
            global,
        )
    }

    fn write_bytes_at_cursor(&self, bytes: &[u8]) {
        let mut buf = self.buffer.borrow_mut();
        let pos = self.position.get() as usize;
        let end = pos.saturating_add(bytes.len());
        if end > buf.len() {
            buf.resize(end, 0);
        }
        buf[pos..end].copy_from_slice(bytes);
        self.position.set(end as u64);
    }

    fn apply_truncate(&self, size: u64) {
        let mut buf = self.buffer.borrow_mut();
        let new_len = size as usize;
        buf.resize(new_len, 0);
        if self.position.get() > size {
            self.position.set(size);
        }
    }
}

impl FileSystemWritableFileStreamMethods<crate::DomTypeHolder> for FileSystemWritableFileStream {
    /// <https://fs.spec.whatwg.org/#dom-filesystemwritablefilestream-write>
    fn Write(
        &self,
        cx: &mut CurrentRealm,
        data: ArrayBufferViewOrArrayBufferOrBlobOrUSVStringOrWriteParams,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if self.closed.get() {
            promise.reject_error(
                cx,
                Error::Type(c"Cannot write to a closed FileSystemWritableFileStream".to_owned()),
            );
            return promise;
        }

        let no_gc = cx.no_gc();
        match data {
            ArrayBufferViewOrArrayBufferOrBlobOrUSVStringOrWriteParams::ArrayBufferView(view) => {
                let bytes = view.to_vec().unwrap_or_default();
                self.write_bytes_at_cursor(&bytes);
            },
            ArrayBufferViewOrArrayBufferOrBlobOrUSVStringOrWriteParams::ArrayBuffer(ab) => {
                let bytes = ab.to_vec().unwrap_or_default();
                self.write_bytes_at_cursor(&bytes);
            },
            ArrayBufferViewOrArrayBufferOrBlobOrUSVStringOrWriteParams::Blob(blob) => {
                match blob.get_bytes() {
                    Ok(bytes) => self.write_bytes_at_cursor(&bytes),
                    Err(()) => {
                        promise.reject_error(
                            cx,
                            Error::NotReadable(Some("Failed to read Blob bytes".to_owned())),
                        );
                        return promise;
                    },
                }
            },
            ArrayBufferViewOrArrayBufferOrBlobOrUSVStringOrWriteParams::USVString(s) => {
                self.write_bytes_at_cursor(s.0.as_bytes());
            },
            ArrayBufferViewOrArrayBufferOrBlobOrUSVStringOrWriteParams::WriteParams(params) => {
                match params.type_ {
                    WriteCommandType::Seek => match params.position.flatten() {
                        Some(pos) => self.position.set(pos),
                        None => {
                            promise.reject_error(
                                cx,
                                Error::Syntax(Some("seek requires a position".to_owned())),
                            );
                            return promise;
                        },
                    },
                    WriteCommandType::Truncate => match params.size.flatten() {
                        Some(sz) => self.apply_truncate(sz),
                        None => {
                            promise.reject_error(
                                cx,
                                Error::Syntax(Some("truncate requires a size".to_owned())),
                            );
                            return promise;
                        },
                    },
                    WriteCommandType::Write => {
                        if let Some(pos) = params.position.flatten() {
                            self.position.set(pos);
                        }
                        match params.data.as_ref().and_then(|o| o.as_ref()) {
                            Some(ArrayBufferViewOrArrayBufferOrBlobOrUSVString::ArrayBufferView(
                                view,
                            )) => {
                                let bytes = view.to_vec().unwrap_or_default();
                                self.write_bytes_at_cursor(&bytes);
                            },
                            Some(ArrayBufferViewOrArrayBufferOrBlobOrUSVString::ArrayBuffer(
                                ab,
                            )) => {
                                let bytes = ab.to_vec().unwrap_or_default();
                                self.write_bytes_at_cursor(&bytes);
                            },
                            Some(ArrayBufferViewOrArrayBufferOrBlobOrUSVString::Blob(blob)) => {
                                match blob.get_bytes() {
                                    Ok(bytes) => self.write_bytes_at_cursor(&bytes),
                                    Err(()) => {
                                        promise.reject_error(
                                            cx,
                                            Error::NotReadable(Some(
                                                "Failed to read Blob bytes".to_owned(),
                                            )),
                                        );
                                        return promise;
                                    },
                                }
                            },
                            Some(ArrayBufferViewOrArrayBufferOrBlobOrUSVString::USVString(s)) => {
                                self.write_bytes_at_cursor(s.0.as_bytes());
                            },
                            None => {
                                promise.reject_error(
                                    cx,
                                    Error::Syntax(Some("write requires data".to_owned())),
                                );
                                return promise;
                            },
                        }
                    },
                }
            },
        }
        let _ = (no_gc, get_buffer_source_slice);

        promise.resolve_native(cx, &());
        promise
    }

    /// <https://fs.spec.whatwg.org/#dom-filesystemwritablefilestream-seek>
    fn Seek(&self, cx: &mut CurrentRealm, position: u64) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if self.closed.get() {
            promise.reject_error(
                cx,
                Error::Type(c"Cannot seek a closed FileSystemWritableFileStream".to_owned()),
            );
            return promise;
        }
        self.position.set(position);
        promise.resolve_native(cx, &());
        promise
    }

    /// <https://fs.spec.whatwg.org/#dom-filesystemwritablefilestream-truncate>
    fn Truncate(&self, cx: &mut CurrentRealm, size: u64) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if self.closed.get() {
            promise.reject_error(
                cx,
                Error::Type(c"Cannot truncate a closed FileSystemWritableFileStream".to_owned()),
            );
            return promise;
        }
        self.apply_truncate(size);
        promise.resolve_native(cx, &());
        promise
    }

    /// <https://fs.spec.whatwg.org/#dom-filesystemwritablefilestream-close>
    fn Close(&self, cx: &mut CurrentRealm) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if self.closed.replace(true) {
            promise.reject_error(
                cx,
                Error::Type(c"FileSystemWritableFileStream is already closed".to_owned()),
            );
            return promise;
        }

        // Verify parent directory stays inside origin sandbox before committing bytes to disk.
        let Some(parent) = self.target_path.parent() else {
            promise.reject_error(
                cx,
                Error::Security(Some("Invalid OPFS target path".to_owned())),
            );
            return promise;
        };
        let Ok(canon_root) = fs::canonicalize(&self.origin_root) else {
            promise.reject_error(
                cx,
                Error::Security(Some("OPFS root is inaccessible".to_owned())),
            );
            return promise;
        };
        let Ok(canon_parent) = fs::canonicalize(parent) else {
            promise.reject_error(
                cx,
                Error::NotFound(Some("OPFS parent directory was removed".to_owned())),
            );
            return promise;
        };
        if !canon_parent.starts_with(&canon_root) {
            promise.reject_error(
                cx,
                Error::Security(Some("OPFS target escaped origin sandbox".to_owned())),
            );
            return promise;
        }
        if let Ok(meta) = fs::symlink_metadata(&self.target_path) &&
            meta.file_type().is_symlink()
        {
            promise.reject_error(
                cx,
                Error::Security(Some("Symlinks are not allowed inside OPFS".to_owned())),
            );
            return promise;
        }

        let bytes = self.buffer.borrow();
        if let Err(err) = fs::write(&self.target_path, &*bytes) {
            promise.reject_error(
                cx,
                Error::InvalidModification(Some(format!("Failed to commit OPFS file: {err}"))),
            );
            return promise;
        }

        promise.resolve_native(cx, &());
        promise
    }

    /// <https://streams.spec.whatwg.org/#ws-abort>
    fn Abort(&self, cx: &mut CurrentRealm, _reason: HandleValue) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        self.closed.set(true);
        self.buffer.borrow_mut().clear();
        promise.resolve_native(cx, &());
        promise
    }
}
