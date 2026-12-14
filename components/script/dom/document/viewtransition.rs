/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::HandleValue;
use js::realm::CurrentRealm;
use script_bindings::callback::{ExceptionHandling, TracedCallback};
use script_bindings::error::Error;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::{Dom, DomRoot};
use script_bindings::str::DOMString;

use crate::dom::bindings::codegen::Bindings::ViewTransitionBinding::{
    ViewTransitionMethods, ViewTransitionUpdateCallback,
};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::MutDom;
use crate::dom::document::Document;
use crate::dom::document::viewtransitiontypeset::ViewTransitionTypeSet;
use crate::dom::promise::Promise;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::dom::{RootedPromise, TracedPromise};
use crate::realms::enter_auto_realm;

#[derive(Clone, Copy, Debug, PartialEq, Eq, MallocSizeOf)]
enum Phase {
    PendingUpdate,
    Animating,
    Done,
}

/// <https://drafts.csswg.org/css-view-transitions-1/#the-domtransition-interface>
#[dom_struct]
pub(crate) struct ViewTransition {
    reflector_: Reflector,
    document: Dom<Document>,
    update_callback_done: TracedPromise,
    ready: TracedPromise,
    finished: TracedPromise,
    types: MutDom<ViewTransitionTypeSet>,
    #[no_trace]
    phase: Cell<Phase>,
    skipped: Cell<bool>,
    update_callback: Option<TracedCallback<ViewTransitionUpdateCallback>>,
}

#[derive(Clone, JSTraceable, MallocSizeOf)]
struct UpdateCallbackHandler {
    transition: Dom<ViewTransition>,
    is_rejection: bool,
}

impl Callback for UpdateCallbackHandler {
    fn callback(&self, cx: &mut CurrentRealm, v: HandleValue) {
        if self.is_rejection {
            self.transition.on_update_rejected(cx, v);
        } else {
            self.transition.on_update_resolved(cx);
        }
    }
}

impl ViewTransition {
    pub(crate) fn new(
        cx: &mut CurrentRealm,
        document: &Document,
        update_callback: Option<TracedCallback<ViewTransitionUpdateCallback>>,
        initial_types: Option<Vec<DOMString>>,
    ) -> DomRoot<Self> {
        let window = document.window();
        let update_callback_done = Promise::new_in_realm(cx);
        let ready = Promise::new_in_realm(cx);
        let finished = Promise::new_in_realm(cx);
        let types = ViewTransitionTypeSet::new(&mut *cx, window, initial_types);

        let vt = reflect_dom_object(
            &mut *cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                document: Dom::from_ref(document),
                update_callback_done: update_callback_done.to_traced(),
                ready: ready.to_traced(),
                finished: finished.to_traced(),
                types: MutDom::new(&types),
                phase: Cell::new(Phase::PendingUpdate),
                skipped: Cell::new(false),
                update_callback,
            }),
            window,
        );

        let trusted = Trusted::new(&*vt);
        window
            .as_global_scope()
            .task_manager()
            .dom_manipulation_task_source()
            .queue(task!(run_view_transition_update: move |cx| {
                let vt = trusted.root();
                vt.run_update_callback(cx);
            }));

        vt
    }

    fn run_update_callback(&self, cx: &mut JSContext) {
        if let Some(ref cb) = self.update_callback {
            let mut realm = enter_auto_realm(cx, &*self.global());
            let realm_cx = &mut realm.current_realm();
            match cb.Call__(&mut *realm_cx, ExceptionHandling::Report) {
                Ok(promise) => {
                    let handler = PromiseNativeHandler::new(
                        &mut *realm_cx,
                        &self.global(),
                        Some(Box::new(UpdateCallbackHandler {
                            transition: Dom::from_ref(self),
                            is_rejection: false,
                        })),
                        Some(Box::new(UpdateCallbackHandler {
                            transition: Dom::from_ref(self),
                            is_rejection: true,
                        })),
                    );
                    promise.append_native_handler(realm_cx, &handler);
                },
                Err(err) => {
                    self.update_callback_done
                        .reject_error(realm_cx, err.clone());
                    if !self.skipped.get() {
                        self.ready.reject_error(realm_cx, err.clone());
                    }
                    self.finished.reject_error(realm_cx, err);
                    self.phase.set(Phase::Done);
                    self.document.clear_active_view_transition(self);
                },
            }
        } else {
            let mut realm = enter_auto_realm(cx, &*self.global());
            self.on_update_resolved(&mut realm.current_realm());
        }
    }

    fn on_update_resolved(&self, cx: &mut CurrentRealm) {
        self.update_callback_done.resolve_native(cx, &());
        if self.skipped.get() {
            self.phase.set(Phase::Done);
            self.finished.resolve_native(cx, &());
            self.document.clear_active_view_transition(self);
            return;
        }
        self.phase.set(Phase::Animating);
        self.ready.resolve_native(cx, &());

        let trusted = Trusted::new(self);
        self.document
            .window()
            .as_global_scope()
            .task_manager()
            .dom_manipulation_task_source()
            .queue(task!(finish_view_transition: move |cx| {
                let vt = trusted.root();
                if vt.phase.get() == Phase::Done {
                    return;
                }
                let mut realm = enter_auto_realm(cx, &*vt.global());
                vt.phase.set(Phase::Done);
                vt.finished.resolve_native(&mut realm.current_realm(), &());
                vt.document.clear_active_view_transition(&vt);
            }));
    }

    fn on_update_rejected(&self, cx: &mut CurrentRealm, reason: HandleValue) {
        self.update_callback_done.reject_native(cx, &reason);
        if !self.skipped.get() {
            self.ready.reject_native(cx, &reason);
        }
        self.finished.reject_native(cx, &reason);
        self.phase.set(Phase::Done);
        self.document.clear_active_view_transition(self);
    }

    pub(crate) fn skip_transition(&self, cx: &mut JSContext) {
        if self.phase.get() == Phase::Done || self.skipped.get() {
            return;
        }
        self.skipped.set(true);
        let mut realm = enter_auto_realm(cx, &*self.global());
        let realm_cx = &mut realm.current_realm();
        if self.phase.get() == Phase::PendingUpdate {
            self.ready.reject_error(
                realm_cx,
                Error::Abort(Some("View transition was skipped".into())),
            );
        } else {
            self.phase.set(Phase::Done);
            self.finished.resolve_native(realm_cx, &());
            self.document.clear_active_view_transition(self);
        }
    }
}

impl ViewTransitionMethods<crate::DomTypeHolder> for ViewTransition {
    fn UpdateCallbackDone(&self, cx: &mut JSContext) -> RootedPromise {
        self.update_callback_done.root(cx)
    }

    fn Ready(&self, cx: &mut JSContext) -> RootedPromise {
        self.ready.root(cx)
    }

    fn Finished(&self, cx: &mut JSContext) -> RootedPromise {
        self.finished.root(cx)
    }

    fn SkipTransition(&self, cx: &mut JSContext) {
        self.skip_transition(cx);
    }

    fn Types(&self) -> DomRoot<ViewTransitionTypeSet> {
        self.types.get()
    }

    fn SetTypes(&self, types: &ViewTransitionTypeSet) {
        self.types.set(types);
    }
}
