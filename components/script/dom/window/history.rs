/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::cmp::Ordering;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::Heap;
use js::jsval::{JSVal, NullValue, UndefinedValue};
use js::rust::{HandleValue, MutableHandleValue};
use net_traits::CoreResourceMsg;
use profile_traits::generic_channel;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_base::generic_channel::GenericSend;
use servo_base::id::HistoryStateId;
use servo_constellation_traits::{
    HistoryTraversalSource, NavigationHistoryBehavior, ScriptToConstellationMessage,
    SessionHistoryTraversalRequest, StructuredSerializedData, TraversalDirection,
};
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::HistoryBinding::HistoryMethods;
use crate::dom::bindings::codegen::Bindings::LocationBinding::Location_Binding::LocationMethods;
use crate::dom::bindings::codegen::Bindings::NavigationBinding::NavigationType;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{AsHandleValue, Dom, DomRoot};
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::bindings::structuredclone;
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::hashchangeevent::HashChangeEvent;
use crate::dom::popstateevent::PopStateEvent;
use crate::dom::window::Window;
use crate::dom::window::navigation::NavigateEventOutcome;
use crate::dom::window::navigationdestination::NavigationDestinationState;
use crate::navigation::UserNavigationInvolvement;

enum PushOrReplace {
    Push,
    Replace,
}

/// <https://html.spec.whatwg.org/multipage/#the-history-interface>
#[dom_struct]
pub(crate) struct History {
    reflector_: Reflector,
    window: Dom<Window>,
    #[ignore_malloc_size_of = "mozjs"]
    state: Heap<JSVal>,
    #[no_trace]
    state_id: Cell<Option<HistoryStateId>>,
}

