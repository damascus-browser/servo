/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Origin Private File System (OPFS) path sandboxing and origin isolation helpers.

use std::fs;
use std::path::{Path, PathBuf};

use crate::dom::bindings::error::Error;
use crate::dom::globalscope::GlobalScope;

/// Compute a deterministic 128-bit hex directory key for a tuple origin string.
fn origin_bucket_hex(origin_ascii: &str) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0xaf63_dc4c_8601_ec8c;
    for b in origin_ascii.bytes() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3);
        h2 ^= b as u64;
    }
    format!("{h1:016x}{h2:016x}")
}

/// Resolve and create the sandboxed OPFS root directory for `global`'s origin.
pub(crate) fn origin_opfs_root(global: &GlobalScope) -> Result<PathBuf, Error> {
    if !global.origin().is_tuple() {
        return Err(Error::Security(Some(
            "Origin Private File System is unavailable for opaque origins".to_owned(),
        )));
    }
    let origin_key = origin_bucket_hex(&global.origin().immutable().ascii_serialization());
    let base = crate::opfs_root_dir();
    let root = base.join(origin_key);
    fs::create_dir_all(&root).map_err(|e| {
        Error::Security(Some(format!("Failed to initialize OPFS storage root: {e}")))
    })?;
    fs::canonicalize(&root)
        .map_err(|e| Error::Security(Some(format!("Failed to canonicalize OPFS root: {e}"))))
}

/// Validate a WHATWG File System entry name (reject empty, `.`, `..`, path separators, NUL).
pub(crate) fn validate_entry_name(name: &str) -> Result<(), Error> {
    if name.is_empty() ||
        name == "." ||
        name == ".." ||
        name.contains('/') ||
        name.contains('\\') ||
        name.contains('\0')
    {
        return Err(Error::Type(
            c"Name is not a valid File System entry name".to_owned(),
        ));
    }
    Ok(())
}

/// Safely resolve a child entry path under `dir_path` while enforcing confinement to `origin_root`
/// and rejecting any symlinks.
pub(crate) fn resolve_child_path(
    origin_root: &Path,
    dir_path: &Path,
    name: &str,
) -> Result<PathBuf, Error> {
    validate_entry_name(name)?;
    let canon_root = fs::canonicalize(origin_root).map_err(|_| {
        Error::Security(Some("OPFS root directory is inaccessible".to_owned()))
    })?;
    let canon_dir = fs::canonicalize(dir_path).map_err(|_| {
        Error::NotFound(Some("Parent OPFS directory does not exist".to_owned()))
    })?;
    if !canon_dir.starts_with(&canon_root) {
        return Err(Error::Security(Some(
            "OPFS path escaped origin sandbox".to_owned(),
        )));
    }

    let candidate = canon_dir.join(name);
    if let Ok(meta) = fs::symlink_metadata(&candidate) {
        if meta.file_type().is_symlink() {
            return Err(Error::Security(Some(
                "Symlinks are not allowed inside OPFS".to_owned(),
            )));
        }
        let canon_cand = fs::canonicalize(&candidate).map_err(|_| {
            Error::Security(Some("Failed to canonicalize OPFS entry".to_owned()))
        })?;
        if !canon_cand.starts_with(&canon_root) {
            return Err(Error::Security(Some(
                "OPFS entry escaped origin sandbox".to_owned(),
            )));
        }
        return Ok(canon_cand);
    }

    Ok(candidate)
}

/// Compute relative path segments from `ancestor` to `descendant`, if `descendant` is inside `ancestor`.
pub(crate) fn relative_segments(ancestor: &Path, descendant: &Path) -> Option<Vec<String>> {
    let rel = descendant.strip_prefix(ancestor).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        let s = comp.as_os_str().to_str()?;
        parts.push(s.to_owned());
    }
    Some(parts)
}
