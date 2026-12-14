/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Plane A isolated userscript worlds (ADR-0008 v2.1 Gate-0).
//!
//! # Trust model (read before changing anything here)
//!
//! Each isolated userscript runs in its own SpiderMonkey compartment
//! (`CompartmentSpecifier::NewCompartmentAndZone`) with fresh intrinsics. The compartment uses
//! the page's principal and Servo has no Xray wrappers, so DOM objects reached from the
//! isolated realm are plain cross-compartment wrappers. Any isolated function or object that
//! reaches page JS (callbacks, expandos, event details) lets the page reach the isolated realm.
//! **Plane A is therefore page-equivalent trust.** Everything in this file is defense in depth:
//!
//! * Script identity is native. Each world gets its own `gm_native_send` function whose
//!   `script_id` lives in a function reserved slot and on the world's global; JS never supplies
//!   a script id. A page that reaches world X can act as X, never as another script.
//! * Isolated code is only ever installed from the Rust registry below. No in-band string
//!   sentinel routes code into a world.
//! * Isolated globals use a dedicated `JSClass` with reserved slots, so ownership lookups are
//!   GC-safe (no raw-pointer keyed tables) and per-world state is freed by the class finalizer.
//! * GM traffic is bounded: at most [`MAX_GM_INFLIGHT_PER_WEBVIEW`] outstanding requests per
//!   `WebView` (typed `busy` error beyond that) and at most [`MAX_GM_PAYLOAD_BYTES`] per payload.
//! * `document.cookie`, password/OTP `.value` and `document.defaultView` read as empty from
//!   isolated scripted callers (see [`scripted_caller_is_isolated`]). Code that deliberately
//!   escalates into the page realm (for example through a DOM object's
//!   `.constructor.constructor`) is not stopped by this. True isolation needs per-world
//!   reflectors or an Xray-like membrane (ADR-0009).
//!
//! Limitation: the registry and GM queues are process-global, so they require Servo's
//! single-process mode (the current default).

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use js::context::JSContext;
use js::conversions::{ConversionResult, FromJSValConvertible, ToJSValConvertible};
use js::glue::{JS_GetReservedSlot, UncheckedUnwrapObject};
use js::jsapi::{
    CallArgs, CompartmentSpecifier, GetFunctionNativeReserved, GetNonCCWObjectGlobal,
    GetScriptedCallerGlobal, HandleValueArray, Heap, JS_EnumerateStandardClasses,
    JS_GetFunctionObject, JS_GlobalObjectTraceHook, JS_MayResolveStandardClass,
    JS_ResolveStandardClass, JS_SetReservedSlot, JSCLASS_FOREGROUND_FINALIZE,
    JSCLASS_GLOBAL_SLOT_COUNT, JSCLASS_IS_GLOBAL, JSCLASS_RESERVED_SLOTS_MASK,
    JSCLASS_RESERVED_SLOTS_SHIFT, JSClass, JSClassOps, JSContext as RawJSContext, JSObject,
    OnNewGlobalHookOption, SetFunctionNativeReserved,
};
use js::jsval::{DoubleValue, JSVal, NullValue, ObjectValue, PrivateValue, UndefinedValue};
use js::realm::{AutoRealm, CurrentRealm};
use js::rust::wrappers2::{
    Call, Compile1, CurrentGlobalOrNull, JS_ClearPendingException, JS_ExecuteScript,
    JS_IsExceptionPending, JS_NewGlobalObject, JS_WrapObject, JS_WrapValue,
    NewFunctionWithReserved,
};
use js::rust::{RealmOptions, Runtime, get_object_class, transform_str_to_source_text};
use script_bindings::js::{JS_DefineProperty, JS_GetProperty, PropertyFlags};
use script_bindings::principals::ServoJSPrincipals;
use script_bindings::reflector::DomObject;
use script_bindings::root::DomRoot;
use script_bindings::settings_stack::run_a_script;
use servo_base::id::{PipelineId, WebViewId};
use uuid::Uuid;

use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::html::htmlheadelement::HTMLHeadElement;
use crate::dom::node::NodeTraits;
use crate::dom::window::Window;
use crate::event_loop::script_thread::ScriptThread;
use crate::realms::enter_auto_realm;
use crate::scripting::script_execution::{ScriptOptions, fill_compile_options};

/// Prefix marking a `UserContentManager` script that only needs to run in subframes. This is a
/// performance hint for main-world scripts only (checked before SpiderMonkey parses the
/// script); it never routes code into an isolated world.
pub const SUBFRAME_ONLY_PREFIX: &str = "/* __RB_SUBFRAME_ONLY__ */\n";

/// Prefix shared by every engine-internal sentinel. Embedder `EvalJs` requests must reject any
/// script that starts with it; see [`is_reserved_engine_sentinel`].
pub const RESERVED_SENTINEL_PREFIX: &str = "/* __RB_";

/// Engine-internal wake-up sentinel evaluated on a `WebView` so its script thread services
/// pending live isolated-userscript injections and GM replies. It carries no data: everything
/// it acts on was queued from Rust, so evaluating it from anywhere is harmless.
pub const ENGINE_WAKE_SENTINEL: &str = "/* __RB_ENGINE_WAKE__ */";

/// Maximum number of isolated worlds (one per userscript) per `Window`.
pub const MAX_ISOLATED_WORLDS_PER_WINDOW: usize = 8;

/// Maximum number of outstanding GM requests per `WebView`; further calls fail with `busy`.
pub const MAX_GM_INFLIGHT_PER_WEBVIEW: usize = 64;

/// Hard engine-side cap on a single GM payload (the shell enforces a stricter default).
pub const MAX_GM_PAYLOAD_BYTES: usize = 256 * 1024;

/// GM requests unanswered for this long are failed with a timeout error.
const GM_REQUEST_TTL: Duration = Duration::from_secs(60);

