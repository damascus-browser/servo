/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, feature(register_tool))]
#![deny(unsafe_code)]
#![doc = "The script crate contains all matters DOM."]
// Register the linter `crown`, which is the Servo-specific linter for the script crate.
#![cfg_attr(crown, register_tool(crown))]

// These are used a lot so let's keep them for now
#[macro_use]
extern crate js;
#[macro_use]
extern crate jstraceable_derive;
#[macro_use]
extern crate log;
#[macro_use]
extern crate malloc_size_of_derive;
#[macro_use]
extern crate stylo_atoms;

#[macro_use]
mod tasks;

#[macro_use]
extern crate script_bindings;

pub(crate) mod browsing_context;
pub(crate) mod conversions;
mod css;
mod fetch;
#[macro_use]
mod dom;
pub(crate) use dom::canvas_context;
mod drag;
mod engine;
mod event_loop;
pub mod layout_dom;
pub(crate) mod messaging;
pub(crate) mod mime;
mod navigation;
mod realms;
mod routed_promise;
mod runtime;
mod scripting;
mod sharedworker_host;
mod sharedworker_manager;
pub mod test;
mod unminify;
mod url;
mod window_named_properties;
mod xpath;

pub use event_loop::script_thread::ScriptThread;
pub(crate) use script_bindings::DomTypes;
pub(crate) use script_bindings::reflector::{DomObject, MutDomObject, Reflector};

pub(crate) use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
// These trait exports are public, because they are used in the DOM bindings.
// Since they are used in derive macros,
// it is useful that they are accessible at the root of the crate.
pub(crate) use crate::dom::bindings::inheritance::HasParent;
pub(crate) use crate::dom::bindings::trace::{CustomTraceable, JSTraceable};
pub use crate::dom::html::form_controls::input_type::submit_input_type::DEFAULT_SUBMIT_VALUE as HTML_INPUT_TYPE_SUBMIT_DEFAULT_VALUE;
pub use crate::dom::serviceworker::serviceworker_manager::ServiceWorkerManager;
pub use crate::dom::userscripts::{
    ENGINE_WAKE_SENTINEL, IsolatedUserscriptSpec, MAX_GM_INFLIGHT_PER_WEBVIEW, MAX_GM_PAYLOAD_BYTES,
    MAX_ISOLATED_WORLDS_PER_WINDOW, RESERVED_SENTINEL_PREFIX, SUBFRAME_ONLY_PREFIX,
    UserscriptGmCall, UserscriptGmReply, clear_isolated_userscripts, enqueue_gm_reply,
    is_reserved_engine_sentinel, queue_live_isolated_injection, set_gm_request_handler,
    set_isolated_userscripts,
};
pub use crate::dom::webtransport::backend::{
    WebTransportBackend, WebTransportConnectRequest, WebTransportEventSink,
    WebTransportSendCallback, WebTransportSession, WebTransportSessionEvent,
    set_webtransport_backend,
};
pub use crate::engine::handle::JSEngineSetup;
pub use crate::engine::init::init;

static JS_DEBUGGER_ATTACHED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Controls whether SpiderMonkey's JS `Debugger` (`dbg.addDebuggee` / `dbg.onNewScript`) is
/// attached to newly created page and worker globals. Defaults to `false` so normal browsing runs
/// at full JIT speed without `dbg.onNewScript` script-source serialization stalls; toggled on when
/// the user opens DevTools (`ShellToEngine::EnableDevtools`).
pub fn set_js_debugger_attached(enabled: bool) {
    JS_DEBUGGER_ATTACHED.store(enabled, std::sync::atomic::Ordering::Release);
}

#[cfg(feature = "devtools")]
pub(crate) fn js_debugger_attached() -> bool {
    JS_DEBUGGER_ATTACHED.load(std::sync::atomic::Ordering::Acquire)
}

thread_local! {
    static TARGETED_STYLE_QUERY_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TARGETED_STYLE_QUERY_HANDLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Returns `true` when `Window::resolved_style_query` has verified that a non-layout-dependent
/// `getComputedStyle` property can be resolved directly for the queried element without flushing
/// unrelated dirty siblings.
pub fn targeted_style_query_active() -> bool {
    TARGETED_STYLE_QUERY_ACTIVE.with(std::cell::Cell::get)
}

/// Marks the active targeted style query as satisfied by `servo-layout`.
pub fn mark_targeted_style_query_handled() {
    TARGETED_STYLE_QUERY_HANDLED.with(|cell| cell.set(true));
}

pub(crate) fn run_with_targeted_style_query<R>(f: impl FnOnce() -> R) -> Option<R> {
    struct Guard(bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            TARGETED_STYLE_QUERY_ACTIVE.with(|cell| cell.set(self.0));
        }
    }
    let prev = TARGETED_STYLE_QUERY_ACTIVE.with(|cell| cell.replace(true));
    TARGETED_STYLE_QUERY_HANDLED.with(|cell| cell.set(false));
    let _guard = Guard(prev);
    let result = f();
    TARGETED_STYLE_QUERY_HANDLED
        .with(|cell| cell.replace(false))
        .then_some(result)
}

static OPFS_ROOT_DIR: std::sync::RwLock<Option<std::path::PathBuf>> = std::sync::RwLock::new(None);

/// Configure the sandboxed root directory used for the Origin Private File System (OPFS).
pub fn set_opfs_root_dir(path: std::path::PathBuf) {
    if let Ok(mut guard) = OPFS_ROOT_DIR.write() {
        *guard = Some(path);
    }
}

pub(crate) fn opfs_root_dir() -> std::path::PathBuf {
    if let Ok(guard) = OPFS_ROOT_DIR.read() &&
        let Some(path) = guard.as_ref()
    {
        return path.clone();
    }
    std::env::temp_dir().join("damascus-opfs")
}

/// Pure-Rust W3C ClearKey FIPS-197 AES-128-CTR CENC sample decryption helper.
pub fn clearkey_decrypt_cenc_sample(key: &[u8; 16], iv: &[u8], data: &[u8]) -> Vec<u8> {
    dom::media::clearkey::decrypt_cenc_sample(key, iv, data)
}
