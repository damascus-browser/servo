/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::collections::VecDeque;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsval::UndefinedValue;
use script_bindings::domstring::TracedDOMString;
use script_bindings::num::Finite;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::{Dom, DomRoot};
use servo_base::generic_channel::{GenericCallback, GenericSend};
use servo_url::ServoUrl;
use storage_traits::cache_storage::{CacheStorageThreadMessage, CacheStorageThreadResponse};

use crate::dom::bindings::codegen::Bindings::CacheBinding::CacheMethods;
use crate::dom::bindings::codegen::Bindings::HeadersBinding::HeadersMethods;
use crate::dom::bindings::codegen::Bindings::RequestBinding::RequestMethods;
use crate::dom::bindings::codegen::Bindings::ResponseBinding::ResponseMethods;
use crate::dom::bindings::codegen::GenericBindings::CacheBinding::CacheQueryOptions;
use crate::dom::bindings::codegen::UnionTypes::RequestOrUSVString;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::{ByteString, DOMString};
use crate::dom::fetch::request::Request;
use crate::dom::fetch::response::Response;
use crate::dom::globalscope::GlobalScope;
use crate::dom::{Promise, RootedPromise, TracedPromise};

/// Maximum number of in-memory Cache API entries permitted per origin (`GlobalScope`).
const MAX_CACHE_ENTRIES_PER_ORIGIN: usize = 512;
/// Maximum estimated in-memory Cache API byte footprint permitted per origin (`GlobalScope`).
const MAX_CACHE_BYTES_PER_ORIGIN: usize = 32 * 1024 * 1024;
/// Minimum per-entry accounting overhead when a response omits `Content-Length`.
const MIN_CACHE_ENTRY_BYTES: usize = 4096;

/// An in-memory request/response entry stored inside a named Service Worker [`Cache`].
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
#[derive(JSTraceable, MallocSizeOf)]
pub(crate) struct CachedCacheEntry {
    pub(crate) url: String,
    pub(crate) method: String,
    pub(crate) estimated_bytes: usize,
    pub(crate) response: Dom<Response>,
}

fn estimate_cache_entry_bytes(
    cx: &mut JSContext,
    url: &str,
    method: &str,
    response: &Response,
) -> usize {
    let header_len = response
        .Headers(cx)
        .Get(ByteString::new(b"content-length".to_vec()))
        .ok()
        .flatten()
        .and_then(|v| std::str::from_utf8(&v).ok()?.trim().parse::<usize>().ok())
        .unwrap_or(0);
    url.len()
        .saturating_add(method.len())
        .saturating_add(header_len.max(MIN_CACHE_ENTRY_BYTES))
}

fn resolve_cache_request(
    global: &GlobalScope,
    request: &RequestOrUSVString,
) -> Result<(String, String), Error> {
    match request {
        RequestOrUSVString::Request(req) => {
            let url = req.Url().0;
            let method = String::from_utf8_lossy(&req.Method()).to_ascii_uppercase();
            Ok((url, method))
        },
        RequestOrUSVString::USVString(raw) => {
            let parsed = global
                .api_base_url()
                .join(&raw.0)
                .map_err(|_| Error::Type(c"Invalid cache request URL".to_owned()))?;
            Ok((parsed.into_string(), "GET".to_owned()))
        },
    }
}

fn cache_entry_matches(
    entry: &CachedCacheEntry,
    query_url: &str,
    query_method: &str,
    options: &CacheQueryOptions,
) -> bool {
    if !options.ignoreMethod && !entry.method.eq_ignore_ascii_case(query_method) {
        return false;
    }
    if options.ignoreSearch {
        let entry_base = entry.url.split(['?', '#']).next().unwrap_or(&entry.url);
        let query_base = query_url.split(['?', '#']).next().unwrap_or(query_url);
        entry_base == query_base
    } else {
        let entry_no_frag = entry.url.split('#').next().unwrap_or(&entry.url);
        let query_no_frag = query_url.split('#').next().unwrap_or(query_url);
        entry_no_frag == query_no_frag
    }
}

/// <https://w3c.github.io/ServiceWorker/#cache>
#[dom_struct]
pub(crate) struct Cache {
    reflector_: Reflector,

    /// The name used to identify
    /// <https://w3c.github.io/ServiceWorker/#dfn-relevant-request-response-list>
    name: TracedDOMString,

    #[no_trace]
    callback: RefCell<Option<GenericCallback<CacheStorageThreadResponse>>>,

    // Dequeue of pending promises for backend operations.
    pending_promises: RefCell<VecDeque<TracedPromise>>,
}