const GM_SEND_UNAVAILABLE: f64 = 0.0;
const GM_SEND_BUSY: f64 = -1.0;
const GM_SEND_TOO_LARGE: f64 = -2.0;

/// Returns `true` when `script` begins with an engine-reserved sentinel. `EvalJs` always runs
/// in the main world and must reject these.
pub fn is_reserved_engine_sentinel(script: &str) -> bool {
    script.trim_start().starts_with(RESERVED_SENTINEL_PREFIX)
}

/// An isolated userscript registered out of band for a `WebView`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsolatedUserscriptSpec {
    pub script_id: String,
    pub run_at: String,
    pub no_frames: bool,
    pub source: String,
}

/// Outbound GM request emitted by an isolated world. `script_id` is read natively from the
/// world, never from JS arguments.
#[derive(Clone, Debug)]
pub struct UserscriptGmCall {
    pub webview_id: WebViewId,
    pub request_id: u64,
    pub script_id: String,
    pub op: String,
    pub payload_json: String,
}

/// Capability-checked GM reply delivered back to an isolated world.
#[derive(Clone, Debug)]
pub struct UserscriptGmReply {
    pub request_id: u64,
    pub ok: bool,
    pub result_json: String,
    pub error: Option<String>,
}

type GmRequestHandler = Box<dyn Fn(UserscriptGmCall) + Send + Sync>;

struct InflightRequest {
    webview_id: WebViewId,
    pipeline_id: PipelineId,
    script_id: String,
    started: Instant,
}

struct QueuedReply {
    script_id: String,
    reply: UserscriptGmReply,
}

#[derive(Default)]
struct GmState {
    inflight: HashMap<u64, InflightRequest>,
    replies: HashMap<PipelineId, VecDeque<QueuedReply>>,
}

impl GmState {
    fn inflight_for(&self, webview_id: WebViewId) -> usize {
        self.inflight
            .values()
            .filter(|r| r.webview_id == webview_id)
            .count()
    }

    fn push_reply(&mut self, pipeline_id: PipelineId, script_id: String, reply: UserscriptGmReply) {
        let queue = self.replies.entry(pipeline_id).or_default();
        if queue.len() >= MAX_GM_INFLIGHT_PER_WEBVIEW {
            queue.pop_front();
        }
        queue.push_back(QueuedReply { script_id, reply });
    }

    /// Fails requests older than [`GM_REQUEST_TTL`] so a silent shell cannot pin the cap.
    fn expire_stale(&mut self, now: Instant) {
        let stale: Vec<u64> = self
            .inflight
            .iter()
            .filter(|(_, r)| now.saturating_duration_since(r.started) >= GM_REQUEST_TTL)
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            if let Some(req) = self.inflight.remove(&id) {
                self.push_reply(
                    req.pipeline_id,
                    req.script_id,
                    UserscriptGmReply {
                        request_id: id,
                        ok: false,
                        result_json: String::new(),
                        error: Some("GM request timed out".to_owned()),
                    },
                );
            }
        }
    }
}

static GM_REQUEST_HANDLER: Mutex<Option<GmRequestHandler>> = Mutex::new(None);
static GM_STATE: Mutex<Option<GmState>> = Mutex::new(None);
static ISOLATED_REGISTRY: Mutex<Option<HashMap<WebViewId, Arc<Vec<IsolatedUserscriptSpec>>>>> =
    Mutex::new(None);
static LIVE_INJECTION_PENDING: Mutex<Option<HashSet<WebViewId>>> = Mutex::new(None);
static NEXT_GM_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

fn with_gm_state<R>(f: impl FnOnce(&mut GmState) -> R) -> R {
    let mut guard = GM_STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(GmState::default))
}

/// Registers the embedder callback invoked when an isolated world calls its GM dispatcher.
pub fn set_gm_request_handler(handler: GmRequestHandler) {
    let mut guard = GM_REQUEST_HANDLER.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(handler);
}

/// Replaces the isolated userscripts registered for `webview_id`. They run in every new
/// document of that `WebView` (honouring `no_frames`) and on [`queue_live_isolated_injection`].
pub fn set_isolated_userscripts(webview_id: WebViewId, scripts: Vec<IsolatedUserscriptSpec>) {
    let mut guard = ISOLATED_REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if scripts.is_empty() {
        map.remove(&webview_id);
    } else {
        map.insert(webview_id, Arc::new(scripts));
    }
}

/// Forgets every isolated userscript, pending live injection and queued GM state for a
/// `WebView` (tab closed or suspended).
pub fn clear_isolated_userscripts(webview_id: WebViewId) {
    set_isolated_userscripts(webview_id, Vec::new());
    if let Some(set) = LIVE_INJECTION_PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
    {
        set.remove(&webview_id);
    }
    with_gm_state(|state| state.inflight.retain(|_, r| r.webview_id != webview_id));
}

/// Marks the registered isolated userscripts of `webview_id` for injection into its current
/// top-level document on the next [`ENGINE_WAKE_SENTINEL`]. Already-injected scripts are skipped.
pub fn queue_live_isolated_injection(webview_id: WebViewId) {
    LIVE_INJECTION_PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashSet::new)
        .insert(webview_id);
}

/// Queues a GM reply. Replies for unknown or already-answered request ids are dropped.
/// Deliver with [`ENGINE_WAKE_SENTINEL`].
pub fn enqueue_gm_reply(_webview_id: WebViewId, reply: UserscriptGmReply) {
    with_gm_state(|state| {
        if let Some(req) = state.inflight.remove(&reply.request_id) {
            state.push_reply(req.pipeline_id, req.script_id, reply);
        }
    });
}

fn registered_isolated_userscripts(webview_id: WebViewId) -> Option<Arc<Vec<IsolatedUserscriptSpec>>> {
    ISOLATED_REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|map| map.get(&webview_id).cloned())
}