impl History {
    pub(crate) fn new_inherited(window: &Window) -> History {
        History {
            reflector_: Reflector::new(),
            window: Dom::from_ref(window),
            state: Heap::default(),
            state_id: Cell::new(None),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, window: &Window) -> DomRoot<History> {
        let dom_root = reflect_dom_object(cx, Box::new(History::new_inherited(window)), window);
        dom_root.state.set(NullValue());
        dom_root
    }
}

impl History {
    fn traverse_history(&self, direction: TraversalDirection) -> ErrorResult {
        if !self.window.Document().is_fully_active() {
            return Err(Error::Security(Some("Document is not fully active".into())));
        }
        let _ = self
            .window
            .as_global_scope()
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::TraverseHistory(
                SessionHistoryTraversalRequest::new(
                    self.window.webview_id(),
                    direction,
                    HistoryTraversalSource::Script,
                ),
            ));
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#restore-the-history-object-state>
    ///
    /// Give the document the classic history API state of its session history entry,
    /// without firing any event: this is also what happens to a document that was loaded
    /// again because its entry was traversed to.
    pub(crate) fn restore_state(&self, cx: &mut JSContext, state_id: Option<HistoryStateId>) {
        self.state_id.set(state_id);
        let serialized_data = match state_id {
            Some(state_id) => {
                let (tx, rx) =
                    generic_channel::channel(self.global().time_profiler_chan().clone()).unwrap();
                let _ = self
                    .window
                    .as_global_scope()
                    .resource_threads()
                    .send(CoreResourceMsg::GetHistoryState(state_id, tx));
                rx.recv().unwrap()
            },
            None => None,
        };

        match serialized_data {
            Some(data) => {
                let data = StructuredSerializedData {
                    serialized: data,
                    ..Default::default()
                };
                rooted!(&in(cx) let mut state = UndefinedValue());
                if structuredclone::read(
                    cx,
                    self.window.as_global_scope(),
                    data,
                    state.handle_mut(),
                )
                .is_err()
                {
                    warn!("Error reading structuredclone data");
                }
                self.state.set(state.get());
            },
            None => {
                self.state.set(NullValue());
            },
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#history-traversal>
    /// Steps 5-16
    pub(crate) fn activate_state(
        &self,
        cx: &mut JSContext,
        state_id: Option<HistoryStateId>,
        url: ServoUrl,
    ) {
        // Steps 5
        let document = self.window.Document();
        let old_url = document.url();
        // The session history entries of a document only have URLs that the document could
        // have given itself. Anything else is the entry of another document, and this one
        // must not take its URL for its own.
        if !Self::can_have_url_rewritten(&old_url, &url) {
            return warn!("Not traversing to the session history entry of another document");
        }
        document.set_url(url.clone());

        // Step 6
        let hash_changed = old_url.fragment() != url.fragment();

        // Step 8
        if let Some(fragment) = url.fragment() {
            document.scroll_to_the_fragment(cx, fragment);
        }

        // Step 11
        let state_changed = state_id != self.state_id.get();
        self.restore_state(cx, state_id);

        // <https://html.spec.whatwg.org/multipage/#update-document-for-history-step-application>
        // Step 6.4.1. Update the navigation API entries for a same-document navigation
        // given navigation, entry, and "traverse".
        if let Some(navigation) = self.window.navigation_if_created() {
            navigation.update_entries_for_same_document_navigation(cx, NavigationType::Traverse);
        }

        // TODO: Queue events on DOM Manipulation task source if non-blocking flag is set.
        // Step 16.1. A traversal between the entries of fragment navigations fires
        // `popstate` too, although these share their state.
        if state_changed || hash_changed {
            PopStateEvent::dispatch_jsval(
                cx,
                self.window.upcast::<EventTarget>(),
                &self.window,
                self.state.as_handle_value(),
            );
        }

        // Step 16.3
        if hash_changed {
            let event = HashChangeEvent::new(
                cx,
                &self.window,
                atom!("hashchange"),
                false,
                false,
                old_url.into_string(),
                url.into_string(),
            );
            event
                .upcast::<Event>()
                .fire(cx, self.window.upcast::<EventTarget>());
        }
    }

    /// A fragment navigation made a new session history entry for the document, which has
    /// no classic history API state:
    /// <https://html.spec.whatwg.org/multipage/#navigate-fragid>
    pub(crate) fn clear_state_for_fragment_navigation(&self, replaced_entry: bool) {
        let old_state_id = self.state_id.take();
        // The state of an entry that was replaced has no use anymore. That of an entry
        // that was left is wanted again when it is traversed to.
        if replaced_entry && let Some(old_state_id) = old_state_id {
            self.remove_states(vec![old_state_id]);
        }
        self.state.set(NullValue());
    }

    pub(crate) fn remove_states(&self, states: Vec<HistoryStateId>) {
        let _ = self
            .window
            .as_global_scope()
            .resource_threads()
            .send(CoreResourceMsg::RemoveHistoryStates(states));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-history-pushstate>
    /// <https://html.spec.whatwg.org/multipage/#dom-history-replacestate>
    fn push_or_replace_state(
        &self,
        cx: &mut JSContext,
        data: HandleValue,
        _title: DOMString,
        url: Option<USVString>,
        push_or_replace: PushOrReplace,
    ) -> ErrorResult {
        // Step 1
        let document = self.window.Document();

        // Step 2
        if !document.is_fully_active() {
            return Err(Error::Security(Some("Document is not fully active".into())));
        }

        // TODO: Step 3 Optionally abort these steps
        // https://github.com/servo/servo/issues/19159

        // Step 4. Let serializedData be StructuredSerializeForStorage(data). Rethrow any exceptions.
        let serialized_data = structuredclone::write(cx, data, None)?;

        // Step 5. Let newURL be document's URL.
        let new_url: ServoUrl = match url {
            // Step 6. If url is not null or the empty string, then:
            Some(urlstring) => {
                let document_url = document.url();

                // Step 6.1 Set newURL to the result of encoding-parsing a URL given url,
                // relative to the relevant settings object of history.
                let Ok(url) = ServoUrl::parse_with_base(Some(&document_url), &urlstring.0) else {
                    // Step 6.2 If newURL is failure, then throw a "SecurityError" DOMException.
                    return Err(Error::Security(Some("Invalid target URL".into())));
                };

                // Step 6.3 If document cannot have its URL rewritten to newURL,
                // then throw a "SecurityError" DOMException.
                if !Self::can_have_url_rewritten(&document_url, &url) {
                    return Err(Error::Security(Some(
                        "Document cannot have URL rewritten".into(),
                    )));
                }

                url
            },
            None => document.url(),
        };

        let history_handling = match push_or_replace {
            PushOrReplace::Push => NavigationHistoryBehavior::Push,
            PushOrReplace::Replace => NavigationHistoryBehavior::Replace,
        };

        // Step 8. Let navigation be history's relevant global object's navigation API.
        // Step 9. Let continue be the result of firing a push/replace/reload navigate event
        // at navigation with navigationType set to historyHandling, isSameDocument set to
        // true, destinationURL set to newURL, and classicHistoryAPIState set to
        // serializedData.
        // Step 10. If continue is false, then return.
        if let Some(navigation) = self.window.navigation_if_created() {
            let outcome = navigation.fire_a_push_replace_reload_navigate_event(
                cx,
                match push_or_replace {
                    PushOrReplace::Push => NavigationType::Push,
                    PushOrReplace::Replace => NavigationType::Replace,
                },
                new_url.clone(),
                true,
                UserNavigationInvolvement::None,
                None,
                None,
                NavigationDestinationState::Null,
                // The event keeps the whole serialization, for when it is intercepted.
                Some(postcard::to_allocvec(&serialized_data).map_err(|_| {
                    Error::DataClone(Some("History state cannot be stored".into()))
                })?),
                None,
            );
            // An intercepted navigation has run the URL and history update steps already.
            if outcome != NavigateEventOutcome::Continue {
                return Ok(());
            }
        }

        // Step 11. Run the URL and history update steps given document and newURL, with
        // serializedData set to serializedData and historyHandling set to historyHandling.
        self.url_and_history_update_steps(cx, new_url, Some(serialized_data), history_handling);

        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#url-and-history-update-steps>
    pub(crate) fn url_and_history_update_steps(
        &self,
        cx: &mut JSContext,
        new_url: ServoUrl,
        serialized_data: Option<StructuredSerializedData>,
        history_handling: NavigationHistoryBehavior,
    ) {
        let document = self.window.Document();

        // TODO: Step 4. If document's is initial about:blank is true, then set
        // historyHandling to "replace".
        let is_push = history_handling == NavigationHistoryBehavior::Push;

        // Step 3. Let newEntry be a new session history entry, whose classic history API
        // state is serializedData if it is not null; otherwise activeEntry's classic
        // history API state.
        let serialized_data_for_new_entry = match serialized_data.as_ref() {
            Some(serialized_data) => Some(serialized_data.serialized.clone()),
            // A new entry gets its own copy of the state of the active entry, because the
            // state of an entry is dropped along with the entry.
            None if is_push => self.state_id.get().and_then(|state_id| {
                let (sender, receiver) =
                    generic_channel::channel(self.global().time_profiler_chan().clone())?;
                self.window
                    .as_global_scope()
                    .resource_threads()
                    .send(CoreResourceMsg::GetHistoryState(state_id, sender))
                    .ok()?;
                receiver.recv().ok()?
            }),
            // The entry that replaces the active one keeps the state that is stored for it.
            None => None,
        };

        // Steps 5-7 and 11. Set navigable's active session history entry to newEntry.
        let state_id = if is_push {
            let state_id = HistoryStateId::new();
            self.state_id.set(Some(state_id));
            let msg = ScriptToConstellationMessage::PushHistoryState(state_id, new_url.clone());
            let _ = self
                .window
                .as_global_scope()
                .script_to_constellation_chan()
                .send(msg);
            state_id
        } else {
            let state_id = match self.state_id.get() {
                Some(state_id) => state_id,
                None => {
                    let state_id = HistoryStateId::new();
                    self.state_id.set(Some(state_id));
                    state_id
                },
            };
            let msg = ScriptToConstellationMessage::ReplaceHistoryState(state_id, new_url.clone());
            let _ = self
                .window
                .as_global_scope()
                .script_to_constellation_chan()
                .send(msg);
            state_id
        };

        if let Some(serialized_data) = serialized_data_for_new_entry {
            let _ = self
                .window
                .as_global_scope()
                .resource_threads()
                .send(CoreResourceMsg::SetHistoryState(state_id, serialized_data));
        }

        // TODO: Update current entry to represent a GET request
        // https://github.com/servo/servo/issues/19156

        // Step 8. If serializedData is not null, then restore the history object state
        // given document and newEntry.
        if let Some(serialized_data) = serialized_data {
            rooted!(&in(cx) let mut state = UndefinedValue());
            if structuredclone::read(
                cx,
                self.window.as_global_scope(),
                serialized_data,
                state.handle_mut(),
            )
            .is_err()
            {
                warn!("Error reading structuredclone data");
            }
            self.state.set(state.get());
        }

        // Step 9. Set the URL given document to newURL.
        document.set_url(new_url);

        // TODO: Step 10 Update Document's latest entry to current entry
        // https://github.com/servo/servo/issues/19158

        // Step 12. Update the navigation API entries for a same-document navigation given
        // document's relevant global object's navigation API, newEntry, and
        // historyHandling.
        if let Some(navigation) = self.window.navigation_if_created() {
            navigation.update_entries_for_same_document_navigation(
                cx,
                if is_push {
                    NavigationType::Push
                } else {
                    NavigationType::Replace
                },
            );
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#can-have-its-url-rewritten>
    /// Step 2-6
    pub(crate) fn can_have_url_rewritten(document_url: &ServoUrl, target_url: &ServoUrl) -> bool {
        // Step 2. If targetURL and documentURL differ in their scheme, username,
        // password, host, or port components, then return false.
        if target_url.scheme() != document_url.scheme() ||
            target_url.username() != document_url.username() ||
            target_url.password() != document_url.password() ||
            target_url.host() != document_url.host() ||
            target_url.port() != document_url.port()
        {
            return false;
        }

        // Step 3. If targetURL's scheme is an HTTP(S) scheme, then return true.
        if target_url.scheme() == "http" || target_url.scheme() == "https" {
            return true;
        }

        // Step 4. If targetURL's scheme is "file", then:
        if target_url.scheme() == "file" {
            // Step 4.1 If targetURL and documentURL differ in their path component, then return false.
            // Step 4.2 Return true.
            return target_url.path() == document_url.path();
        }

        // Step 5. If targetURL and documentURL differ in their path component
        // or query components, then return false.
        if target_url.path() != document_url.path() || target_url.query() != document_url.query() {
            return false;
        }

        // Step 6. Return true.
        true
    }
}

impl HistoryMethods<crate::DomTypeHolder> for History {
    /// <https://html.spec.whatwg.org/multipage/#dom-history-state>
    fn GetState(&self, _cx: &mut JSContext, mut retval: MutableHandleValue) -> Fallible<()> {
        if !self.window.Document().is_fully_active() {
            return Err(Error::Security(Some("Document is not fully active".into())));
        }
        retval.set(self.state.get());
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-history-length>
    fn GetLength(&self) -> Fallible<u32> {
        if !self.window.Document().is_fully_active() {
            return Err(Error::Security(Some("Document is not fully active".into())));
        }

        let Some((sender, recv)) =
            generic_channel::channel(self.global().time_profiler_chan().clone())
        else {
            return Err(Error::InvalidState(Some(
                "Failed to create channel to get session history length".into(),
            )));
        };

        let msg = ScriptToConstellationMessage::JointSessionHistoryLength(sender);

        self.window
            .as_global_scope()
            .script_to_constellation_chan()
            .send(msg)
            .map_err(|_| {
                Error::InvalidState(Some("Failed to send session history length request".into()))
            })?;

        recv.recv().map_err(|_| {
            Error::InvalidState(Some("Failed to receive session history length".into()))
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-history-go>
    fn Go(&self, cx: &mut JSContext, delta: i32) -> ErrorResult {
        let direction = match delta.cmp(&0) {
            Ordering::Greater => TraversalDirection::Forward(delta as usize),
            Ordering::Less => TraversalDirection::Back(-delta as usize),
            Ordering::Equal => return self.window.Location(cx).Reload(cx),
        };

        self.traverse_history(direction)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-history-back>
    fn Back(&self) -> ErrorResult {
        self.traverse_history(TraversalDirection::Back(1))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-history-forward>
    fn Forward(&self) -> ErrorResult {
        self.traverse_history(TraversalDirection::Forward(1))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-history-pushstate>
    fn PushState(
        &self,
        cx: &mut JSContext,
        data: HandleValue,
        title: DOMString,
        url: Option<USVString>,
    ) -> ErrorResult {
        self.push_or_replace_state(cx, data, title, url, PushOrReplace::Push)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-history-replacestate>
    fn ReplaceState(
        &self,
        cx: &mut JSContext,
        data: HandleValue,
        title: DOMString,
        url: Option<USVString>,
    ) -> ErrorResult {
        self.push_or_replace_state(cx, data, title, url, PushOrReplace::Replace)
    }
}