impl Cache {
    fn new_inherited(name: DOMString) -> Cache {
        Cache {
            reflector_: Reflector::new(),
            name: name.traced(),
            callback: Default::default(),
            pending_promises: Default::default(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope, name: DOMString) -> DomRoot<Cache> {
        reflect_dom_object(cx, Box::new(Cache::new_inherited(name)), global)
    }

    /// Setup the callback to the backend service, if this hasn't been done already.
    pub(crate) fn get_or_setup_callback(&self) -> GenericCallback<CacheStorageThreadResponse> {
        if let Some(cb) = self.callback.borrow().as_ref() {
            return cb.clone();
        }

        let global = self.global();
        let response_listener = Trusted::new(self);

        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let callback = GenericCallback::new(move |message| {
            let response_listener = response_listener.clone();
            let response = match message {
                Ok(inner) => Some(inner),
                Err(err) => {
                    error!("Error in Cache callback {:?}.", err);
                    None
                },
            };
            task_source.queue(task!(set_request_result_to_database: move |cx| {
                let cache = response_listener.root();
                cache.handle_response(cx, response)
            }));
        })
        .expect("Could not create Cache callback");

        *self.callback.borrow_mut() = Some(callback.clone());

        callback
    }

    fn handle_response(&self, cx: &mut JSContext, response: Option<CacheStorageThreadResponse>) {
        let response = match response {
            Some(response) => response,
            None => {
                let Some(promise) = self
                    .pending_promises
                    .borrow_mut()
                    .pop_front()
                    .map(|promise| promise.root(cx))
                else {
                    error!("No pending promise for Cache response.");
                    return;
                };
                promise.reject_error(
                    cx,
                    Error::Operation(Some("No response from Cache backend.".to_string())),
                );
                return;
            },
        };
        match response {
            // <https://w3c.github.io/ServiceWorker/#cache-keys>
            CacheStorageThreadResponse::KeysResult(results) => {
                // Step 5.4: Queue a task,
                // on promise’s relevant settings object’s responsible event loop using the DOM manipulation task source,
                // to perform the following steps:
                // Note: we are inside the task.

                // Step 5.4.1: Let requestList be a list.
                let mut request_list: Vec<DomRoot<Request>> = Vec::new();

                let Some(promise) = self
                    .pending_promises
                    .borrow_mut()
                    .pop_front()
                    .map(|promise| promise.root(cx))
                else {
                    debug_assert!(false, "No pending promise for Cache KeysResult response.");
                    return;
                };

                // Step 5.4.2: For each request of requests:
                // Step 5.4.2.1: Add a new Request object associated with request
                // and a new associated Headers object whose guard is "immutable" to requestList.
                for url in results.unwrap_or_default() {
                    let Ok(url) = ServoUrl::parse(&url) else {
                        promise.reject_error(cx, Error::Type(c"Invalid URL".to_owned()));
                        return;
                    };
                    let request =
                        Request::new(cx, &self.global(), None, url, None /* state */);
                    // TODO: associate request with a header.
                    request_list.push(request);
                }

                // Step 5.4.3: Resolve promise with a frozen array created from requestList, in realm.
                promise.resolve_native(cx, &request_list);
            },
            CacheStorageThreadResponse::DeleteCacheResult(_result) => debug_assert!(
                false,
                "Unexpected DeleteCacheResult response in Cache handle_response."
            ),
            CacheStorageThreadResponse::HasCacheResult(_result) => debug_assert!(
                false,
                "Unexpected HasCacheResult response in Cache handle_response."
            ),
            CacheStorageThreadResponse::OpenCacheResult { .. } => debug_assert!(
                false,
                "Unexpected OpenCacheResult response in Cache handle_response."
            ),
            CacheStorageThreadResponse::CacheNames(_) => debug_assert!(
                false,
                "Unexpected CacheNames response in Cache handle_response."
            ),
        }
    }
}

impl CacheMethods<crate::DomTypeHolder> for Cache {
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-match>
    fn Match_(
        &self,
        cx: &mut JSContext,
        request: RequestOrUSVString,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);
        let (query_url, query_method) = match resolve_cache_request(&global, &request) {
            Ok(pair) => pair,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };
        if !options.ignoreMethod && !query_method.eq_ignore_ascii_case("GET") {
            promise.resolve_native(cx, &UndefinedValue());
            return promise;
        }
        let cache_name = self.name.to_string();
        let matched = {
            let map = global.cache_entries();
            map.get(&cache_name).and_then(|entries| {
                entries
                    .iter()
                    .find(|entry| cache_entry_matches(entry, &query_url, &query_method, options))
                    .map(|entry| DomRoot::from_ref(&*entry.response))
            })
        };
        match matched {
            Some(stored) => match stored.Clone(cx) {
                Ok(cloned) => promise.resolve_native(cx, &cloned),
                Err(err) => promise.reject_error(cx, err),
            },
            None => promise.resolve_native(cx, &UndefinedValue()),
        }
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-put>
    fn Put(
        &self,
        cx: &mut JSContext,
        request: RequestOrUSVString,
        response: &Response,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);
        let (req_url, req_method) = match resolve_cache_request(&global, &request) {
            Ok(pair) => pair,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };
        if !(req_url.starts_with("http://") || req_url.starts_with("https://")) {
            promise.reject_error(cx, Error::Type(c"Cache.put requires http/https URL".to_owned()));
            return promise;
        }
        if !req_method.eq_ignore_ascii_case("GET") {
            promise.reject_error(cx, Error::Type(c"Cache.put only supports GET requests".to_owned()));
            return promise;
        }
        if response.Status() == 206 {
            promise.reject_error(cx, Error::Type(c"Cache.put does not support 206 Partial Content".to_owned()));
            return promise;
        }
        let cloned = match response.Clone(cx) {
            Ok(resp) => resp,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };
        let entry_bytes = estimate_cache_entry_bytes(cx, &req_url, &req_method, &cloned);
        let cache_name = self.name.to_string();
        let mut map = global.cache_entries_mut();
        let (mut total_entries, mut total_bytes) = (0usize, 0usize);
        for (name, list) in map.iter() {
            for e in list {
                if name == &cache_name && e.url == req_url && e.method.eq_ignore_ascii_case(&req_method) {
                    continue;
                }
                total_entries = total_entries.saturating_add(1);
                total_bytes = total_bytes.saturating_add(e.estimated_bytes);
            }
        }
        if total_entries.saturating_add(1) > MAX_CACHE_ENTRIES_PER_ORIGIN ||
            total_bytes.saturating_add(entry_bytes) > MAX_CACHE_BYTES_PER_ORIGIN
        {
            drop(map);
            promise.reject_error(
                cx,
                Error::QuotaExceeded {
                    quota: Some(Finite::wrap(MAX_CACHE_BYTES_PER_ORIGIN as f64)),
                    requested: Some(Finite::wrap(total_bytes.saturating_add(entry_bytes) as f64)),
                },
            );
            return promise;
        }
        let entries = map.entry(cache_name).or_default();
        entries.retain(|e| !(e.url == req_url && e.method.eq_ignore_ascii_case(&req_method)));
        entries.push(CachedCacheEntry {
            url: req_url,
            method: req_method,
            estimated_bytes: entry_bytes,
            response: Dom::from_ref(&*cloned),
        });
        promise.resolve_native(cx, &());
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-delete>
    fn Delete(
        &self,
        cx: &mut JSContext,
        request: RequestOrUSVString,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);
        let (query_url, query_method) = match resolve_cache_request(&global, &request) {
            Ok(pair) => pair,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };
        if !options.ignoreMethod && !query_method.eq_ignore_ascii_case("GET") {
            promise.resolve_native(cx, &false);
            return promise;
        }
        let cache_name = self.name.to_string();
        let deleted = {
            let mut map = global.cache_entries_mut();
            if let Some(entries) = map.get_mut(&cache_name) {
                let before = entries.len();
                entries.retain(|e| !cache_entry_matches(e, &query_url, &query_method, options));
                entries.len() < before
            } else {
                false
            }
        };
        promise.resolve_native(cx, &deleted);
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-keys>
    fn Keys(
        &self,
        cx: &mut JSContext,
        request: Option<RequestOrUSVString>,
        _options: &CacheQueryOptions,
    ) -> RootedPromise {
        // Step 1: Let r be null.
        let mut r: Option<DomRoot<Request>> = None;

        // Step 3: Let realm be this’s relevant realm.
        // Note: the global is used as the realm; step re-ordered to make it available in Step 2.
        let global = self.global();

        // Step 4: Let promise be a new promise.
        // Note: step re-ordered to make it available in Step 2.
        let promise = Promise::new(cx, &global);

        // Step 2: If the optional argument request is not omitted, then:
        if let Some(request) = request {
            // Step 2.1: If request is a Request object, then:
            if let RequestOrUSVString::Request(request) = request {
                // Step 2.1.1: Set r to request.
                r = Some(request);
            // Step 2.2: Else if request is a string, then:
            } else if let RequestOrUSVString::USVString(request_string) = request {
                // Step 2.2.1: Set r to the associated request of the result of
                // invoking the initial value of Request as
                // constructor with request as its argument.
                let Ok(url) = ServoUrl::parse(&request_string) else {
                    // If this throws an exception, return a promise rejected with that exception.
                    // Note: only the url parse can error.
                    promise.reject_error(cx, Error::Type(c"Invalid URL".to_owned()));
                    return promise;
                };
                let request = Request::new(cx, &global, None, url, None /* state */);
                r = Some(request);
            }
        }

        // TODO: use r in the backend.
        let _ = r;

        // Step 5: Run these substeps in parallel:
        let callback = self.get_or_setup_callback();
        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::Keys {
                cache_name: self.name.to_string(),
                callback,
                origin: global.origin().immutable().clone(),
            })
            .is_err()
        {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_string())),
            );
            return promise;
        }

        self.pending_promises
            .borrow_mut()
            .push_back(promise.to_traced());

        promise
    }
}