// ---------------------------------------------------------------------------
// Isolated global JSClass (GC-safe ownership + finalizer-owned per-world state)
// ---------------------------------------------------------------------------

/// Reserved slot holding a cross-compartment wrapper to the owning page `Document`.
const SLOT_OWNER_DOCUMENT: u32 = JSCLASS_GLOBAL_SLOT_COUNT;
/// Reserved slot holding `PrivateValue(Box<IsolatedWorldInfo>)`, freed by the class finalizer.
const SLOT_WORLD_INFO: u32 = JSCLASS_GLOBAL_SLOT_COUNT + 1;
const ISOLATED_EXTRA_SLOTS: u32 = 2;
/// Function reserved slot holding the native `script_id` string of a world's GM dispatcher.
const FN_SLOT_SCRIPT_ID: usize = 0;

struct IsolatedWorldInfo {
    webview_id: WebViewId,
    pipeline_id: PipelineId,
    script_id: String,
}

impl Drop for IsolatedWorldInfo {
    fn drop(&mut self) {
        let pipeline_id = self.pipeline_id;
        let script_id = std::mem::take(&mut self.script_id);
        with_gm_state(|state| {
            state.inflight.retain(|_, r| {
                !(r.pipeline_id == pipeline_id && r.script_id == script_id)
            });
            if let Some(queue) = state.replies.get_mut(&pipeline_id) {
                queue.retain(|q| q.script_id != script_id);
                if queue.is_empty() {
                    state.replies.remove(&pipeline_id);
                }
            }
        });
    }
}

#[expect(unsafe_code)]
unsafe extern "C" fn isolated_global_finalize(
    _gcx: *mut js::jsapi::JS::GCContext,
    obj: *mut JSObject,
) {
    let mut slot = UndefinedValue();
    unsafe { JS_GetReservedSlot(obj, SLOT_WORLD_INFO, &mut slot) };
    if !slot.is_undefined() && !slot.is_null() {
        let raw = slot.to_private() as *mut IsolatedWorldInfo;
        if !raw.is_null() {
            drop(unsafe { Box::from_raw(raw) });
        }
    }
}

static ISOLATED_GLOBAL_CLASS_OPS: JSClassOps = JSClassOps {
    addProperty: None,
    delProperty: None,
    enumerate: Some(JS_EnumerateStandardClasses),
    newEnumerate: None,
    resolve: Some(JS_ResolveStandardClass),
    mayResolve: Some(JS_MayResolveStandardClass),
    finalize: Some(isolated_global_finalize),
    call: None,
    construct: None,
    trace: Some(JS_GlobalObjectTraceHook),
};

static ISOLATED_GLOBAL_CLASS: JSClass = JSClass {
    name: c"RustinetIsolatedWorld".as_ptr(),
    flags: JSCLASS_IS_GLOBAL |
        JSCLASS_FOREGROUND_FINALIZE |
        (((JSCLASS_GLOBAL_SLOT_COUNT + ISOLATED_EXTRA_SLOTS) & JSCLASS_RESERVED_SLOTS_MASK) <<
            JSCLASS_RESERVED_SLOTS_SHIFT),
    cOps: &ISOLATED_GLOBAL_CLASS_OPS as *const JSClassOps,
    spec: ptr::null(),
    ext: ptr::null(),
    oOps: ptr::null(),
};

#[expect(unsafe_code)]
fn is_isolated_global(global: *mut JSObject) -> bool {
    !global.is_null() &&
        ptr::eq(unsafe { get_object_class(global) }, &ISOLATED_GLOBAL_CLASS)
}

#[expect(unsafe_code)]
fn world_info<'a>(global: *mut JSObject) -> Option<&'a IsolatedWorldInfo> {
    if !is_isolated_global(global) {
        return None;
    }
    let mut slot = UndefinedValue();
    unsafe { JS_GetReservedSlot(global, SLOT_WORLD_INFO, &mut slot) };
    if slot.is_undefined() || slot.is_null() {
        return None;
    }
    let raw = slot.to_private() as *const IsolatedWorldInfo;
    // SAFETY: the box lives until the global is finalized; callers hold the global alive.
    unsafe { raw.as_ref() }
}

/// Returns the owning page `Window` global when `global` is an isolated world, so Servo's
/// `GlobalScope` / microtask machinery associates isolated promises with their `Window`.
/// The owner is read from a traced reserved slot, so compacting GC cannot invalidate it.
#[expect(unsafe_code)]
pub(crate) fn owner_global_for_isolated(global: *mut JSObject) -> Option<*mut JSObject> {
    if !is_isolated_global(global) {
        return None;
    }
    let mut slot = UndefinedValue();
    unsafe { JS_GetReservedSlot(global, SLOT_OWNER_DOCUMENT, &mut slot) };
    if !slot.is_object() {
        return None;
    }
    let document = unsafe { UncheckedUnwrapObject(slot.to_object(), false) };
    if document.is_null() {
        return None;
    }
    let owner = unsafe { GetNonCCWObjectGlobal(document) };
    (!owner.is_null()).then_some(owner)
}

/// Returns `true` when the most recent scripted caller runs in an isolated world. DOM getters
/// reached through a cross-compartment wrapper run in the page realm, so the scripted caller,
/// not the current realm, identifies Plane A access.
#[expect(unsafe_code)]
pub(crate) fn scripted_caller_is_isolated() -> bool {
    let Some(cx) = Runtime::get() else {
        return false;
    };
    let global = unsafe { GetScriptedCallerGlobal(cx.as_ptr()) };
    is_isolated_global(global)
}

// ---------------------------------------------------------------------------
// Native GM dispatcher (one function per world, identity in reserved slots)
// ---------------------------------------------------------------------------

