/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::HandleValue;
use js::realm::CurrentRealm;
use script_bindings::callback::{ExceptionHandling, TracedCallback};
use script_bindings::cell::DomRefCell;
use script_bindings::error::{Error, ErrorResult};
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::root::{Dom, DomRoot};
use script_bindings::str::{DOMString, USVString};
use script_bindings::trace::RootedTraceableBox;
use servo_constellation_traits::StructuredSerializedData;
use servo_url::ServoUrl;
use stylo_atoms::Atom;

use crate::dom::abortcontroller::AbortController;
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::NavigateEventBinding::NavigationInterceptHandler;
use crate::dom::bindings::codegen::Bindings::NavigationBinding::{
    NavigationHistoryBehavior, NavigationMethods, NavigationNavigateOptions, NavigationOptions,
    NavigationReloadOptions, NavigationResult, NavigationType, NavigationUpdateCurrentEntryOptions,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::bindings::structuredclone;
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::promise::Promise;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::dom::window::Window;
use crate::dom::window::navigateevent::NavigateEvent;
use crate::dom::window::navigationactivation::NavigationActivation;
use crate::dom::window::navigationcurrententrychangeevent::NavigationCurrentEntryChangeEvent;
use crate::dom::window::navigationdestination::NavigationDestination;
use crate::dom::window::navigationhistoryentry::NavigationHistoryEntry;
use crate::dom::window::navigationtransition::NavigationTransition;
use crate::dom::RootedPromise;
use crate::realms::enter_auto_realm;

/// <https://html.spec.whatwg.org/multipage/nav-history-apis.html#navigation-interface>
#[dom_struct]
pub(crate) struct Navigation {
    eventtarget: EventTarget,
    window: Dom<Window>,
    entries: DomRefCell<Vec<Dom<NavigationHistoryEntry>>>,
    current_index: Cell<usize>,
    transition: MutNullableDom<NavigationTransition>,
    activation: MutNullableDom<NavigationActivation>,
}

#[derive(Clone, JSTraceable, MallocSizeOf)]
struct InterceptCompletion {
    navigation: Dom<Navigation>,
    entry: Dom<NavigationHistoryEntry>,
    finished: crate::dom::TracedPromise,
    transition_finished: crate::dom::TracedPromise,
    #[ignore_malloc_size_of = "Rc"]
    remaining: Rc<Cell<usize>>,
    #[ignore_malloc_size_of = "Rc"]
    failed: Rc<Cell<bool>>,
    is_rejection: bool,
}

impl Callback for InterceptCompletion {
    fn callback(&self, cx: &mut CurrentRealm, v: HandleValue) {
        if self.failed.get() {
            return;
        }
        if self.is_rejection {
            self.failed.set(true);
            self.finished.reject_native(cx, &v);
            self.transition_finished.reject_native(cx, &v);
            self.navigation.transition.set(None);
            self.navigation
                .upcast::<EventTarget>()
                .fire_event(&mut *cx, Atom::from("navigateerror"));
            return;
        }
        let rem = self.remaining.get().saturating_sub(1);
        self.remaining.set(rem);
        if rem == 0 {
            self.finished.resolve_native(cx, &self.entry);
            self.transition_finished.resolve_native(cx, &());
            self.navigation.transition.set(None);
            self.navigation
                .upcast::<EventTarget>()
                .fire_event(&mut *cx, Atom::from("navigatesuccess"));
        }
    }
}

impl Navigation {
    pub(crate) fn new(cx: &mut JSContext, window: &Window) -> DomRoot<Self> {
        let initial_url = window.get_url().as_str().to_string();
        let initial_entry =
            NavigationHistoryEntry::new(cx, window, Some(initial_url), None, 0, true, None);
        let activation =
            NavigationActivation::new(cx, window, None, &initial_entry, NavigationType::Push);
        reflect_dom_object(
            cx,
            Box::new(Self {
                eventtarget: EventTarget::new_inherited(),
                window: Dom::from_ref(window),
                entries: DomRefCell::new(vec![Dom::from_ref(&*initial_entry)]),
                current_index: Cell::new(0),
                transition: Default::default(),
                activation: MutNullableDom::new(Some(&activation)),
            }),
            window,
        )
    }

    fn current_entry_root(&self) -> Option<DomRoot<NavigationHistoryEntry>> {
        let entries = self.entries.borrow();
        entries
            .get(self.current_index.get())
            .map(|e| DomRoot::from_ref(&**e))
    }

    fn rejected_result(
        cx: &mut CurrentRealm,
        err: Error,
    ) -> RootedTraceableBox<NavigationResult> {
        let committed = Promise::new_in_realm(cx);
        let finished = Promise::new_in_realm(cx);
        committed.reject_error(cx, err.clone());
        finished.reject_error(cx, err);
        RootedTraceableBox::new(NavigationResult {
            committed: Some(committed.to_traced()),
            finished: Some(finished.to_traced()),
        })
    }

    fn serialize_js_val(
        cx: &mut JSContext,
        val: HandleValue,
    ) -> Result<Option<StructuredSerializedData>, Error> {
        if val.is_undefined() {
            return Ok(None);
        }
        structuredclone::write(cx, val, None).map(Some)
    }

    fn run_intercept_handlers(
        &self,
        cx: &mut CurrentRealm,
        handlers: Vec<TracedCallback<NavigationInterceptHandler>>,
        entry: &NavigationHistoryEntry,
        finished: RootedPromise,
        transition_finished: RootedPromise,
    ) {
        if handlers.is_empty() {
            finished.resolve_native(cx, entry);
            transition_finished.resolve_native(cx, &());
            self.transition.set(None);
            self.upcast::<EventTarget>()
                .fire_event(&mut *cx, Atom::from("navigatesuccess"));
            return;
        }
        let remaining = Rc::new(Cell::new(handlers.len()));
        let failed = Rc::new(Cell::new(false));
        for handler in handlers {
            match handler.Call__(&mut *cx, ExceptionHandling::Report) {
                Ok(promise) => {
                    let native_handler = PromiseNativeHandler::new(
                        &mut *cx,
                        self.window.as_global_scope(),
                        Some(Box::new(InterceptCompletion {
                            navigation: Dom::from_ref(self),
                            entry: Dom::from_ref(entry),
                            finished: finished.to_traced(),
                            transition_finished: transition_finished.to_traced(),
                            remaining: remaining.clone(),
                            failed: failed.clone(),
                            is_rejection: false,
                        })),
                        Some(Box::new(InterceptCompletion {
                            navigation: Dom::from_ref(self),
                            entry: Dom::from_ref(entry),
                            finished: finished.to_traced(),
                            transition_finished: transition_finished.to_traced(),
                            remaining: remaining.clone(),
                            failed: failed.clone(),
                            is_rejection: true,
                        })),
                    );
                    promise.append_native_handler(cx, &native_handler);
                },
                Err(err) => {
                    if !failed.get() {
                        failed.set(true);
                        finished.reject_error(cx, err.clone());
                        transition_finished.reject_error(cx, err);
                        self.transition.set(None);
                        self.upcast::<EventTarget>()
                            .fire_event(&mut *cx, Atom::from("navigateerror"));
                    }
                    return;
                },
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn perform_navigation(
        &self,
        cx: &mut CurrentRealm,
        nav_type: NavigationType,
        target_url: ServoUrl,
        target_index: Option<usize>,
        state: Option<StructuredSerializedData>,
        info: HandleValue,
    ) -> RootedTraceableBox<NavigationResult> {
        let Some(from_entry) = self.current_entry_root() else {
            return Self::rejected_result(cx, Error::InvalidState(None));
        };

        let cur_url = self.window.get_url();
        let same_origin = cur_url.origin() == target_url.origin();
        let mut cur_no_frag = cur_url.clone();
        cur_no_frag.set_fragment(None);
        let mut tgt_no_frag = target_url.clone();
        tgt_no_frag.set_fragment(None);
        let hash_change = cur_no_frag == tgt_no_frag && cur_url.fragment() != target_url.fragment();
        let can_intercept = same_origin;

        let (dest_key, dest_id, dest_index, dest_same_doc) = if let Some(idx) = target_index {
            let entries = self.entries.borrow();
            let e = &entries[idx];
            (e.key_string(), e.id_string(), idx as i64, true)
        } else {
            let next_idx = match nav_type {
                NavigationType::Replace | NavigationType::Reload => self.current_index.get() as i64,
                _ => (self.current_index.get() + 1) as i64,
            };
            (
                match nav_type {
                    NavigationType::Replace | NavigationType::Reload => from_entry.key_string(),
                    _ => String::new(),
                },
                String::new(),
                next_idx,
                hash_change || same_origin,
            )
        };

        let dest_state = state.as_ref().map(|s| {
            let mut c = StructuredSerializedData::default();
            c.serialized = s.serialized.clone();
            c
        });
        let destination = NavigationDestination::new(
            &mut *cx,
            &self.window,
            target_url.as_str().to_string(),
            dest_key,
            dest_id,
            dest_index,
            dest_same_doc,
            dest_state,
        );

        let abort_ctrl = AbortController::new_with_proto(
            &mut *cx,
            self.window.as_global_scope(),
            None,
        );
        let signal = abort_ctrl.signal();

        let navigate_event = NavigateEvent::new(
            &mut *cx,
            &self.window,
            Atom::from("navigate"),
            false,
            true,
            nav_type,
            &destination,
            can_intercept,
            false,
            hash_change,
            &signal,
            info,
        );
        navigate_event
            .upcast::<Event>()
            .fire(&mut *cx, self.upcast::<EventTarget>());

        if navigate_event.upcast::<Event>().DefaultPrevented() {
            return Self::rejected_result(
                cx,
                Error::Abort(Some("Navigation was canceled".into())),
            );
        }

        let intercepted = navigate_event.was_intercepted();
        let handlers = navigate_event.take_handlers();

        let committed = Promise::new_in_realm(cx);
        let finished = Promise::new_in_realm(cx);
        let transition_finished = Promise::new_in_realm(cx);

        let new_entry = match nav_type {
            NavigationType::Traverse => {
                let idx = target_index.unwrap_or(self.current_index.get());
                self.current_index.set(idx);
                DomRoot::from_ref(&*self.entries.borrow()[idx])
            },
            NavigationType::Replace => {
                let idx = self.current_index.get();
                let entry = NavigationHistoryEntry::new(
                    &mut *cx,
                    &self.window,
                    Some(target_url.as_str().to_string()),
                    Some(from_entry.key_string()),
                    idx as i64,
                    true,
                    state,
                );
                self.entries.borrow_mut()[idx] = Dom::from_ref(&*entry);
                entry
            },
            NavigationType::Reload => {
                let idx = self.current_index.get();
                let final_state = state.or_else(|| from_entry.clone_serialized_state());
                let entry = NavigationHistoryEntry::new(
                    &mut *cx,
                    &self.window,
                    Some(target_url.as_str().to_string()),
                    Some(from_entry.key_string()),
                    idx as i64,
                    true,
                    final_state,
                );
                self.entries.borrow_mut()[idx] = Dom::from_ref(&*entry);
                entry
            },
            NavigationType::Push => {
                let new_idx = self.current_index.get() + 1;
                let disposed: Vec<DomRoot<NavigationHistoryEntry>> = {
                    let mut entries = self.entries.borrow_mut();
                    let tail = entries.split_off(new_idx);
                    tail.into_iter().map(|e| DomRoot::from_ref(&*e)).collect()
                };
                for old in disposed {
                    old.set_index(-1);
                    old.upcast::<EventTarget>()
                        .fire_event(&mut *cx, Atom::from("dispose"));
                }
                let entry = NavigationHistoryEntry::new(
                    &mut *cx,
                    &self.window,
                    Some(target_url.as_str().to_string()),
                    None,
                    new_idx as i64,
                    true,
                    state,
                );
                self.entries.borrow_mut().push(Dom::from_ref(&*entry));
                self.current_index.set(new_idx);
                entry
            },
        };

        // Update document URL for same-document navigations (intercepted, hash change, or same-origin).
        if intercepted || hash_change || same_origin {
            self.window.Document().set_url(target_url);
        }

        let transition = NavigationTransition::new(
            &mut *cx,
            &self.window,
            nav_type,
            &from_entry,
            transition_finished.clone(),
        );
        self.transition.set(Some(&transition));

        let activation = NavigationActivation::new(
            &mut *cx,
            &self.window,
            Some(&from_entry),
            &new_entry,
            nav_type,
        );
        self.activation.set(Some(&activation));

        // Fire `currententrychange` synchronously per WHATWG spec.
        let change_ev = NavigationCurrentEntryChangeEvent::new(
            &mut *cx,
            &self.window,
            Atom::from("currententrychange"),
            false,
            false,
            Some(nav_type),
            &from_entry,
        );
        change_ev
            .upcast::<Event>()
            .fire(&mut *cx, self.upcast::<EventTarget>());

        committed.resolve_native(cx, &new_entry);

        if intercepted {
            self.run_intercept_handlers(
                cx,
                handlers,
                &new_entry,
                finished.clone(),
                transition_finished,
            );
        } else {
            let trusted_nav = Trusted::new(self);
            let trusted_entry = Trusted::new(&*new_entry);
            let fin_trusted = crate::dom::bindings::refcounted::TrustedPromise::new(&finished);
            let tr_trusted =
                crate::dom::bindings::refcounted::TrustedPromise::new(&transition_finished);
            self.window
                .as_global_scope()
                .task_manager()
                .dom_manipulation_task_source()
                .queue(task!(finish_navigation: move |cx| {
                    let nav = trusted_nav.root();
                    let entry = trusted_entry.root();
                    let fin = fin_trusted.root(cx);
                    let tr = tr_trusted.root(cx);
                    let mut realm = enter_auto_realm(cx, nav.window.as_global_scope());
                    let realm_cx = &mut realm.current_realm();
                    fin.resolve_native(realm_cx, &entry);
                    tr.resolve_native(realm_cx, &());
                    nav.transition.set(None);
                    nav.upcast::<EventTarget>()
                        .fire_event(&mut *realm_cx, Atom::from("navigatesuccess"));
                }));
        }

        RootedTraceableBox::new(NavigationResult {
            committed: Some(committed.to_traced()),
            finished: Some(finished.to_traced()),
        })
    }
}

impl NavigationMethods<crate::DomTypeHolder> for Navigation {
    fn Entries(&self) -> Vec<DomRoot<NavigationHistoryEntry>> {
        self.entries
            .borrow()
            .iter()
            .map(|e| DomRoot::from_ref(&**e))
            .collect()
    }

    fn GetCurrentEntry(&self) -> Option<DomRoot<NavigationHistoryEntry>> {
        self.current_entry_root()
    }

    #[expect(unsafe_code)]
    fn UpdateCurrentEntry(
        &self,
        cx: &mut JSContext,
        options: &NavigationUpdateCurrentEntryOptions,
    ) -> ErrorResult {
        let Some(cur) = self.current_entry_root() else {
            return Err(Error::InvalidState(None));
        };
        let state_handle = unsafe { HandleValue::from_raw(options.state.handle()) };
        let serialized = Self::serialize_js_val(cx, state_handle)?;
        cur.set_serialized_state(serialized);
        let change_ev = NavigationCurrentEntryChangeEvent::new(
            cx,
            &self.window,
            Atom::from("currententrychange"),
            false,
            false,
            None,
            &cur,
        );
        change_ev
            .upcast::<Event>()
            .fire(cx, self.upcast::<EventTarget>());
        Ok(())
    }

    fn GetTransition(&self) -> Option<DomRoot<NavigationTransition>> {
        self.transition.get()
    }

    fn GetActivation(&self) -> Option<DomRoot<NavigationActivation>> {
        self.activation.get()
    }

    fn CanGoBack(&self) -> bool {
        self.current_index.get() > 0
    }

    fn CanGoForward(&self) -> bool {
        self.current_index.get() + 1 < self.entries.borrow().len()
    }

    #[expect(unsafe_code)]
    fn Navigate(
        &self,
        cx: &mut CurrentRealm,
        url: USVString,
        options: &NavigationNavigateOptions,
    ) -> RootedTraceableBox<NavigationResult> {
        let base = self.window.get_url();
        let Ok(resolved) = base.join(&url.0) else {
            return Self::rejected_result(cx, Error::Syntax(None));
        };
        let state_handle = unsafe { HandleValue::from_raw(options.state.handle()) };
        let serialized = match Self::serialize_js_val(&mut *cx, state_handle) {
            Ok(s) => s,
            Err(e) => return Self::rejected_result(cx, e),
        };
        let nav_type = match options.history {
            NavigationHistoryBehavior::Replace => NavigationType::Replace,
            NavigationHistoryBehavior::Push => NavigationType::Push,
            NavigationHistoryBehavior::Auto => {
                if resolved == base {
                    NavigationType::Replace
                } else {
                    NavigationType::Push
                }
            },
        };
        let info_handle = unsafe { HandleValue::from_raw(options.parent.info.handle()) };
        self.perform_navigation(cx, nav_type, resolved, None, serialized, info_handle)
    }

    #[expect(unsafe_code)]
    fn Reload(
        &self,
        cx: &mut CurrentRealm,
        options: &NavigationReloadOptions,
    ) -> RootedTraceableBox<NavigationResult> {
        let state_handle = unsafe { HandleValue::from_raw(options.state.handle()) };
        let serialized = match Self::serialize_js_val(&mut *cx, state_handle) {
            Ok(s) => s,
            Err(e) => return Self::rejected_result(cx, e),
        };
        let url = self.window.get_url();
        let info_handle = unsafe { HandleValue::from_raw(options.parent.info.handle()) };
        self.perform_navigation(cx, NavigationType::Reload, url, None, serialized, info_handle)
    }

    #[expect(unsafe_code)]
    fn TraverseTo(
        &self,
        cx: &mut CurrentRealm,
        key: DOMString,
        options: &NavigationOptions,
    ) -> RootedTraceableBox<NavigationResult> {
        let key_str = key.to_string();
        let target_idx = self
            .entries
            .borrow()
            .iter()
            .position(|e| e.key_string() == key_str);
        let Some(idx) = target_idx else {
            return Self::rejected_result(
                cx,
                Error::InvalidState(Some("No NavigationHistoryEntry with matching key".into())),
            );
        };
        if idx == self.current_index.get() {
            let entry = DomRoot::from_ref(&*self.entries.borrow()[idx]);
            let committed = Promise::new_in_realm(cx);
            let finished = Promise::new_in_realm(cx);
            committed.resolve_native(cx, &entry);
            finished.resolve_native(cx, &entry);
            return RootedTraceableBox::new(NavigationResult {
                committed: Some(committed.to_traced()),
                finished: Some(finished.to_traced()),
            });
        }
        let target_url = self.entries.borrow()[idx]
            .url_string()
            .and_then(|u| ServoUrl::parse(&u).ok())
            .unwrap_or_else(|| self.window.get_url());
        let info_handle = unsafe { HandleValue::from_raw(options.info.handle()) };
        self.perform_navigation(
            cx,
            NavigationType::Traverse,
            target_url,
            Some(idx),
            None,
            info_handle,
        )
    }

    fn Back(
        &self,
        cx: &mut CurrentRealm,
        options: &NavigationOptions,
    ) -> RootedTraceableBox<NavigationResult> {
        if !self.CanGoBack() {
            return Self::rejected_result(
                cx,
                Error::InvalidState(Some("Cannot go back from first entry".into())),
            );
        }
        let target_idx = self.current_index.get() - 1;
        let key = DOMString::from(self.entries.borrow()[target_idx].key_string());
        self.TraverseTo(cx, key, options)
    }

    fn Forward(
        &self,
        cx: &mut CurrentRealm,
        options: &NavigationOptions,
    ) -> RootedTraceableBox<NavigationResult> {
        if !self.CanGoForward() {
            return Self::rejected_result(
                cx,
                Error::InvalidState(Some("Cannot go forward from last entry".into())),
            );
        }
        let target_idx = self.current_index.get() + 1;
        let key = DOMString::from(self.entries.borrow()[target_idx].key_string());
        self.TraverseTo(cx, key, options)
    }

    event_handler!(navigate, GetOnnavigate, SetOnnavigate);
    event_handler!(navigatesuccess, GetOnnavigatesuccess, SetOnnavigatesuccess);
    event_handler!(navigateerror, GetOnnavigateerror, SetOnnavigateerror);
    event_handler!(currententrychange, GetOncurrententrychange, SetOncurrententrychange);
}
