/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The [navigation API](https://html.spec.whatwg.org/multipage/#navigation-api).
//!
//! The session history is owned by the constellation, which also keeps the navigation API
//! key, ID and state of every session history entry. A [`Navigation`] asks the
//! constellation for the entries of its navigable when it is first used, and again each
//! time its document navigates or is told that the entries changed.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use dom_struct::dom_struct;
use embedder_traits::TraversalId;
use js::context::JSContext;
use js::jsapi::Heap;
use js::jsval::{JSVal, UndefinedValue};
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use profile_traits::generic_channel;
use script_bindings::callback::ExceptionHandling;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_weak_referenceable_dom_object;
use script_bindings::trace::RootedTraceableBox;
use servo_constellation_traits::{
    HistoryTraversalSource, NavigationApiEntries, NavigationApiEntry, NavigationApiTraversalTarget,
    NavigationHistoryBehavior as HistoryHandlingBehavior, ScriptToConstellationMessage,
    SessionHistoryTraversalRequest, TraversalDirection,
};
use servo_url::ServoUrl;
use stylo_atoms::Atom;

use crate::dom::abort::abortcontroller::AbortController;
use crate::dom::bindings::codegen::Bindings::NavigationBinding::{
    NavigationHistoryBehavior, NavigationMethods, NavigationNavigateOptions, NavigationOptions,
    NavigationReloadOptions, NavigationResult, NavigationType, NavigationUpdateCurrentEntryOptions,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::{Error, ErrorInfo, ErrorResult, ErrorToJsval};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{AsHandleValue, Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::bindings::weakref::WeakRef;
use crate::dom::console::Console;
use crate::dom::element::Element;
use crate::dom::errorevent::ErrorEvent;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::formdata::FormData;
use crate::dom::history::History;
use crate::dom::node::NodeTraits;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise, wait_for_all};
use crate::dom::window::Window;
use crate::dom::window::navigateevent::{InterceptionState, NavigateEvent, NavigateEventValues};
use crate::dom::window::navigationcurrententrychangeevent::NavigationCurrentEntryChangeEvent;
use crate::dom::window::navigationdestination::{
    NavigationDestination, NavigationDestinationState,
};
use crate::dom::window::navigationhistoryentry::{
    NavigationHistoryEntry, serialize_navigation_api_state,
};
use crate::dom::window::navigationtransition::NavigationTransition;
use crate::navigation::{
    NavigateEventDetails, UserNavigationInvolvement, load_data_for_navigation,
    navigate_with_details,
};
use crate::realms::enter_auto_realm;

/// <https://html.spec.whatwg.org/multipage/#navigation-api-method-tracker>
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct NavigationApiMethodTracker {
    /// <https://html.spec.whatwg.org/multipage/#navigation-api-method-tracker-key>
    key: Option<String>,
    /// <https://html.spec.whatwg.org/multipage/#navigation-api-method-tracker-info>
    #[ignore_malloc_size_of = "mozjs"]
    info: Heap<JSVal>,
    /// <https://html.spec.whatwg.org/multipage/#navigation-api-method-tracker-serialized-state>
    ///
    /// The outer `Option` is null in the specification. The inner one is the serialization
    /// of `undefined` when it is `None`.
    serialized_state: DomRefCell<Option<Option<Vec<u8>>>>,
    /// <https://html.spec.whatwg.org/multipage/#navigation-api-method-tracker-committed-to-entry>
    committed_to_entry: MutNullableDom<NavigationHistoryEntry>,
    /// <https://html.spec.whatwg.org/multipage/#navigation-api-method-tracker-committed-promise>
    committed_promise: TracedPromise,
    /// <https://html.spec.whatwg.org/multipage/#navigation-api-method-tracker-finished-promise>
    finished_promise: TracedPromise,
    /// <https://html.spec.whatwg.org/multipage/#navigation-api-method-tracker-pending>
    pending: Cell<bool>,
}

/// A navigation API method tracker that is kept alive, along with its promises, while
/// it is on the stack: script runs, and with it the garbage collector, between the making
/// of a tracker and the moment that it is stored in its `Navigation`, and after it is
/// taken out of it.
pub(crate) type RootedNavigationApiMethodTracker =
    RootedTraceableBox<Rc<NavigationApiMethodTracker>>;

/// What became of a navigation once its `navigate` event was fired.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum NavigateEventOutcome {
    /// The navigation goes on as it would have without the event.
    Continue,
    /// The event was canceled, and so is the navigation.
    Canceled,
    /// A listener called `intercept()`: the navigation is a same-document one, which
    /// has been committed already unless it is a traversal.
    Intercepted,
}

/// <https://html.spec.whatwg.org/multipage/#navigation-interface>
#[dom_struct]
pub(crate) struct Navigation {
    eventtarget: EventTarget,
    window: Dom<Window>,
    /// <https://html.spec.whatwg.org/multipage/#navigation-entry-list>
    entry_list: DomRefCell<Vec<Dom<NavigationHistoryEntry>>>,
    /// <https://html.spec.whatwg.org/multipage/#navigation-current-entry-index>
    current_entry_index: Cell<Option<usize>>,
    /// Whether the entry list was ever obtained from the constellation.
    entries_initialized: Cell<bool>,
    /// <https://html.spec.whatwg.org/multipage/#ongoing-navigate-event>
    ongoing_navigate_event: MutNullableDom<NavigateEvent>,
    /// The session history traversal that waits for the outcome of the `navigate` event
    /// that is being fired, if there is one.
    #[no_trace]
    #[ignore_malloc_size_of = "an identifier"]
    cancelable_traversal: DomRefCell<Option<TraversalId>>,
    /// <https://html.spec.whatwg.org/multipage/#ongoing-api-method-tracker>
    #[ignore_malloc_size_of = "Rc"]
    ongoing_api_method_tracker: DomRefCell<Option<Rc<NavigationApiMethodTracker>>>,
    /// <https://html.spec.whatwg.org/multipage/#upcoming-traverse-api-method-trackers>
    #[ignore_malloc_size_of = "Rc"]
    upcoming_traverse_api_method_trackers: DomRefCell<Vec<Rc<NavigationApiMethodTracker>>>,
    /// <https://html.spec.whatwg.org/multipage/#concept-navigation-transition>
    transition: MutNullableDom<NavigationTransition>,
}

impl Navigation {
    pub(crate) fn new(cx: &mut JSContext, window: &Window) -> DomRoot<Navigation> {
        let navigation = reflect_weak_referenceable_dom_object(
            cx,
            Rc::new(Navigation {
                eventtarget: EventTarget::new_inherited(),
                window: Dom::from_ref(window),
                entry_list: Default::default(),
                current_entry_index: Cell::new(None),
                entries_initialized: Cell::new(false),
                ongoing_navigate_event: Default::default(),
                cancelable_traversal: Default::default(),
                ongoing_api_method_tracker: Default::default(),
                upcoming_traverse_api_method_trackers: Default::default(),
                transition: Default::default(),
            }),
            window,
        );
        // <https://html.spec.whatwg.org/multipage/#initialize-the-navigation-api-entries-for-a-new-document>
        // The entries are initialized when script first reaches this object rather than
        // when the document is created: nothing can observe the difference, and documents
        // that never use the navigation API do not pay for it.
        navigation.ensure_entries_initialized(cx);
        navigation
    }

    /// <https://html.spec.whatwg.org/multipage/#has-entries-and-events-disabled>
    fn has_entries_and_events_disabled(&self) -> bool {
        // Step 1. Let document be navigation's relevant global object's associated Document.
        let document = self.window.Document();
        // Step 2. If document is not fully active, then return true.
        // Step 3. If document's is initial about:blank is true, then return true.
        // Step 4. If document's origin is opaque, then return true.
        // Step 5. Return false.
        !document.is_fully_active() ||
            document.is_initial_about_blank() ||
            !document.origin().is_tuple()
    }

    /// <https://html.spec.whatwg.org/multipage/#navigation-current-entry>
    fn current_entry(&self) -> Option<DomRoot<NavigationHistoryEntry>> {
        // Step 1. If navigation has entries and events disabled, then return null.
        if self.has_entries_and_events_disabled() {
            return None;
        }
        // Step 3. Return navigation's entry list[navigation's current entry index].
        let index = self.current_entry_index.get()?;
        self.entry_list
            .borrow()
            .get(index)
            .map(|entry| entry.as_rooted())
    }

    /// The navigation API state of the active session history entry.
    pub(crate) fn current_entry_state(&self, cx: &mut JSContext) -> Option<Vec<u8>> {
        self.ensure_entries_initialized(cx);
        self.current_entry()
            .and_then(|current| current.session_history_entry_state())
    }

    fn entry_with_id(&self, id: &str) -> Option<DomRoot<NavigationHistoryEntry>> {
        self.entry_list
            .borrow()
            .iter()
            .find(|entry| entry.session_history_entry_id() == id)
            .map(|entry| entry.as_rooted())
    }

    /// Ask the constellation for the session history entries of this navigable that the
    /// navigation API exposes to this document.
    ///
    /// <https://html.spec.whatwg.org/multipage/#getting-session-history-entries-for-the-navigation-api>
    fn session_history_entries(&self) -> Option<NavigationApiEntries> {
        let global = self.global();
        let (sender, receiver) = generic_channel::channel(global.time_profiler_chan().clone())?;
        global
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::GetNavigationApiEntries(
                sender,
            ))
            .ok()?;
        receiver.recv().ok()?
    }

    /// Bring the entry list in line with the session history. Entries whose session
    /// history entry is still there keep their `NavigationHistoryEntry` object. Returns
    /// the objects that were dropped from the list.
    ///
    /// This covers both
    /// <https://html.spec.whatwg.org/multipage/#initialize-the-navigation-api-entries-for-a-new-document>
    /// and the bookkeeping of
    /// <https://html.spec.whatwg.org/multipage/#update-the-navigation-api-entries-for-reactivation>
    /// and
    /// <https://html.spec.whatwg.org/multipage/#update-the-navigation-api-entries-for-a-same-document-navigation>.
    fn update_entry_list(&self, cx: &mut JSContext) -> Vec<DomRoot<NavigationHistoryEntry>> {
        if self.has_entries_and_events_disabled() {
            return vec![];
        }
        let Some(session_history) = self.session_history_entries() else {
            return vec![];
        };
        self.entries_initialized.set(true);

        let old_entries: Vec<DomRoot<NavigationHistoryEntry>> = self
            .entry_list
            .borrow()
            .iter()
            .map(|entry| entry.as_rooted())
            .collect();
        let mut old_entry_indices: HashMap<String, usize> = old_entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.session_history_entry_id(), index))
            .collect();
        let mut new_entries = Vec::with_capacity(session_history.entries.len());
        for (index, session_history_entry) in session_history.entries.into_iter().enumerate() {
            let entry = match old_entry_indices.remove(&session_history_entry.id) {
                Some(old_index) => {
                    let entry = old_entries[old_index].clone();
                    entry.update_session_history_entry(session_history_entry);
                    entry
                },
                None => NavigationHistoryEntry::new(cx, &self.window, session_history_entry),
            };
            entry.set_index(Some(index));
            new_entries.push(entry);
        }
        // The entries that are left, in the order of the old list.
        let mut disposed_entries: Vec<(usize, DomRoot<NavigationHistoryEntry>)> = old_entry_indices
            .into_values()
            .map(|old_index| (old_index, old_entries[old_index].clone()))
            .collect();
        disposed_entries.sort_by_key(|&(old_index, _)| old_index);
        let disposed_entries: Vec<DomRoot<NavigationHistoryEntry>> = disposed_entries
            .into_iter()
            .map(|(_, entry)| entry)
            .collect();
        for disposed_entry in &disposed_entries {
            disposed_entry.set_index(None);
        }
        *self.entry_list.borrow_mut() = new_entries
            .iter()
            .map(|entry| Dom::from_ref(&**entry))
            .collect();
        self.current_entry_index
            .set(Some(session_history.current_index));
        disposed_entries
    }

    fn ensure_entries_initialized(&self, cx: &mut JSContext) {
        if !self.entries_initialized.get() {
            self.update_entry_list(cx);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#update-the-navigation-api-entries-for-reactivation>
    pub(crate) fn update_entries_for_reactivation(&self, cx: &mut JSContext) {
        // Steps 1-7.
        let disposed_entries = self.update_entry_list(cx);
        // Other documents were active in the meantime, and may have changed the state of
        // the entries.
        for entry in self.entry_list.borrow().iter() {
            entry.forget_session_history_entry_state();
        }
        self.queue_dispose_events(disposed_entries);
    }

    /// The constellation says that the session history entries of this navigable changed
    /// without this document navigating: another navigable discarded the forward entries.
    pub(crate) fn handle_entries_changed(&self, cx: &mut JSContext) {
        let disposed_entries = self.update_entry_list(cx);
        self.queue_dispose_events(disposed_entries);
    }

    /// Queue a global task on the navigation and traversal task source to fire `dispose`
    /// events at the given entries.
    fn queue_dispose_events(&self, disposed_entries: Vec<DomRoot<NavigationHistoryEntry>>) {
        if disposed_entries.is_empty() {
            return;
        }
        let disposed_entries: Vec<Trusted<NavigationHistoryEntry>> = disposed_entries
            .iter()
            .map(|entry| Trusted::new(&**entry))
            .collect();
        self.global()
            .task_manager()
            .navigation_and_traversal_task_source()
            .queue(task!(fire_dispose_events: move |cx| {
                for disposed_entry in disposed_entries {
                    disposed_entry
                        .root()
                        .upcast::<EventTarget>()
                        .fire_event(cx, Atom::from("dispose"));
                }
            }));
    }

    /// <https://html.spec.whatwg.org/multipage/#update-the-navigation-api-entries-for-a-same-document-navigation>
    ///
    /// The session history already has the destination entry as its current one when this
    /// is called.
    pub(crate) fn update_entries_for_same_document_navigation(
        &self,
        cx: &mut JSContext,
        navigation_type: NavigationType,
    ) {
        // Step 1. If navigation has entries and events disabled, then return.
        if self.has_entries_and_events_disabled() {
            return;
        }
        // Step 2. Let oldCurrentNHE be the current entry of navigation.
        let old_current_entry = self.current_entry();

        // Steps 3-7. Set the current entry index, collect the disposed entries, and
        // create the new entry of a "push" or "replace" navigation. The session history
        // says what the outcome of all of this is.
        let disposed_entries = self.update_entry_list(cx);
        let Some(current_entry) = self.current_entry() else {
            return;
        };
        let Some(old_current_entry) = old_current_entry else {
            // The entries were not known before this navigation, so nothing has been
            // observed that could have changed.
            return;
        };

        // Step 8. If navigation's ongoing API method tracker is non-null, then notify
        // about the committed-to entry given navigation's ongoing API method tracker and
        // the current entry of navigation.
        let api_method_tracker = self.rooted_ongoing_api_method_tracker();
        if let Some(api_method_tracker) = api_method_tracker.as_ref() {
            self.notify_about_the_committed_to_entry(cx, api_method_tracker, &current_entry);
        }

        // Step 9. Let navigateEvent be navigation's ongoing navigate event.
        let navigate_event = self.ongoing_navigate_event.get();
        // Step 10. Let apiMethodTracker be navigation's ongoing API method tracker.

        // Step 12. Fire an event named currententrychange at navigation using
        // NavigationCurrentEntryChangeEvent, with its navigationType attribute initialized
        // to navigationType and its from initialized to oldCurrentNHE.
        let event = NavigationCurrentEntryChangeEvent::new(
            cx,
            &self.window,
            Atom::from("currententrychange"),
            Some(navigation_type),
            &old_current_entry,
        );
        event
            .upcast::<Event>()
            .fire(cx, self.upcast::<EventTarget>());

        // Step 13. For each disposedNHE of disposedNHEs: fire an event named dispose at
        // disposedNHE.
        for disposed_entry in disposed_entries {
            disposed_entry
                .upcast::<EventTarget>()
                .fire_event(cx, Atom::from("dispose"));
        }

        // Step 14. Run the navigate event intercept commit handler steps given navigation,
        // navigateEvent, and apiMethodTracker.
        if let Some(navigate_event) = navigate_event {
            self.run_intercept_commit_handler_steps(cx, &navigate_event);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#navigate-event-intercept-commit-handler-steps>
    fn run_intercept_commit_handler_steps(&self, cx: &mut JSContext, event: &NavigateEvent) {
        let mut realm = enter_auto_realm(cx, &*self.window);
        let cx = &mut realm.current_realm();
        let global = self.global();

        // Step 1. Let promisesList be an empty list.
        // Step 2. For each handler of event's navigation handler list: append the result of
        // invoking handler with an empty arguments list to promisesList.
        let mut promises: Vec<RootedPromise> = Vec::new();
        let handlers = RootedTraceableBox::new(event.navigation_handler_list());
        for handler in handlers.iter() {
            match handler.Call__(cx, ExceptionHandling::Rethrow) {
                Ok(promise) => promises.push(promise),
                // An exception thrown by a callback that returns a promise becomes a
                // rejected promise.
                Err(error) => {
                    rooted!(&in(cx) let mut reason = UndefinedValue());
                    error.to_jsval(cx, &global, reason.handle_mut());
                    let promise = Promise::new_in_realm(cx);
                    promise.reject_native(cx, &reason.handle());
                    promises.push(promise);
                },
            }
        }
        // Step 3. If promisesList's size is 0, then set promisesList to « a promise resolved
        // with undefined ».
        if promises.is_empty() {
            promises.push(Promise::new_resolved(cx, &global, ()));
        }

        // Step 4. Wait for all of promisesList, with the following success steps...
        // The steps do not keep this object or the event alive: a handler may return a
        // promise that never settles, which would otherwise keep the whole window around
        // for good. The event that the steps are for is the ongoing navigate event of
        // this object for as long as the steps have anything to do.
        let navigation = WeakRef::new(self);
        let weak_event = WeakRef::new(event);
        let success_steps = Rc::new(move |cx: &mut JSContext, _: Vec<HandleValue>| {
            let (Some(navigation), Some(event)) = (navigation.root(), weak_event.root()) else {
                return;
            };
            // Step 4.1. If event's relevant global object's associated Document is not
            // fully active, then abort these steps.
            if !navigation.window.Document().is_fully_active() {
                return;
            }
            // Step 4.2. If event's abort controller's signal is aborted, then abort these
            // steps.
            if event.signal().aborted() {
                return;
            }
            // Step 4.3. Assert: event equals navigation's ongoing navigate event.
            // Step 4.4. Set navigation's ongoing navigate event to null.
            navigation.ongoing_navigate_event.set(None);
            // Step 4.5. Finish event given true.
            event.finish(cx, true);
            // Step 4.6. If apiMethodTracker is non-null, then resolve the finished promise
            // for apiMethodTracker.
            let api_method_tracker = event.api_method_tracker().map(RootedTraceableBox::new);
            if let Some(api_method_tracker) = api_method_tracker.as_ref() {
                navigation.resolve_the_finished_promise(cx, api_method_tracker);
            }
            // Step 4.7. Fire an event named navigatesuccess at navigation.
            navigation
                .upcast::<EventTarget>()
                .fire_event(cx, Atom::from("navigatesuccess"));
            // Step 4.8. If navigation's transition is not null, then resolve navigation's
            // transition's finished promise with undefined.
            if let Some(transition) = navigation.transition.get() {
                transition.finished_promise(cx).resolve_native(cx, &());
            }
            // Step 4.9. Set navigation's transition to null.
            navigation.transition.set(None);
        });
        // ...and the following failure step given reason: process navigate event handler
        // failure given event and reason.
        let navigation = WeakRef::new(self);
        let weak_event = WeakRef::new(event);
        let failure_steps = Rc::new(move |cx: &mut JSContext, reason: HandleValue| {
            let (Some(navigation), Some(event)) = (navigation.root(), weak_event.root()) else {
                return;
            };
            navigation.process_navigate_event_handler_failure(cx, &event, reason);
        });
        wait_for_all(cx, &global, promises, success_steps, failure_steps);
    }

    /// <https://html.spec.whatwg.org/multipage/#process-navigate-event-handler-failure>
    fn process_navigate_event_handler_failure(
        &self,
        cx: &mut JSContext,
        event: &NavigateEvent,
        reason: HandleValue,
    ) {
        // Step 1. If event's relevant global object's associated Document is not fully
        // active, then return.
        if !self.window.Document().is_fully_active() {
            return;
        }
        // Step 2. If event's abort controller's signal is aborted, then return.
        if event.signal().aborted() {
            return;
        }
        // Step 3. Assert: event is event's relevant global object's navigation API's
        // ongoing navigate event.
        // Step 4. If event's interception state is not "intercepted", then finish event
        // given false.
        if event.interception_state() != InterceptionState::Intercepted {
            event.finish(cx, false);
        }
        // Step 5. Abort event given reason.
        self.abort_a_navigate_event(cx, event, reason);
    }

    /// <https://html.spec.whatwg.org/multipage/#abort-the-ongoing-navigation>
    fn abort_the_ongoing_navigation(&self, cx: &mut JSContext) {
        // Step 1. Let event be navigation's ongoing navigate event.
        // Step 2. Assert: event is not null.
        let Some(event) = self.ongoing_navigate_event.get() else {
            return;
        };
        // Step 5. If error was not given, then let error be a new "AbortError" DOMException
        // created in navigation's relevant realm.
        rooted!(&in(cx) let mut error = UndefinedValue());
        Error::Abort(Some("The navigation was aborted".into())).to_jsval(
            cx,
            &self.global(),
            error.handle_mut(),
        );
        // Step 6. If event's dispatch flag is set, then set event's canceled flag to true.
        if event.upcast::<Event>().dispatching() {
            event.upcast::<Event>().mark_as_canceled();
        }
        // Step 7. Abort event given error.
        self.abort_a_navigate_event(cx, &event, error.handle());
    }

    /// <https://html.spec.whatwg.org/multipage/#abort-a-navigateevent>
    fn abort_a_navigate_event(
        &self,
        cx: &mut JSContext,
        event: &NavigateEvent,
        reason: HandleValue,
    ) {
        // Step 2. Set navigation's ongoing navigate event to null.
        self.ongoing_navigate_event.set(None);

        // Step 3. Signal abort on event's abort controller given reason.
        if let Some(abort_controller) = event.abort_controller() {
            let mut realm = enter_auto_realm(cx, &*self.window);
            abort_controller.signal_abort(&mut realm.current_realm(), reason);
        }

        // Step 4. Let errorInfo be the result of extracting error information from reason.
        let error_info = ErrorInfo::from_value(cx, reason);

        // Step 5. Let apiMethodTracker be navigation's ongoing API method tracker.
        // Step 6. If apiMethodTracker is non-null, then reject the finished promise for
        // apiMethodTracker with reason.
        let api_method_tracker = self.rooted_ongoing_api_method_tracker();
        if let Some(api_method_tracker) = api_method_tracker.as_ref() {
            self.reject_the_finished_promise(cx, api_method_tracker, reason);
        }

        // Step 7. Fire an event named navigateerror at navigation using ErrorEvent, with
        // additional attributes initialized according to errorInfo.
        let error_event = ErrorEvent::new(
            cx,
            &self.global(),
            Atom::from("navigateerror"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
            DOMString::from(error_info.message),
            DOMString::from(error_info.filename),
            error_info.lineno,
            error_info.column,
            reason,
        );
        error_event
            .upcast::<Event>()
            .fire(cx, self.upcast::<EventTarget>());

        // Step 8. If navigation's transition is null, then return.
        let Some(transition) = self.transition.get() else {
            return;
        };
        // Step 9. Reject navigation's transition's committed promise with reason.
        transition.committed_promise(cx).reject_native(cx, &reason);
        // Step 10. Reject navigation's transition's finished promise with reason.
        transition.finished_promise(cx).reject_native(cx, &reason);
        // Step 11. Set navigation's transition to null.
        self.transition.set(None);
    }

    /// <https://html.spec.whatwg.org/multipage/#inform-the-navigation-api-about-aborting-navigation>
    pub(crate) fn inform_about_aborting_navigation(&self, cx: &mut JSContext) {
        // Step 3. While navigation's ongoing navigate event is not null: abort the ongoing
        // navigation given navigation.
        while self.ongoing_navigate_event.get().is_some() {
            self.abort_the_ongoing_navigation(cx);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#set-up-a-navigate/reload-api-method-tracker>
    fn set_up_a_navigate_or_reload_api_method_tracker(
        &self,
        cx: &mut JSContext,
        info: HandleValue,
        serialized_state: Option<Vec<u8>>,
    ) -> RootedNavigationApiMethodTracker {
        // Step 1. Let committedPromise and finishedPromise be new promises created in
        // navigation's relevant realm.
        let committed_promise = Promise::new(cx, &self.global());
        let finished_promise = Promise::new(cx, &self.global());
        // Step 2. Mark as handled finishedPromise.
        finished_promise.set_promise_is_handled(cx);
        // Step 3. Return a new navigation API method tracker. It is rooted before the
        // promises above stop being so.
        let api_method_tracker = RootedTraceableBox::new(Rc::new(NavigationApiMethodTracker {
            key: None,
            info: Heap::default(),
            serialized_state: DomRefCell::new(Some(serialized_state)),
            committed_to_entry: Default::default(),
            committed_promise: committed_promise.to_traced(),
            finished_promise: finished_promise.to_traced(),
            // pending: false if navigation has entries and events disabled; otherwise true.
            pending: Cell::new(!self.has_entries_and_events_disabled()),
        }));
        api_method_tracker.info.set(info.get());
        api_method_tracker
    }

    /// <https://html.spec.whatwg.org/multipage/#add-an-upcoming-traverse-api-method-tracker>
    fn add_an_upcoming_traverse_api_method_tracker(
        &self,
        cx: &mut JSContext,
        destination_key: String,
        info: HandleValue,
    ) -> RootedNavigationApiMethodTracker {
        // Step 1. Let committedPromise and finishedPromise be new promises created in
        // navigation's relevant realm.
        let committed_promise = Promise::new(cx, &self.global());
        let finished_promise = Promise::new(cx, &self.global());
        // Step 2. Mark as handled finishedPromise.
        finished_promise.set_promise_is_handled(cx);
        // Step 3. Let apiMethodTracker be a new navigation API method tracker. It is
        // rooted before the promises above stop being so.
        let api_method_tracker = RootedTraceableBox::new(Rc::new(NavigationApiMethodTracker {
            key: Some(destination_key),
            info: Heap::default(),
            serialized_state: DomRefCell::new(None),
            committed_to_entry: Default::default(),
            committed_promise: committed_promise.to_traced(),
            finished_promise: finished_promise.to_traced(),
            pending: Cell::new(false),
        }));
        api_method_tracker.info.set(info.get());
        // Step 4. Set navigation's upcoming traverse API method trackers[destinationKey] to
        // apiMethodTracker.
        self.upcoming_traverse_api_method_trackers
            .borrow_mut()
            .push(Rc::clone(&api_method_tracker));
        // Step 5. Return apiMethodTracker.
        api_method_tracker
    }

    fn upcoming_traverse_api_method_tracker(
        &self,
        key: &str,
    ) -> Option<RootedNavigationApiMethodTracker> {
        self.upcoming_traverse_api_method_trackers
            .borrow()
            .iter()
            .find(|api_method_tracker| api_method_tracker.key.as_deref() == Some(key))
            .cloned()
            .map(RootedTraceableBox::new)
    }

    /// <https://html.spec.whatwg.org/multipage/#ongoing-api-method-tracker>
    fn rooted_ongoing_api_method_tracker(&self) -> Option<RootedNavigationApiMethodTracker> {
        self.ongoing_api_method_tracker
            .borrow()
            .clone()
            .map(RootedTraceableBox::new)
    }

    /// <https://html.spec.whatwg.org/multipage/#navigation-api-method-tracker-clean-up>
    fn clean_up_api_method_tracker(&self, api_method_tracker: &Rc<NavigationApiMethodTracker>) {
        // Step 2. If navigation's ongoing API method tracker is apiMethodTracker, then set
        // navigation's ongoing API method tracker to null.
        let is_ongoing = self
            .ongoing_api_method_tracker
            .borrow()
            .as_ref()
            .is_some_and(|ongoing| Rc::ptr_eq(ongoing, api_method_tracker));
        if is_ongoing {
            *self.ongoing_api_method_tracker.borrow_mut() = None;
            return;
        }
        // Step 3. Otherwise, remove navigation's upcoming traverse API method
        // trackers[key].
        self.upcoming_traverse_api_method_trackers
            .borrow_mut()
            .retain(|upcoming| !Rc::ptr_eq(upcoming, api_method_tracker));
    }

    /// <https://html.spec.whatwg.org/multipage/#notify-about-the-committed-to-entry>
    fn notify_about_the_committed_to_entry(
        &self,
        cx: &mut JSContext,
        api_method_tracker: &NavigationApiMethodTracker,
        entry: &NavigationHistoryEntry,
    ) {
        // Step 1. Set apiMethodTracker's committed-to entry to nhe.
        api_method_tracker.committed_to_entry.set(Some(entry));
        // Step 2. If apiMethodTracker's serialized state is not null, then set nhe's session
        // history entry's navigation API state to apiMethodTracker's serialized state.
        if let Some(serialized_state) = api_method_tracker.serialized_state.borrow_mut().take() {
            self.set_navigation_api_state(entry, serialized_state);
        }
        // Step 3. Resolve apiMethodTracker's committed promise with nhe.
        api_method_tracker
            .committed_promise
            .root(cx)
            .resolve_native(cx, entry);
    }

    /// Set the navigation API state of the current session history entry.
    fn set_navigation_api_state(&self, entry: &NavigationHistoryEntry, state: Option<Vec<u8>>) {
        entry.set_session_history_entry_state(state.clone());
        self.window
            .send_to_constellation(ScriptToConstellationMessage::SetNavigationApiState(state));
    }

    /// <https://html.spec.whatwg.org/multipage/#resolve-the-finished-promise>
    fn resolve_the_finished_promise(
        &self,
        cx: &mut JSContext,
        api_method_tracker: &Rc<NavigationApiMethodTracker>,
    ) {
        // Step 1. Assert: apiMethodTracker's committed-to entry is not null.
        // Step 2. Resolve apiMethodTracker's finished promise with its committed-to entry.
        if let Some(entry) = api_method_tracker.committed_to_entry.get() {
            api_method_tracker
                .finished_promise
                .root(cx)
                .resolve_native(cx, &entry);
        }
        // Step 3. Clean up apiMethodTracker.
        self.clean_up_api_method_tracker(api_method_tracker);
    }

    /// <https://html.spec.whatwg.org/multipage/#reject-the-finished-promise>
    fn reject_the_finished_promise(
        &self,
        cx: &mut JSContext,
        api_method_tracker: &Rc<NavigationApiMethodTracker>,
        exception: HandleValue,
    ) {
        // Step 1. Reject apiMethodTracker's committed promise with exception.
        api_method_tracker
            .committed_promise
            .root(cx)
            .reject_native(cx, &exception);
        // Step 2. Reject apiMethodTracker's finished promise with exception.
        api_method_tracker
            .finished_promise
            .root(cx)
            .reject_native(cx, &exception);
        // Step 3. Clean up apiMethodTracker.
        self.clean_up_api_method_tracker(api_method_tracker);
    }

    /// The constellation could not start a traversal that `traverseTo()`, `back()` or
    /// `forward()` asked for, because the session history entry no longer exists or has
    /// already become the current one.
    ///
    /// <https://html.spec.whatwg.org/multipage/#performing-a-navigation-api-traversal>
    pub(crate) fn handle_traversal_rejected(&self, cx: &mut JSContext, key: &str) {
        let Some(api_method_tracker) = self.upcoming_traverse_api_method_tracker(key) else {
            return;
        };
        // Step 12.2. If targetSHE does not exist, or
        // Step 12.3. If targetSHE is navigable's active session history entry: queue a
        // global task to reject the finished promise for apiMethodTracker with an
        // "InvalidStateError" DOMException.
        rooted!(&in(cx) let mut error = UndefinedValue());
        Error::InvalidState(Some(
            "The session history entry to traverse to cannot be reached".into(),
        ))
        .to_jsval(cx, &self.global(), error.handle_mut());
        self.reject_the_finished_promise(cx, &api_method_tracker, error.handle());
    }

    /// <https://html.spec.whatwg.org/multipage/#fire-a-traverse-navigate-event>
    ///
    /// `cancelable_traversal` is the traversal, if it waits for the outcome of the event,
    /// which the constellation decides: it knows whether this is the top-level traversable.
    pub(crate) fn fire_a_traverse_navigate_event(
        &self,
        cx: &mut JSContext,
        destination_session_history_entry: NavigationApiEntry,
        user_involvement: UserNavigationInvolvement,
        cancelable_traversal: Option<&TraversalId>,
    ) -> NavigateEventOutcome {
        let cancelable = cancelable_traversal.is_some();
        *self.cancelable_traversal.borrow_mut() = cancelable_traversal.cloned();
        let outcome = self.fire_a_traverse_navigate_event_for_entry(
            cx,
            destination_session_history_entry,
            user_involvement,
            cancelable,
        );
        *self.cancelable_traversal.borrow_mut() = None;
        outcome
    }

    /// Whether canceling the `navigate` event that is being fired cancels the navigation.
    /// It always does, except for a traversal that waited too long for the event: the
    /// constellation applies such a traversal anyway, so that a page cannot hold up the
    /// session history. The page is then told what happens, and not what it asked for:
    /// the event goes on as if it had not been canceled.
    fn navigate_event_can_still_cancel(&self, cx: &mut JSContext) -> bool {
        let Some(traversal_id) = self.cancelable_traversal.borrow_mut().take() else {
            return true;
        };
        let global = self.global();
        let Some((sender, receiver)) =
            generic_channel::channel(global.time_profiler_chan().clone())
        else {
            return true;
        };
        if global
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::CancelTraversal(
                traversal_id,
                sender,
            ))
            .is_err()
        {
            return true;
        }
        let canceled = receiver.recv().unwrap_or(true);
        if !canceled {
            Console::internal_warn(
                cx,
                &global,
                "The navigate event of a traversal was canceled too late: the traversal is \
                 no longer waiting for it."
                    .to_owned(),
            );
        }
        canceled
    }

    fn fire_a_traverse_navigate_event_for_entry(
        &self,
        cx: &mut JSContext,
        destination_session_history_entry: NavigationApiEntry,
        user_involvement: UserNavigationInvolvement,
        cancelable: bool,
    ) -> NavigateEventOutcome {
        // A traversal aborts whatever navigation was ongoing:
        // <https://html.spec.whatwg.org/multipage/#apply-the-history-step>
        self.inform_about_aborting_navigation(cx);
        if self.has_entries_and_events_disabled() {
            return NavigateEventOutcome::Continue;
        }
        self.ensure_entries_initialized(cx);

        // Step 5. Let destinationNHE be the NavigationHistoryEntry in navigation's entry
        // list whose session history entry is destinationSHE, or null if no such
        // NavigationHistoryEntry exists.
        let destination_entry = self.entry_with_id(&destination_session_history_entry.id);
        // Step 6. If destinationNHE is non-null, set destination's state to
        // destinationSHE's navigation API state.
        // Step 7. Otherwise, set destination's state to StructuredSerializeForStorage(null).
        let state = match destination_entry {
            Some(_) => NavigationDestinationState::NavigationApiState(
                destination_session_history_entry.state.clone(),
            ),
            None => NavigationDestinationState::Null,
        };
        // Step 8. Set destination's is same document to true if destinationSHE's document
        // is equal to navigation's relevant global object's associated Document; otherwise
        // false.
        let is_same_document =
            destination_session_history_entry.pipeline_id == self.window.pipeline_id();
        // Steps 3-4. Let destination be a new NavigationDestination whose URL is
        // destinationSHE's URL.
        let destination = NavigationDestination::new(
            cx,
            &self.window,
            destination_session_history_entry.url,
            destination_entry.as_deref(),
            state,
            is_same_document,
        );
        // Step 9. Return the result of performing the inner navigate event firing
        // algorithm.
        self.inner_navigate_event_firing_algorithm(
            cx,
            NavigationType::Traverse,
            &destination,
            user_involvement,
            None,
            None,
            None,
            None,
            cancelable,
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#fire-a-push/replace/reload-navigate-event>
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn fire_a_push_replace_reload_navigate_event(
        &self,
        cx: &mut JSContext,
        navigation_type: NavigationType,
        destination_url: ServoUrl,
        is_same_document: bool,
        user_involvement: UserNavigationInvolvement,
        source_element: Option<&Element>,
        form_data: Option<&FormData>,
        navigation_api_state: NavigationDestinationState,
        classic_history_api_state: Option<Vec<u8>>,
        api_method_tracker: Option<&Rc<NavigationApiMethodTracker>>,
    ) -> NavigateEventOutcome {
        // Script runs below, before the tracker is stored anywhere that is traced.
        let mut api_method_tracker =
            api_method_tracker.map(|tracker| RootedTraceableBox::new(Rc::clone(tracker)));
        // Step 1. Let document be navigation's relevant global object's associated Document.
        let document = self.window.Document();
        // Step 2. Inform the navigation API about aborting navigation in document's node
        // navigable.
        self.inform_about_aborting_navigation(cx);
        // Step 3. If navigation has entries and events disabled, and apiMethodTracker is
        // not null: set apiMethodTracker's pending to false, and apiMethodTracker to null.
        if self.has_entries_and_events_disabled() &&
            let Some(api_method_tracker) = api_method_tracker.take()
        {
            api_method_tracker.pending.set(false);
        }
        // Step 4. If document is not fully active, then return false.
        if !document.is_fully_active() {
            return NavigateEventOutcome::Canceled;
        }
        // Steps 5-10. Let destination be a new NavigationDestination.
        let destination = NavigationDestination::new(
            cx,
            &self.window,
            destination_url,
            None,
            navigation_api_state,
            is_same_document,
        );
        // Step 11. Return the result of performing the inner navigate event firing
        // algorithm.
        self.inner_navigate_event_firing_algorithm(
            cx,
            navigation_type,
            &destination,
            user_involvement,
            source_element,
            form_data,
            classic_history_api_state,
            api_method_tracker,
            true,
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#inner-navigate-event-firing-algorithm>
    #[expect(clippy::too_many_arguments)]
    fn inner_navigate_event_firing_algorithm(
        &self,
        cx: &mut JSContext,
        navigation_type: NavigationType,
        destination: &NavigationDestination,
        user_involvement: UserNavigationInvolvement,
        source_element: Option<&Element>,
        form_data: Option<&FormData>,
        classic_history_api_state: Option<Vec<u8>>,
        mut api_method_tracker: Option<RootedNavigationApiMethodTracker>,
        traverse_can_be_canceled: bool,
    ) -> NavigateEventOutcome {
        // Step 1. If navigation has entries and events disabled, return true.
        if self.has_entries_and_events_disabled() {
            return NavigateEventOutcome::Continue;
        }
        // The current entry before the navigation has to be known for the events that
        // follow.
        self.ensure_entries_initialized(cx);

        // Step 3. If destination's entry is non-null:
        if let Some(destination_entry) = destination.entry() {
            // Step 3.2. Let destinationKey be destination's entry's key.
            let destination_key = destination_entry.session_history_entry_key();
            // Step 3.4. If navigation's upcoming traverse API method
            // trackers[destinationKey] exists: set apiMethodTracker to it, and remove it.
            if let Some(upcoming) = self.upcoming_traverse_api_method_tracker(&destination_key) {
                self.upcoming_traverse_api_method_trackers
                    .borrow_mut()
                    .retain(|tracker| !Rc::ptr_eq(tracker, &upcoming));
                api_method_tracker = Some(upcoming);
            }
        }
        // Step 4. If apiMethodTracker is not null: set navigation's ongoing API method
        // tracker to apiMethodTracker, and apiMethodTracker's pending to false.
        if let Some(api_method_tracker) = api_method_tracker.as_ref() {
            *self.ongoing_api_method_tracker.borrow_mut() = Some(Rc::clone(api_method_tracker));
            api_method_tracker.pending.set(false);
        }

        // Step 6. Let document be navigation's relevant global object's associated Document.
        let document = self.window.Document();
        // Step 7. If document can have its URL rewritten to destination's URL, and either
        // destination's is same document is true or navigationType is not "traverse", then
        // initialize event's canIntercept to true. Otherwise, initialize it to false.
        let current_url = document.url();
        let can_intercept = History::can_have_url_rewritten(&current_url, destination.url()) &&
            (destination.is_same_document() || navigation_type != NavigationType::Traverse);
        // Step 8. Let traverseCanBeCanceled be true if navigable is a top-level
        // traversable, destination's is same document is true, and either userInvolvement
        // is not "browser UI", or navigation's relevant global object has history-action
        // activation.
        // Step 9. If either navigationType is not "traverse" or traverseCanBeCanceled is
        // true, then initialize event's cancelable to true. Otherwise, initialize it to
        // false.
        let cancelable = navigation_type != NavigationType::Traverse || traverse_can_be_canceled;
        // Step 15. If sourceElement is non-null and sourceElement's node document's origin
        // and document's origin are not same origin-domain, then set sourceElement to null.
        let source_element = source_element.filter(|source_element| {
            source_element
                .owner_document()
                .origin()
                .same_origin_domain(&*document.origin())
        });
        // Step 17. Set event's abort controller to a new AbortController created in
        // navigation's relevant realm.
        let abort_controller = AbortController::new_with_proto(cx, &self.global(), None);
        // Step 18. Initialize event's signal to event's abort controller's signal.
        let signal = abort_controller.signal();
        // Step 19. Let currentURL be document's URL.
        // Step 20. If event's classic history API state is null, destination's is same
        // document is true, destination's URL equals currentURL with exclude fragments set
        // to true, and destination's URL's fragment is not identical to currentURL's
        // fragment, then initialize event's hashChange to true.
        let hash_change = classic_history_api_state.is_none() &&
            destination.is_same_document() &&
            destination.url().as_url()[..url::Position::AfterQuery] ==
                current_url.as_url()[..url::Position::AfterQuery] &&
            destination.url().fragment() != current_url.fragment();
        // Step 13. If apiMethodTracker is not null, then initialize event's info to
        // apiMethodTracker's info. Otherwise, initialize it to undefined.
        rooted!(&in(cx) let mut info = UndefinedValue());
        if let Some(api_method_tracker) = api_method_tracker.as_ref() {
            info.set(api_method_tracker.info.get());
        }

        // Steps 10-12, 14, 16, 21, 22. Initialize the remaining attributes of event.
        let event = NavigateEvent::new(
            cx,
            &self.window,
            Atom::from("navigate"),
            NavigateEventValues {
                cancelable,
                navigation_type,
                destination,
                can_intercept,
                // Step 21. If userInvolvement is not "none", then initialize event's
                // userInitiated to true.
                user_initiated: user_involvement != UserNavigationInvolvement::None,
                hash_change,
                signal: &signal,
                // Step 22. If formDataEntryList is not null, then initialize event's
                // formData to a new FormData associated to formDataEntryList.
                form_data,
                download_request: None,
                info: info.handle(),
                has_ua_visual_transition: false,
                source_element,
            },
        );
        event.set_abort_controller(&abort_controller);
        event.set_classic_history_api_state(classic_history_api_state);
        event.set_api_method_tracker(api_method_tracker.as_deref());

        // Step 23. Assert: navigation's ongoing navigate event is null.
        // Step 24. Set navigation's ongoing navigate event to event.
        self.ongoing_navigate_event.set(Some(&event));

        // Step 27. Let dispatchResult be the result of dispatching event at navigation.
        let dispatch_result = event
            .upcast::<Event>()
            .fire(cx, self.upcast::<EventTarget>());

        // Step 28. If dispatchResult is false:
        if !dispatch_result && self.navigate_event_can_still_cancel(cx) {
            // Step 28.2. If event's abort controller's signal is not aborted, then abort
            // the ongoing navigation given navigation.
            if !signal.aborted() {
                self.abort_the_ongoing_navigation(cx);
            }
            // Step 28.3. Return false.
            return NavigateEventOutcome::Canceled;
        }

        // Step 30. If event's interception state is "none", then return true.
        if event.interception_state() == InterceptionState::None {
            return NavigateEventOutcome::Continue;
        }

        // Step 29. If event's interception state is not "none":
        // Step 29.1. Let fromNHE be the current entry of navigation.
        if let Some(from_entry) = self.current_entry() {
            // Step 29.3. Set navigation's transition to a new NavigationTransition.
            let committed_promise = Promise::new(cx, &self.global());
            let finished_promise = Promise::new(cx, &self.global());
            // Step 29.4. Mark as handled navigation's transition's finished promise.
            finished_promise.set_promise_is_handled(cx);
            // Step 29.5. Mark as handled navigation's transition's committed promise.
            committed_promise.set_promise_is_handled(cx);
            let transition = NavigationTransition::new(
                cx,
                &self.window,
                navigation_type,
                &from_entry,
                destination,
                &committed_promise,
                &finished_promise,
            );
            self.transition.set(Some(&transition));
        }
        // Step 29.6. If event's navigation precommit handler list is empty then commit
        // event given apiMethodTracker. Precommit handlers are not implemented, so the
        // list is always empty.
        self.commit_a_navigate_event(cx, &event, api_method_tracker.as_deref());

        // Step 31. Return false.
        NavigateEventOutcome::Intercepted
    }

    /// <https://html.spec.whatwg.org/multipage/#commit-a-navigate-event>
    fn commit_a_navigate_event(
        &self,
        cx: &mut JSContext,
        event: &NavigateEvent,
        api_method_tracker: Option<&Rc<NavigationApiMethodTracker>>,
    ) {
        // Step 3. If event's relevant global object's associated Document is not fully
        // active, then return.
        if !self.window.Document().is_fully_active() {
            return;
        }
        // Step 4. If event's abort controller's signal is aborted, then return.
        if event.signal().aborted() {
            return;
        }
        // Step 5. Let endResultIsSameDocument be true if event's interception state is not
        // "none" or event's destination's is same document is true.
        let end_result_is_same_document = event.interception_state() != InterceptionState::None ||
            event.destination().is_same_document();

        // Step 7. If event's interception state is not "none":
        if event.interception_state() != InterceptionState::None {
            // Step 7.1. Set event's interception state to "committed".
            event.set_interception_state(InterceptionState::Committed);
            // Step 7.2. Switch on event's navigationType:
            match event.navigation_type() {
                // Run the URL and history update steps given event's relevant global
                // object's associated Document and event's destination's URL, with
                // serializedData set to event's classic history API state and
                // historyHandling set to event's navigationType.
                NavigationType::Push | NavigationType::Replace => {
                    let history_handling = if event.navigation_type() == NavigationType::Push {
                        HistoryHandlingBehavior::Push
                    } else {
                        HistoryHandlingBehavior::Replace
                    };
                    let classic_history_api_state = event
                        .classic_history_api_state()
                        .and_then(|state| postcard::from_bytes(&state).ok());
                    self.window.History(cx).url_and_history_update_steps(
                        cx,
                        event.destination().url().clone(),
                        classic_history_api_state,
                        history_handling,
                    );
                },
                // Update the navigation API entries for a same-document navigation given
                // navigation, navigable's active session history entry, and "reload".
                NavigationType::Reload => {
                    self.update_entries_for_same_document_navigation(cx, NavigationType::Reload);
                },
                // The traversal is resumed by the constellation, once it is told that the
                // event was not canceled. The entries are updated when it reaches this
                // document.
                NavigationType::Traverse => {},
            }
        }

        // Step 8. If navigation's transition is not null, then resolve navigation's
        // transition's committed promise with undefined.
        if let Some(transition) = self.transition.get() {
            transition.committed_promise(cx).resolve_native(cx, &());
        }
        // Step 9. If endResultIsSameDocument is false and apiMethodTracker is non-null,
        // then clean up apiMethodTracker.
        if !end_result_is_same_document && let Some(api_method_tracker) = api_method_tracker {
            self.clean_up_api_method_tracker(api_method_tracker);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#navigation-api-early-error-result>
    fn early_error_result(
        &self,
        cx: &mut JSContext,
        error: Error,
    ) -> RootedTraceableBox<NavigationResult> {
        let global = self.global();
        let committed = Promise::new(cx, &global);
        committed.reject_error(cx, error.clone());
        let finished = Promise::new(cx, &global);
        finished.reject_error(cx, error);
        Self::navigation_result(&committed, &finished)
    }

    fn navigation_result(
        committed: &RootedPromise,
        finished: &RootedPromise,
    ) -> RootedTraceableBox<NavigationResult> {
        RootedTraceableBox::new(NavigationResult {
            committed: Some(committed.to_traced()),
            finished: Some(finished.to_traced()),
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#navigation-api-method-tracker-derived-result>
    fn api_method_tracker_derived_result(
        &self,
        cx: &mut JSContext,
        api_method_tracker: &NavigationApiMethodTracker,
    ) -> RootedTraceableBox<NavigationResult> {
        // Step 1. If apiMethodTracker is pending, then return an early error result for an
        // "AbortError" DOMException.
        if api_method_tracker.pending.get() {
            return self
                .early_error_result(cx, Error::Abort(Some("The navigation was aborted".into())));
        }
        // Step 2. Return a NavigationResult dictionary instance given by «[ "committed" →
        // apiMethodTracker's committed promise, "finished" → apiMethodTracker's finished
        // promise ]».
        Self::navigation_result(
            &api_method_tracker.committed_promise.root(cx),
            &api_method_tracker.finished_promise.root(cx),
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#performing-a-navigation-api-traversal>
    fn perform_a_navigation_api_traversal(
        &self,
        cx: &mut JSContext,
        key: String,
        options: &NavigationOptions,
    ) -> RootedTraceableBox<NavigationResult> {
        // Step 1. Let document be navigation's relevant global object's associated Document.
        let document = self.window.Document();
        // Step 2. If document is not fully active, then return an early error result for an
        // "InvalidStateError" DOMException.
        if !document.is_fully_active() {
            return self.early_error_result(
                cx,
                Error::InvalidState(Some("The document is not fully active".into())),
            );
        }
        // Step 3. If document's unload counter is greater than 0, then return an early
        // error result for an "InvalidStateError" DOMException.
        if document.is_prompting_or_unloading() {
            return self.early_error_result(
                cx,
                Error::InvalidState(Some("The document is unloading".into())),
            );
        }
        // Step 4. Let current be the current entry of navigation.
        // Step 5. If key equals current's session history entry's navigation API key, then
        // return «[ "committed" → a promise resolved with current, "finished" → a promise
        // resolved with current ]».
        if let Some(current) = self.current_entry() &&
            current.session_history_entry_key() == key
        {
            let global = self.global();
            let committed = Promise::new(cx, &global);
            committed.resolve_native(cx, &current);
            let finished = Promise::new(cx, &global);
            finished.resolve_native(cx, &current);
            return Self::navigation_result(&committed, &finished);
        }
        // Step 6. If navigation's upcoming traverse API method trackers[key] exists, then
        // return a navigation API method tracker-derived result for it.
        if let Some(api_method_tracker) = self.upcoming_traverse_api_method_tracker(&key) {
            return self.api_method_tracker_derived_result(cx, &api_method_tracker);
        }
        // Step 7. Let info be options["info"], if it exists; otherwise, undefined.
        // Step 8. Let apiMethodTracker be the result of adding an upcoming traverse API
        // method tracker for navigation given key and info.
        let api_method_tracker = self.add_an_upcoming_traverse_api_method_tracker(
            cx,
            key.clone(),
            options.info.as_handle_value(),
        );
        // Step 12. Append the following session history traversal steps to traversable.
        // The constellation looks for the session history entry with this key once the
        // traversals that were requested before this one have been applied, and tells this
        // object if there is none, or if it is the current one.
        let mut traversal_request = SessionHistoryTraversalRequest::new(
            self.window.webview_id(),
            TraversalDirection::Forward(0),
            HistoryTraversalSource::Script,
        );
        traversal_request.navigation_api_target = Some(NavigationApiTraversalTarget {
            pipeline_id: self.window.pipeline_id(),
            key,
        });
        self.window
            .send_to_constellation(ScriptToConstellationMessage::TraverseHistory(
                traversal_request,
            ));
        // Step 13. Return a navigation API method tracker-derived result for
        // apiMethodTracker.
        self.api_method_tracker_derived_result(cx, &api_method_tracker)
    }
}

impl NavigationMethods<crate::DomTypeHolder> for Navigation {
    /// <https://html.spec.whatwg.org/multipage/#dom-navigation-entries>
    fn Entries(&self, cx: &mut JSContext) -> Vec<DomRoot<NavigationHistoryEntry>> {
        // Step 1. If this has entries and events disabled, then return the empty list.
        if self.has_entries_and_events_disabled() {
            return vec![];
        }
        self.ensure_entries_initialized(cx);
        // Step 2. Return this's entry list.
        self.entry_list
            .borrow()
            .iter()
            .map(|entry| entry.as_rooted())
            .collect()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigation-currententry>
    fn GetCurrentEntry(&self, cx: &mut JSContext) -> Option<DomRoot<NavigationHistoryEntry>> {
        self.ensure_entries_initialized(cx);
        self.current_entry()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigation-updatecurrententry>
    fn UpdateCurrentEntry(
        &self,
        cx: &mut JSContext,
        options: &NavigationUpdateCurrentEntryOptions,
    ) -> ErrorResult {
        self.ensure_entries_initialized(cx);
        // Step 1. Let current be the current entry of this.
        // Step 2. If current is null, then throw an "InvalidStateError" DOMException.
        let Some(current) = self.current_entry() else {
            return Err(Error::InvalidState(Some(
                "There is no current navigation history entry".into(),
            )));
        };
        // Step 3. Let serializedState be StructuredSerializeForStorage(options["state"]),
        // rethrowing any exceptions.
        let serialized_state = serialize_navigation_api_state(cx, options.state.as_handle_value())?;
        // Step 4. Set current's session history entry's navigation API state to
        // serializedState.
        self.set_navigation_api_state(&current, serialized_state);
        // Step 5. Fire an event named currententrychange at this using
        // NavigationCurrentEntryChangeEvent, with its navigationType attribute initialized
        // to null and its from initialized to current.
        let event = NavigationCurrentEntryChangeEvent::new(
            cx,
            &self.window,
            Atom::from("currententrychange"),
            None,
            &current,
        );
        event
            .upcast::<Event>()
            .fire(cx, self.upcast::<EventTarget>());
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigation-transition>
    fn GetTransition(&self) -> Option<DomRoot<NavigationTransition>> {
        self.transition.get()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigation-cangoback>
    fn CanGoBack(&self, cx: &mut JSContext) -> bool {
        // Step 1. If this has entries and events disabled, then return false.
        if self.has_entries_and_events_disabled() {
            return false;
        }
        self.ensure_entries_initialized(cx);
        // Step 3. If this's current entry index is 0, then return false.
        // Step 4. Return true.
        self.current_entry_index
            .get()
            .is_some_and(|index| index > 0)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigation-cangoforward>
    fn CanGoForward(&self, cx: &mut JSContext) -> bool {
        // Step 1. If this has entries and events disabled, then return false.
        if self.has_entries_and_events_disabled() {
            return false;
        }
        self.ensure_entries_initialized(cx);
        // Step 3. If this's current entry index is equal to this's entry list's size − 1,
        // then return false.
        // Step 4. Return true.
        self.current_entry_index
            .get()
            .is_some_and(|index| index + 1 < self.entry_list.borrow().len())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigation-navigate>
    fn Navigate(
        &self,
        cx: &mut CurrentRealm,
        url: USVString,
        options: &NavigationNavigateOptions,
    ) -> RootedTraceableBox<NavigationResult> {
        // Step 3. Let document be this's relevant global object's associated Document.
        let document = self.window.Document();
        // Step 1. Let urlRecord be the result of parsing a URL given url, relative to
        // this's relevant settings object.
        // Step 2. If urlRecord is failure, then return an early error result for a
        // "SyntaxError" DOMException.
        let Ok(url_record) = document.base_url().join(&url.0) else {
            return self.early_error_result(cx, Error::Syntax(Some("Invalid URL".into())));
        };
        // Step 3. If urlRecord's scheme is "javascript", then return an early error result
        // for a "NotSupportedError" DOMException.
        if url_record.scheme() == "javascript" {
            return self.early_error_result(
                cx,
                Error::NotSupported(Some("Cannot navigate to a javascript: URL".into())),
            );
        }
        // Step 5. If options["history"] is "push", and the navigation must be a replace
        // given urlRecord and document, then return an early error result for a
        // "NotSupportedError" DOMException.
        if options.history == NavigationHistoryBehavior::Push && document.is_initial_about_blank() {
            return self.early_error_result(
                cx,
                Error::NotSupported(Some("This navigation must be a replace".into())),
            );
        }
        // Step 6. Let state be options["state"], if it exists; otherwise, undefined.
        // Step 7. Let serializedState be StructuredSerializeForStorage(state). If this
        // throws an exception, then return an early error result for that exception.
        let serialized_state =
            match serialize_navigation_api_state(cx, options.state.as_handle_value()) {
                Ok(serialized_state) => serialized_state,
                Err(error) => return self.early_error_result(cx, error),
            };
        // Step 8. If document is not fully active, then return an early error result for
        // an "InvalidStateError" DOMException.
        if !document.is_fully_active() {
            return self.early_error_result(
                cx,
                Error::InvalidState(Some("The document is not fully active".into())),
            );
        }
        // Step 9. If document's unload counter is greater than 0, then return an early
        // error result for an "InvalidStateError" DOMException.
        if document.is_prompting_or_unloading() {
            return self.early_error_result(
                cx,
                Error::InvalidState(Some("The document is unloading".into())),
            );
        }
        // Step 10. Let info be options["info"], if it exists; otherwise, undefined.
        // Step 11. Let apiMethodTracker be the result of setting up a navigate/reload API
        // method tracker for this given info and serializedState.
        let api_method_tracker = self.set_up_a_navigate_or_reload_api_method_tracker(
            cx,
            options.parent.info.as_handle_value(),
            serialized_state.clone(),
        );
        // Step 12. Navigate document's node navigable to urlRecord using document, with
        // historyHandling set to options["history"], navigationAPIState set to
        // serializedState, and apiMethodTracker set to apiMethodTracker.
        let history_handling = match options.history {
            NavigationHistoryBehavior::Auto => HistoryHandlingBehavior::Auto,
            NavigationHistoryBehavior::Push => HistoryHandlingBehavior::Push,
            NavigationHistoryBehavior::Replace => HistoryHandlingBehavior::Replace,
        };
        let load_data = load_data_for_navigation(&document, &self.window, url_record);
        // A document is always allowed to navigate its own navigable.
        let _ = navigate_with_details(
            cx,
            &document,
            &self.window,
            history_handling,
            false,
            load_data,
            NavigateEventDetails {
                navigation_api_state: Some(serialized_state),
                api_method_tracker: Some(&api_method_tracker),
                ..Default::default()
            },
        );
        // Step 13. Return a navigation API method tracker-derived result for
        // apiMethodTracker.
        self.api_method_tracker_derived_result(cx, &api_method_tracker)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigation-reload>
    fn Reload(
        &self,
        cx: &mut CurrentRealm,
        options: &NavigationReloadOptions,
    ) -> RootedTraceableBox<NavigationResult> {
        self.ensure_entries_initialized(cx);
        // Step 1. Let document be this's relevant global object's associated Document.
        let document = self.window.Document();
        // Step 2. Let serializedState be StructuredSerializeForStorage(undefined).
        // Step 3. If options["state"] exists, then set serializedState to
        // StructuredSerializeForStorage(options["state"]). If this throws an exception,
        // then return an early error result for that exception.
        let serialized_state = if !options.state.as_handle_value().is_undefined() {
            match serialize_navigation_api_state(cx, options.state.as_handle_value()) {
                Ok(serialized_state) => serialized_state,
                Err(error) => return self.early_error_result(cx, error),
            }
        } else {
            // Step 4. Otherwise, if the current entry of this is not null, then set
            // serializedState to current's session history entry's navigation API state.
            self.current_entry()
                .and_then(|current| current.session_history_entry_state())
        };
        // Step 5. If document is not fully active, then return an early error result for
        // an "InvalidStateError" DOMException.
        if !document.is_fully_active() {
            return self.early_error_result(
                cx,
                Error::InvalidState(Some("The document is not fully active".into())),
            );
        }
        // Step 6. If document's unload counter is greater than 0, then return an early
        // error result for an "InvalidStateError" DOMException.
        if document.is_prompting_or_unloading() {
            return self.early_error_result(
                cx,
                Error::InvalidState(Some("The document is unloading".into())),
            );
        }
        // Step 7. Let info be options["info"], if it exists; otherwise, undefined.
        // Step 8. Let apiMethodTracker be the result of setting up a navigate/reload API
        // method tracker for this given info and serializedState.
        let api_method_tracker = self.set_up_a_navigate_or_reload_api_method_tracker(
            cx,
            options.parent.info.as_handle_value(),
            serialized_state.clone(),
        );
        // Step 9. Reload document's node navigable with navigationAPIState set to
        // serializedState and apiMethodTracker set to apiMethodTracker.
        let load_data = load_data_for_navigation(&document, &self.window, document.url());
        // A document is always allowed to navigate its own navigable.
        let _ = navigate_with_details(
            cx,
            &document,
            &self.window,
            HistoryHandlingBehavior::Replace,
            true,
            load_data,
            NavigateEventDetails {
                navigation_api_state: Some(serialized_state),
                api_method_tracker: Some(&api_method_tracker),
                ..Default::default()
            },
        );
        // Step 10. Return a navigation API method tracker-derived result for
        // apiMethodTracker.
        self.api_method_tracker_derived_result(cx, &api_method_tracker)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigation-traverseto>
    fn TraverseTo(
        &self,
        cx: &mut CurrentRealm,
        key: DOMString,
        options: &NavigationOptions,
    ) -> RootedTraceableBox<NavigationResult> {
        self.ensure_entries_initialized(cx);
        let key = String::from(key);
        // Step 1. If this's current entry index is −1, then return an early error result
        // for an "InvalidStateError" DOMException.
        // Step 2. If this's entry list does not contain a NavigationHistoryEntry whose
        // session history entry's navigation API key equals key, then return an early
        // error result for an "InvalidStateError" DOMException.
        let has_entry = self.current_entry().is_some() &&
            self.entry_list
                .borrow()
                .iter()
                .any(|entry| entry.session_history_entry_key() == key);
        if !has_entry {
            return self.early_error_result(
                cx,
                Error::InvalidState(Some(
                    "There is no navigation history entry with this key".into(),
                )),
            );
        }
        // Step 3. Return the result of performing a navigation API traversal given this,
        // key, and options.
        self.perform_a_navigation_api_traversal(cx, key, options)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigation-back>
    fn Back(
        &self,
        cx: &mut CurrentRealm,
        options: &NavigationOptions,
    ) -> RootedTraceableBox<NavigationResult> {
        self.ensure_entries_initialized(cx);
        // Step 1. If this's current entry index is −1 or 0, then return an early error
        // result for an "InvalidStateError" DOMException.
        let previous_entry = self
            .current_entry()
            .and(self.current_entry_index.get())
            .and_then(|index| index.checked_sub(1))
            .and_then(|index| {
                self.entry_list
                    .borrow()
                    .get(index)
                    .map(|entry| entry.as_rooted())
            });
        let Some(previous_entry) = previous_entry else {
            return self.early_error_result(
                cx,
                Error::InvalidState(Some("There is no previous navigation history entry".into())),
            );
        };
        // Step 2. Let key be this's entry list[this's current entry index − 1]'s session
        // history entry's navigation API key.
        let key = previous_entry.session_history_entry_key();
        // Step 3. Return the result of performing a navigation API traversal given this,
        // key, and options.
        self.perform_a_navigation_api_traversal(cx, key, options)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-navigation-forward>
    fn Forward(
        &self,
        cx: &mut CurrentRealm,
        options: &NavigationOptions,
    ) -> RootedTraceableBox<NavigationResult> {
        self.ensure_entries_initialized(cx);
        // Step 1. If this's current entry index is −1 or is equal to this's entry list's
        // size − 1, then return an early error result for an "InvalidStateError"
        // DOMException.
        let next_entry = self
            .current_entry()
            .and(self.current_entry_index.get())
            .and_then(|index| {
                self.entry_list
                    .borrow()
                    .get(index + 1)
                    .map(|entry| entry.as_rooted())
            });
        let Some(next_entry) = next_entry else {
            return self.early_error_result(
                cx,
                Error::InvalidState(Some("There is no next navigation history entry".into())),
            );
        };
        // Step 2. Let key be this's entry list[this's current entry index + 1]'s session
        // history entry's navigation API key.
        let key = next_entry.session_history_entry_key();
        // Step 3. Return the result of performing a navigation API traversal given this,
        // key, and options.
        self.perform_a_navigation_api_traversal(cx, key, options)
    }

    // https://html.spec.whatwg.org/multipage/#handler-navigation-onnavigate
    event_handler!(navigate, GetOnnavigate, SetOnnavigate);

    // https://html.spec.whatwg.org/multipage/#handler-navigation-onnavigatesuccess
    event_handler!(navigatesuccess, GetOnnavigatesuccess, SetOnnavigatesuccess);

    // https://html.spec.whatwg.org/multipage/#handler-navigation-onnavigateerror
    event_handler!(navigateerror, GetOnnavigateerror, SetOnnavigateerror);

    // https://html.spec.whatwg.org/multipage/#handler-navigation-oncurrententrychange
    event_handler!(
        currententrychange,
        GetOncurrententrychange,
        SetOncurrententrychange
    );
}