fn normalize_gm_payload(op: &str, payload_json: &str) -> Option<String> {
    let valid_op = !op.is_empty() &&
        op.len() <= 64 &&
        op.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    if !valid_op {
        return None;
    }
    let mut value: serde_json::Value = serde_json::from_str(payload_json).ok()?;
    let object = value.as_object_mut()?;
    // The op argument is authoritative; a conflicting payload "op" is overwritten.
    object.insert("op".to_owned(), serde_json::Value::String(op.to_owned()));
    serde_json::to_string(&value).ok()
}

/// JS signature (isolated realm only): `nativeSend(op, payloadJson) -> number`.
/// Returns a positive request id, `0` (unavailable/denied), `-1` (busy) or `-2` (too large).
#[expect(unsafe_code)]
unsafe extern "C" fn gm_native_send(
    raw_cx: *mut RawJSContext,
    argc: u32,
    vp: *mut JSVal,
) -> bool {
    let mut cx = unsafe { JSContext::from_ptr(NonNull::new(raw_cx).unwrap()) };
    let args = unsafe { CallArgs::from_vp(vp, argc) };
    let result = gm_native_send_impl(&mut cx, &args);
    args.rval().set(DoubleValue(result));
    true
}

#[expect(unsafe_code)]
fn gm_native_send_impl(cx: &mut JSContext, args: &CallArgs) -> f64 {
    let global = unsafe { CurrentGlobalOrNull(cx) };
    let Some(info) = world_info(global) else {
        return GM_SEND_UNAVAILABLE;
    };

    // Second, independent native identity source: the function's own reserved slot.
    rooted!(&in(cx) let slot_value = unsafe { *GetFunctionNativeReserved(args.callee(), FN_SLOT_SCRIPT_ID) });
    let slot_script_id = match String::from_jsval(cx, slot_value.handle(), ()) {
        Ok(ConversionResult::Success(s)) => s,
        _ => return GM_SEND_UNAVAILABLE,
    };
    if slot_script_id != info.script_id {
        return GM_SEND_UNAVAILABLE;
    }

    let read_arg = |cx: &mut JSContext, idx: u32| -> Option<String> {
        if idx >= args.argc_ {
            return None;
        }
        let value = unsafe { js::rust::HandleValue::from_raw(args.get(idx)) };
        match String::from_jsval(cx, value, ()) {
            Ok(ConversionResult::Success(s)) => Some(s),
            _ => None,
        }
    };
    let (Some(op), Some(payload_json)) = (read_arg(cx, 0), read_arg(cx, 1)) else {
        return GM_SEND_UNAVAILABLE;
    };
    if payload_json.len() > MAX_GM_PAYLOAD_BYTES {
        return GM_SEND_TOO_LARGE;
    }
    let Some(payload_json) = normalize_gm_payload(&op, &payload_json) else {
        return GM_SEND_UNAVAILABLE;
    };

    let request_id = NEXT_GM_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    let admitted = with_gm_state(|state| {
        state.expire_stale(Instant::now());
        if state.inflight_for(info.webview_id) >= MAX_GM_INFLIGHT_PER_WEBVIEW {
            return false;
        }
        state.inflight.insert(
            request_id,
            InflightRequest {
                webview_id: info.webview_id,
                pipeline_id: info.pipeline_id,
                script_id: info.script_id.clone(),
                started: Instant::now(),
            },
        );
        true
    });
    if !admitted {
        return GM_SEND_BUSY;
    }

    let call = UserscriptGmCall {
        webview_id: info.webview_id,
        request_id,
        script_id: info.script_id.clone(),
        op,
        payload_json,
    };
    let delivered = {
        let guard = GM_REQUEST_HANDLER.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(handler) => {
                handler(call);
                true
            },
            None => false,
        }
    };
    if !delivered {
        with_gm_state(|state| state.inflight.remove(&request_id));
        return GM_SEND_UNAVAILABLE;
    }
    request_id as f64
}

/// Compartment-private harness evaluated once per world. It captures every intrinsic it needs
/// before userscript code runs and returns `{ invoke, resolve }`, which Rust keeps on the
/// `Window`; nothing is attached to the isolated or page global. `dispatch` ignores the
/// caller-supplied script id: identity comes from the native dispatcher.
const ISOLATED_COMPARTMENT_HARNESS_JS: &str = r#"(function(nativeSend, sessionNonce, isTopFrame) {
  'use strict';
  const _call = Function.prototype.call;
  const uncurry = (fn) => _call.bind(fn);
  const _Promise = Promise;
  const _Error = Error;
  const _String = String;
  const _freeze = Object.freeze;
  const _stringify = JSON.stringify;
  const _parse = JSON.parse;
  const _Map = Map;
  const _mapGet = uncurry(Map.prototype.get);
  const _mapSet = uncurry(Map.prototype.set);
  const _mapDelete = uncurry(Map.prototype.delete);
  const _toLowerCase = uncurry(String.prototype.toLowerCase);
  const pending = new _Map();

  const applyInjectedStyle = (css) => {
    try {
      if (typeof css !== 'string' || !css.length || !document) return;
      const root = document.head || document.documentElement;
      if (!root) return;
      const st = document.createElement('style');
      st.setAttribute('data-rb-userscript-style', '1');
      st.textContent = css;
      root.appendChild(st);
    } catch (_) {}
  };

  const dispatch = (_ignoredScriptId, nonce, payload) => {
    if (nonce !== sessionNonce) {
      return _Promise.reject(new _Error('invalid userscript session nonce'));
    }
    if (!payload || typeof payload !== 'object' || typeof payload.op !== 'string') {
      return _Promise.reject(new _Error('malformed GM request payload'));
    }
    const op = _String(payload.op);
    let xhrCallbacks = null;
    let wirePayload = payload;
    if (op === 'xml_http_request' && payload.request && typeof payload.request === 'object') {
      const d = payload.request;
      xhrCallbacks = {
        onload: typeof d.onload === 'function' ? d.onload : null,
        onerror: typeof d.onerror === 'function' ? d.onerror : null,
      };
      wirePayload = {
        op: 'xml_http_request',
        page_origin: _String(payload.page_origin || ''),
        request: {
          method: _String(d.method || 'GET'),
          url: _String(d.url || ''),
          headers: (d.headers && typeof d.headers === 'object') ? d.headers : {},
          body: d.body != null ? _String(d.body) : null,
          timeout_ms: typeof d.timeout === 'number' ? d.timeout : (typeof d.timeout_ms === 'number' ? d.timeout_ms : null),
        },
      };
    }
    let payloadJson = '{}';
    try {
      payloadJson = _stringify(wirePayload);
    } catch (e) {
      return _Promise.reject(new _Error('failed to serialize GM payload: ' + _String(e)));
    }
    const reqId = nativeSend(op, payloadJson);
    if (reqId === -1) return _Promise.reject(new _Error('GM bridge busy'));
    if (reqId === -2) return _Promise.reject(new _Error('GM payload too large'));
    if (!(reqId > 0)) return _Promise.reject(new _Error('GM host dispatcher unavailable'));
    return new _Promise((resolve, reject) => {
      _mapSet(pending, reqId, { resolve, reject, op, xhrCallbacks });
    });
  };

  const resolve = (requestId, ok, resultJson, errorMsg) => {
    const entry = _mapGet(pending, requestId);
    if (!entry) return;
    _mapDelete(pending, requestId);
    if (!ok) {
      const err = new _Error(_String(errorMsg || 'GM request denied'));
      if (entry.xhrCallbacks && entry.xhrCallbacks.onerror) {
        try { entry.xhrCallbacks.onerror({ error: err.message }); } catch (_) {}
      }
      entry.reject(err);
      return;
    }
    let parsed = null;
    try {
      parsed = resultJson ? _parse(resultJson) : null;
    } catch (_) {
      parsed = resultJson;
    }
    if (entry.op === 'add_style' && parsed && typeof parsed.css === 'string') {
      applyInjectedStyle(parsed.css);
    }
    if (entry.op === 'xml_http_request' && parsed && typeof parsed === 'object') {
      const normalized = {
        status: parsed.status || 0,
        finalUrl: parsed.final_url || parsed.finalUrl || '',
        responseHeaders: parsed.response_headers || parsed.responseHeaders || {},
        responseText: parsed.response_text || parsed.responseText || '',
      };
      if (entry.xhrCallbacks && entry.xhrCallbacks.onload) {
        try { entry.xhrCallbacks.onload(normalized); } catch (_) {}
      }
      entry.resolve(normalized);
      return;
    }
    entry.resolve(parsed);
  };

  const invoke = (factoryFn, runAt, noFrames) => {
    if (noFrames && !isTopFrame) return;
    if (typeof factoryFn !== 'function') return;
    const run = () => {
      try {
        factoryFn(dispatch, sessionNonce);
      } catch (_) {}
    };
    const mode = _toLowerCase(_String(runAt || 'document-end'));
    if (mode === 'document-start' || !document || document.readyState !== 'loading') {
      run();
    } else {
      try {
        document.addEventListener('DOMContentLoaded', run, { once: true });
      } catch (_) {
        run();
      }
    }
  };

  return _freeze({ invoke, resolve });
})"#;

/// Web APIs forwarded from the page realm into each world. They are snapshotted when the first
/// world of a document is created; for worlds created at head-insertion time that is before any
/// page script runs. Late (live) injection snapshots whatever the page currently exposes.
const FORWARDED_WEB_APIS: &[&str] = &[
    "console",
    "setTimeout",
    "clearTimeout",
    "setInterval",
    "clearInterval",
    "requestAnimationFrame",
    "cancelAnimationFrame",
    "MutationObserver",
    "Event",
    "CustomEvent",
    "Node",
    "Element",
    "HTMLElement",
    "CSS",
    "getComputedStyle",
    "URL",
    "URLSearchParams",
    "atob",
    "btoa",
];

/// One userscript's isolated world, kept on the owning `Window` (GC-traced).
#[derive(JSTraceable)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct IsolatedWorld {
    script_id: String,
    global: Box<Heap<*mut JSObject>>,
    invoke: Box<Heap<*mut JSObject>>,
    resolve: Box<Heap<*mut JSObject>>,
}

/// A page Web API value snapshotted for forwarding into isolated worlds (GC-traced).
#[derive(JSTraceable)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct ApiSnapshotEntry {
    name: &'static str,
    value: Box<Heap<JSVal>>,
}

#[expect(unsafe_code)]
fn clear_pending_exception(cx: &mut CurrentRealm) {
    if unsafe { JS_IsExceptionPending(cx) } {
        unsafe { JS_ClearPendingException(cx) };
    }
}

#[expect(unsafe_code)]
fn compile_and_eval_in_current_realm(
    cx: &mut CurrentRealm,
    code: &str,
    filename: &str,
    mut rval: js::rust::MutableHandleValue,
) -> bool {
    let mut script_options = ScriptOptions::empty();
    script_options.set(ScriptOptions::ReturnsAValue, true);
    let options = fill_compile_options(cx, filename, script_options, None, 1);
    let mut source = transform_str_to_source_text(code);
    rooted!(&in(cx) let compiled = unsafe { Compile1(cx, options.ptr, &mut source) });
    if compiled.is_null() {
        clear_pending_exception(cx);
        return false;
    }
    let ok = unsafe { JS_ExecuteScript(cx, compiled.handle(), rval.reborrow()) };
    if !ok {
        clear_pending_exception(cx);
    }
    ok
}

/// Snapshots [`FORWARDED_WEB_APIS`] from the page realm into the `Window`'s traced storage once.
fn ensure_api_snapshot(cx: &mut JSContext, win: &Window) {
    if !win.isolated_api_snapshot().borrow().is_empty() {
        return;
    }
    let page_win_ptr = win.reflector().get_jsobject().get();
    let mut page_realm = enter_auto_realm(cx, win.as_global_scope());
    let page_cx = &mut page_realm.current_realm();
    rooted!(&in(page_cx) let page_win = page_win_ptr);
    for &name in FORWARDED_WEB_APIS {
        let Ok(c_name) = CString::new(name) else {
            continue;
        };
        rooted!(&in(page_cx) let mut value = UndefinedValue());
        if JS_GetProperty(page_cx, page_win.handle(), &c_name, value.handle_mut()) &&
            !value.get().is_undefined()
        {
            win.isolated_api_snapshot()
                .borrow_mut()
                .push(ApiSnapshotEntry {
                    name,
                    value: Heap::boxed(value.get()),
                });
        } else {
            clear_pending_exception(page_cx);
        }
    }
}

/// Creates the isolated world for `spec` on `win` and returns the index of the stored world.
#[expect(unsafe_code)]
fn create_isolated_world(cx: &mut JSContext, win: &Window, script_id: &str) -> Option<usize> {
    ensure_api_snapshot(cx, win);

    let page_doc_ptr = win.Document().reflector().get_jsobject().get();
    let page_loc_ptr = win.Location(cx).reflector().get_jsobject().get();
    let is_top_level = win.is_top_level();

    let mut options = RealmOptions::default();
    options.creationOptions_.compSpec_ = CompartmentSpecifier::NewCompartmentAndZone;
    options.creationOptions_.__bindgen_anon_1.comp_ = ptr::null_mut();
    // Same principal as the page: without Xrays, a different principal would make the DOM
    // inaccessible. Plane A is page-equivalent trust (see module docs).
    let principal = ServoJSPrincipals::new::<crate::DomTypeHolder>(&win.origin());

    rooted!(&in(cx) let isolated_global = unsafe {
        JS_NewGlobalObject(
            cx,
            &ISOLATED_GLOBAL_CLASS,
            principal.as_raw(),
            OnNewGlobalHookOption::FireOnNewGlobalHook,
            &*options,
        )
    });
    if isolated_global.is_null() {
        return None;
    }

    // Finalizer-owned identity; set before any JS can run in the world.
    let info = Box::new(IsolatedWorldInfo {
        webview_id: win.webview_id(),
        pipeline_id: win.pipeline_id(),
        script_id: script_id.to_owned(),
    });
    let info_value = PrivateValue(Box::into_raw(info) as *const libc::c_void);
    unsafe { JS_SetReservedSlot(isolated_global.get(), SLOT_WORLD_INFO, &info_value) };

    let iso_ptr = isolated_global.get();
    let mut iso_realm = AutoRealm::new(cx, NonNull::new(iso_ptr)?);
    let iso_cx = &mut iso_realm.current_realm();
    rooted!(&in(iso_cx) let iso_global = iso_ptr);

    // Owner document CCW in a traced reserved slot (GC-safe owner lookup).
    rooted!(&in(iso_cx) let mut owner_doc = page_doc_ptr);
    if !unsafe { JS_WrapObject(iso_cx, owner_doc.handle_mut()) } {
        clear_pending_exception(iso_cx);
        return None;
    }
    let owner_value = ObjectValue(owner_doc.get());
    unsafe { JS_SetReservedSlot(iso_global.get(), SLOT_OWNER_DOCUMENT, &owner_value) };

    let define_value = |iso_cx: &mut CurrentRealm, name: &std::ffi::CStr, value: JSVal| {
        rooted!(&in(iso_cx) let v = value);
        let _ = JS_DefineProperty(
            iso_cx,
            iso_global.handle(),
            name,
            v.handle(),
            PropertyFlags::ENUMERABLE,
        );
    };

    define_value(iso_cx, c"window", ObjectValue(iso_ptr));
    define_value(iso_cx, c"self", ObjectValue(iso_ptr));
    // Never expose a page window: subframes see `top === null` (so `top !== self`).
    define_value(
        iso_cx,
        c"top",
        if is_top_level {
            ObjectValue(iso_ptr)
        } else {
            NullValue()
        },
    );
    define_value(iso_cx, c"document", ObjectValue(owner_doc.get()));

    rooted!(&in(iso_cx) let mut location = page_loc_ptr);
    if unsafe { JS_WrapObject(iso_cx, location.handle_mut()) } {
        define_value(iso_cx, c"location", ObjectValue(location.get()));
    } else {
        clear_pending_exception(iso_cx);
    }

    let snapshot_len = win.isolated_api_snapshot().borrow().len();
    for index in 0..snapshot_len {
        let (name, value) = {
            let snapshot = win.isolated_api_snapshot().borrow();
            (snapshot[index].name, snapshot[index].value.get())
        };
        let Ok(c_name) = CString::new(name) else {
            continue;
        };
        rooted!(&in(iso_cx) let mut v = value);
        if unsafe { JS_WrapValue(iso_cx, v.handle_mut()) } {
            define_value(iso_cx, &c_name, v.get());
        } else {
            clear_pending_exception(iso_cx);
        }
    }

    // Per-world native dispatcher with the script id in a reserved slot.
    let raw_fn = unsafe {
        NewFunctionWithReserved(iso_cx, Some(gm_native_send), 2, 0, c"__rbGmNativeSend".as_ptr())
    };
    if raw_fn.is_null() {
        clear_pending_exception(iso_cx);
        return None;
    }
    rooted!(&in(iso_cx) let native_fn = unsafe { JS_GetFunctionObject(raw_fn) });
    rooted!(&in(iso_cx) let mut script_id_value = UndefinedValue());
    script_id.to_jsval(iso_cx, script_id_value.handle_mut());
    unsafe {
        SetFunctionNativeReserved(native_fn.get(), FN_SLOT_SCRIPT_ID, &script_id_value.get());
    }

    rooted!(&in(iso_cx) let mut harness_factory = UndefinedValue());
    if !compile_and_eval_in_current_realm(
        iso_cx,
        ISOLATED_COMPARTMENT_HARNESS_JS,
        "rust-browser://isolated-compartment/harness.js",
        harness_factory.handle_mut(),
    ) || !harness_factory.get().is_object()
    {
        return None;
    }

    let session_nonce = Uuid::new_v4().simple().to_string();
    rooted!(&in(iso_cx) let mut nonce_val = UndefinedValue());
    session_nonce.to_jsval(iso_cx, nonce_val.handle_mut());
    rooted!(&in(iso_cx) let mut is_top_val = UndefinedValue());
    is_top_level.to_jsval(iso_cx, is_top_val.handle_mut());

    rooted_vec!(let mut init_args);
    init_args.push(ObjectValue(native_fn.get()));
    init_args.push(nonce_val.get());
    init_args.push(is_top_val.get());
    let init_arg_array = HandleValueArray::from(&init_args);

    rooted!(&in(iso_cx) let undefined_this = UndefinedValue());
    rooted!(&in(iso_cx) let mut harness_val = UndefinedValue());
    let called = unsafe {
        Call(
            iso_cx,
            undefined_this.handle(),
            harness_factory.handle(),
            &init_arg_array,
            harness_val.handle_mut(),
        )
    };
    if !called || !harness_val.get().is_object() {
        clear_pending_exception(iso_cx);
        return None;
    }

    rooted!(&in(iso_cx) let harness = harness_val.get().to_object());
    rooted!(&in(iso_cx) let mut invoke_fn = UndefinedValue());
    rooted!(&in(iso_cx) let mut resolve_fn = UndefinedValue());
    if !JS_GetProperty(iso_cx, harness.handle(), c"invoke", invoke_fn.handle_mut()) ||
        !JS_GetProperty(iso_cx, harness.handle(), c"resolve", resolve_fn.handle_mut()) ||
        !invoke_fn.get().is_object() ||
        !resolve_fn.get().is_object()
    {
        clear_pending_exception(iso_cx);
        return None;
    }

    let mut worlds = win.isolated_worlds().borrow_mut();
    worlds.push(IsolatedWorld {
        script_id: script_id.to_owned(),
        global: Heap::boxed(iso_ptr),
        invoke: Heap::boxed(invoke_fn.get().to_object()),
        resolve: Heap::boxed(resolve_fn.get().to_object()),
    });
    Some(worlds.len() - 1)
}

/// Runs `spec` in its own isolated world on `win`, unless that script already has a world in
/// this document, frames are excluded, or the per-window world cap is reached.
#[expect(unsafe_code)]
fn execute_isolated_userscript(cx: &mut JSContext, win: &Window, spec: &IsolatedUserscriptSpec) {
    if spec.no_frames && !win.is_top_level() {
        return;
    }
    {
        let worlds = win.isolated_worlds().borrow();
        if worlds.iter().any(|w| w.script_id == spec.script_id) {
            return;
        }
        if worlds.len() >= MAX_ISOLATED_WORLDS_PER_WINDOW {
            warn!(
                "isolated world cap ({MAX_ISOLATED_WORLDS_PER_WINDOW}) reached; not running userscript {}",
                spec.script_id
            );
            return;
        }
    }

    run_a_script::<crate::DomTypeHolder, _, _>(cx, win.as_global_scope(), |cx| {
        let Some(index) = create_isolated_world(cx, win, &spec.script_id) else {
            return;
        };
        let (iso_ptr, invoke_ptr) = {
            let worlds = win.isolated_worlds().borrow();
            (worlds[index].global.get(), worlds[index].invoke.get())
        };

        let mut iso_realm = AutoRealm::new(cx, NonNull::new(iso_ptr).unwrap());
        let iso_cx = &mut iso_realm.current_realm();

        let body = spec.source.as_str();
        let trimmed_start = body.trim_start();
        let trimmed_end = body.trim_end();
        let factory_src = if trimmed_start.starts_with("/* rust-browser isolated userscript world:") &&
            trimmed_end.ends_with("})")
        {
            body.to_owned()
        } else {
            format!("(function(__rbHostDispatch, __rbSessionNonce) {{\n'use strict';\n{body}\n}})")
        };

        let filename = format!("rust-browser://userscript/{}.user.js", spec.script_id);
        rooted!(&in(iso_cx) let mut factory_val = UndefinedValue());
        if !compile_and_eval_in_current_realm(iso_cx, &factory_src, &filename, factory_val.handle_mut()) ||
            !factory_val.get().is_object()
        {
            return;
        }

        rooted!(&in(iso_cx) let invoke_fn = ObjectValue(invoke_ptr));
        rooted!(&in(iso_cx) let mut run_at_val = UndefinedValue());
        spec.run_at.to_jsval(iso_cx, run_at_val.handle_mut());
        rooted!(&in(iso_cx) let mut no_frames_val = UndefinedValue());
        spec.no_frames.to_jsval(iso_cx, no_frames_val.handle_mut());

        rooted_vec!(let mut invoke_args);
        invoke_args.push(factory_val.get());
        invoke_args.push(run_at_val.get());
        invoke_args.push(no_frames_val.get());
        let arg_array = HandleValueArray::from(&invoke_args);

        rooted!(&in(iso_cx) let undefined_this = UndefinedValue());
        rooted!(&in(iso_cx) let mut rval = UndefinedValue());
        let ok = unsafe {
            Call(
                iso_cx,
                undefined_this.handle(),
                invoke_fn.handle(),
                &arg_array,
                rval.handle_mut(),
            )
        };
        if !ok {
            clear_pending_exception(iso_cx);
        }
    });
}

/// Delivers queued GM replies for `win` into the matching isolated worlds.
#[expect(unsafe_code)]
fn flush_gm_replies_for_window(cx: &mut JSContext, win: &Window) {
    let replies: Vec<QueuedReply> = with_gm_state(|state| {
        state
            .replies
            .remove(&win.pipeline_id())
            .map(|q| q.into_iter().collect())
            .unwrap_or_default()
    });
    if replies.is_empty() {
        return;
    }

    run_a_script::<crate::DomTypeHolder, _, _>(cx, win.as_global_scope(), |cx| {
        for queued in replies {
            let target = {
                let worlds = win.isolated_worlds().borrow();
                worlds
                    .iter()
                    .find(|w| w.script_id == queued.script_id)
                    .map(|w| (w.global.get(), w.resolve.get()))
            };
            let Some((iso_ptr, resolve_ptr)) = target else {
                continue;
            };
            let Some(iso_nonnull) = NonNull::new(iso_ptr) else {
                continue;
            };
            let mut iso_realm = AutoRealm::new(cx, iso_nonnull);
            let iso_cx = &mut iso_realm.current_realm();

            let reply = queued.reply;
            rooted!(&in(iso_cx) let resolve_fn = ObjectValue(resolve_ptr));
            rooted!(&in(iso_cx) let req_id_val = DoubleValue(reply.request_id as f64));
            rooted!(&in(iso_cx) let mut ok_val = UndefinedValue());
            reply.ok.to_jsval(iso_cx, ok_val.handle_mut());
            rooted!(&in(iso_cx) let mut res_val = UndefinedValue());
            reply.result_json.to_jsval(iso_cx, res_val.handle_mut());
            rooted!(&in(iso_cx) let mut err_val = UndefinedValue());
            if let Some(err) = reply.error {
                err.to_jsval(iso_cx, err_val.handle_mut());
            }

            rooted_vec!(let mut args);
            args.push(req_id_val.get());
            args.push(ok_val.get());
            args.push(res_val.get());
            args.push(err_val.get());
            let arg_array = HandleValueArray::from(&args);

            rooted!(&in(iso_cx) let undefined_this = UndefinedValue());
            rooted!(&in(iso_cx) let mut rval = UndefinedValue());
            let ok = unsafe {
                Call(
                    iso_cx,
                    undefined_this.handle(),
                    resolve_fn.handle(),
                    &arg_array,
                    rval.handle_mut(),
                )
            };
            if !ok {
                clear_pending_exception(iso_cx);
            }
        }
    });
}

/// Services an [`ENGINE_WAKE_SENTINEL`] on the script thread that owns `win`: runs pending live
/// injections for its `WebView`, then flushes GM replies for every document on this thread.
pub(crate) fn service_engine_wake(cx: &mut JSContext, win: &Window) {
    let webview_id = win.webview_id();
    let live_pending = LIVE_INJECTION_PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .is_some_and(|set| set.remove(&webview_id));
    if live_pending &&
        let Some(specs) = registered_isolated_userscripts(webview_id)
    {
        for spec in specs.iter() {
            execute_isolated_userscript(cx, win, spec);
        }
    }

    let pipelines: Vec<PipelineId> = with_gm_state(|state| {
        state.expire_stale(Instant::now());
        state.replies.keys().copied().collect()
    });
    for pipeline_id in pipelines {
        if let Some(target) = ScriptThread::find_window(pipeline_id) {
            flush_gm_replies_for_window(cx, &target);
        }
    }
}

pub(crate) fn load_script(head: &HTMLHeadElement) {
    let doc = head.owner_document();
    let userscripts = doc.window().userscripts().to_owned();
    let isolated = registered_isolated_userscripts(doc.window().webview_id());
    if userscripts.is_empty() && isolated.is_none() {
        return;
    }
    let win = DomRoot::from_ref(doc.window());
    doc.add_delayed_task(task!(UserScriptExecute: |cx, win: DomRoot<Window>| {
        let is_top_level = win.is_top_level();
        for user_script in userscripts {
            let src = user_script.script();
            if src.starts_with(SUBFRAME_ONLY_PREFIX) && is_top_level {
                // Subframe-only bridge skipped before SpiderMonkey ever parses it.
                continue;
            }
            let global_scope = win.as_global_scope();
            let mut realm = enter_auto_realm(cx, global_scope);
            let page_cx = &mut realm.current_realm();
            _ = global_scope.evaluate_js_on_global(
                page_cx,
                src.into(),
                &user_script
                    .source_file()
                    .map(|path| path.to_string_lossy().to_string())
                    .unwrap_or_default(),
                None,
                None,
            );
        }
        if let Some(specs) = isolated {
            for spec in specs.iter() {
                execute_isolated_userscript(cx, &win, spec);
            }
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_sentinels_are_detected_after_leading_whitespace() {
        assert!(is_reserved_engine_sentinel(ENGINE_WAKE_SENTINEL));
        assert!(is_reserved_engine_sentinel(
            "  \n/* __RB_ISOLATED_USERSCRIPT__:{\"script_id\":\"x\"} */ 1"
        ));
        assert!(is_reserved_engine_sentinel(SUBFRAME_ONLY_PREFIX));
        assert!(!is_reserved_engine_sentinel("1 + 1 /* __RB_ENGINE_WAKE__ */"));
    }

    #[test]
    fn gm_payload_op_argument_overrides_payload_op() {
        let normalized =
            normalize_gm_payload("set_value", r#"{"op":"xml_http_request","key":"k"}"#).unwrap();
        let value: serde_json::Value = serde_json::from_str(&normalized).unwrap();
        assert_eq!(value["op"], "set_value");
        assert_eq!(value["key"], "k");
        assert!(normalize_gm_payload("Set-Value", "{}").is_none());
        assert!(normalize_gm_payload("set_value", "[1,2]").is_none());
        assert!(normalize_gm_payload("set_value", "not json").is_none());
    }
}
