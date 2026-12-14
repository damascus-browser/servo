/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cmp::PartialEq;
use std::fmt;

use embedder_traits::ViewportDetails;
use log::debug;
use rustc_hash::{FxHashMap, FxHashSet};
use servo_base::id::{BrowsingContextId, HistoryStateId, PipelineId, WebViewId};
use servo_constellation_traits::{LoadData, NavigationApiEntries, NavigationApiEntry};
use servo_url::ServoUrl;

use crate::browsingcontext::NewBrowsingContextInfo;

/// Represents the joint session history
/// <https://html.spec.whatwg.org/multipage/#joint-session-history>
#[derive(Debug)]
pub struct JointSessionHistory {
    /// Diffs used to traverse to past entries. Oldest entries are at the back,
    /// the most recent entries are at the front.
    pub past: Vec<SessionHistoryDiff>,

    /// Diffs used to traverse to future entries. Oldest entries are at the back,
    /// the most recent entries are at the front.
    pub future: Vec<SessionHistoryDiff>,

    /// The navigation API's data about every session history entry that is the current entry
    /// of a browsing context, or that a diff leads to. A session history entry is only
    /// implied by the diffs around it, so its key, ID and state are kept here and the diffs
    /// refer to them.
    navigation_entries: FxHashMap<NavigationEntryHandle, NavigationApiEntry>,

    /// The current session history entry of each browsing context.
    current_navigation_entries: FxHashMap<BrowsingContextId, NavigationEntryHandle>,

    /// The next unused [`NavigationEntryHandle`].
    next_navigation_entry_handle: u64,
}

/// Identifies a session history entry in [`JointSessionHistory::navigation_entries`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct NavigationEntryHandle(u64);

/// A session history entry of a browsing context as seen by the navigation API, together
/// with how far the joint session history has to be traversed to reach it.
pub struct ReachableNavigationEntry {
    /// The entry.
    pub entry: NavigationApiEntry,
    /// The number of joint session history steps from the current position to the nearest
    /// step at which this entry is the current one of its browsing context: negative in the
    /// past, positive in the future.
    pub joint_delta: isize,
}

impl JointSessionHistory {
    pub fn new() -> JointSessionHistory {
        JointSessionHistory {
            past: Vec::new(),
            future: Vec::new(),
            navigation_entries: FxHashMap::default(),
            current_navigation_entries: FxHashMap::default(),
            next_navigation_entry_handle: 0,
        }
    }

    /// Record a new session history entry for the navigation API.
    pub fn add_navigation_entry(&mut self, entry: NavigationApiEntry) -> NavigationEntryHandle {
        let handle = NavigationEntryHandle(self.next_navigation_entry_handle);
        self.next_navigation_entry_handle += 1;
        self.navigation_entries.insert(handle, entry);
        handle
    }

    /// The current session history entry of the given browsing context.
    pub fn current_navigation_entry_handle(
        &self,
        browsing_context_id: BrowsingContextId,
    ) -> Option<NavigationEntryHandle> {
        self.current_navigation_entries
            .get(&browsing_context_id)
            .copied()
    }

    /// The current session history entry of the given browsing context. One is created if
    /// the browsing context does not have one yet.
    pub fn ensure_current_navigation_entry(
        &mut self,
        browsing_context_id: BrowsingContextId,
        pipeline_id: PipelineId,
        url: &ServoUrl,
    ) -> NavigationEntryHandle {
        if let Some(handle) = self.current_navigation_entry_handle(browsing_context_id) {
            return handle;
        }
        let handle = self.add_navigation_entry(NavigationApiEntry::new(url.clone(), pipeline_id));
        self.current_navigation_entries
            .insert(browsing_context_id, handle);
        handle
    }

    /// Make the given entry the current one of the given browsing context.
    pub fn set_current_navigation_entry(
        &mut self,
        browsing_context_id: BrowsingContextId,
        handle: NavigationEntryHandle,
    ) {
        self.current_navigation_entries
            .insert(browsing_context_id, handle);
    }

    pub fn navigation_entry(&self, handle: NavigationEntryHandle) -> Option<&NavigationApiEntry> {
        self.navigation_entries.get(&handle)
    }

    pub fn navigation_entry_mut(
        &mut self,
        handle: NavigationEntryHandle,
    ) -> Option<&mut NavigationApiEntry> {
        self.navigation_entries.get_mut(&handle)
    }

    /// The current session history entry of the given browsing context, for modification.
    pub fn current_navigation_entry_mut(
        &mut self,
        browsing_context_id: BrowsingContextId,
    ) -> Option<&mut NavigationApiEntry> {
        let handle = self.current_navigation_entry_handle(browsing_context_id)?;
        self.navigation_entries.get_mut(&handle)
    }

    /// Forget the navigation API data of session history entries that can no longer be
    /// reached, after diffs were dropped.
    pub fn discard_unreachable_navigation_entries(&mut self) {
        let mut reachable: FxHashSet<NavigationEntryHandle> =
            self.current_navigation_entries.values().copied().collect();
        for diff in self.past.iter().chain(self.future.iter()) {
            reachable.insert(diff.old_entry());
            reachable.insert(diff.new_entry());
        }
        self.navigation_entries
            .retain(|handle, _| reachable.contains(handle));
    }

    /// Drop every diff, keeping only the current session history entries.
    pub fn clear(&mut self) {
        self.past.clear();
        self.future.clear();
        self.discard_unreachable_navigation_entries();
    }

    /// All session history entries of the given browsing context, oldest first, with the
    /// index of the current one.
    ///
    /// <https://html.spec.whatwg.org/multipage/#getting-session-history-entries>
    pub fn navigation_entries_of_browsing_context(
        &self,
        browsing_context_id: BrowsingContextId,
    ) -> Option<(Vec<ReachableNavigationEntry>, usize)> {
        let current = self.current_navigation_entry_handle(browsing_context_id)?;
        let reachable = |handle: NavigationEntryHandle, joint_delta: isize| {
            self.navigation_entries
                .get(&handle)
                .map(|entry| ReachableNavigationEntry {
                    entry: entry.clone(),
                    joint_delta,
                })
        };

        // The most recent past diff is at the back of `past`.
        let mut entries = Vec::new();
        for (steps, diff) in self.past.iter().rev().enumerate() {
            if diff.browsing_context_id() == browsing_context_id {
                entries.push(reachable(diff.old_entry(), -(steps as isize + 1))?);
            }
        }
        entries.reverse();
        let current_index = entries.len();
        entries.push(reachable(current, 0)?);
        // The nearest future diff is at the back of `future`.
        for (steps, diff) in self.future.iter().rev().enumerate() {
            if diff.browsing_context_id() == browsing_context_id {
                entries.push(reachable(diff.new_entry(), steps as isize + 1)?);
            }
        }
        Some((entries, current_index))
    }

    /// The session history entries of the given browsing context that are exposed to its
    /// active document: those contiguous with the current entry and of its origin.
    ///
    /// <https://html.spec.whatwg.org/multipage/#getting-session-history-entries-for-the-navigation-api>
    pub fn navigation_api_entries(
        &self,
        browsing_context_id: BrowsingContextId,
    ) -> Option<(Vec<ReachableNavigationEntry>, usize)> {
        let (mut entries, current_index) =
            self.navigation_entries_of_browsing_context(browsing_context_id)?;
        let current = entries[current_index].entry.clone();
        let current_origin = current.url.origin();
        // The origin of a document is not known here. Entries of the current document
        // always share its origin; others are compared by the origin of their URL, which
        // leaves out documents that inherited their origin (`about:blank`, `blob:`...).
        let same_origin = |entry: &NavigationApiEntry| {
            entry.pipeline_id == current.pipeline_id || entry.url.origin() == current_origin
        };
        let first = entries[..current_index]
            .iter()
            .rposition(|reachable| !same_origin(&reachable.entry))
            .map_or(0, |index| index + 1);
        let end = entries[current_index + 1..]
            .iter()
            .position(|reachable| !same_origin(&reachable.entry))
            .map_or(entries.len(), |index| current_index + 1 + index);
        entries.truncate(end);
        entries.drain(..first);
        Some((entries, current_index - first))
    }

    /// The reply to a document asking for its navigation API entries.
    pub fn navigation_api_entries_for_script(
        &self,
        browsing_context_id: BrowsingContextId,
    ) -> Option<NavigationApiEntries> {
        let (entries, current_index) = self.navigation_api_entries(browsing_context_id)?;
        Some(NavigationApiEntries {
            entries: entries
                .into_iter()
                .map(|reachable| reachable.entry)
                .collect(),
            current_index,
        })
    }

    pub fn history_length(&self) -> usize {
        self.past.len() + 1 + self.future.len()
    }

    /// Add a diff after the current position, which makes its new entry the current entry
    /// of its browsing context. Returns the diffs to the future entries, which are discarded.
    pub fn push_diff(&mut self, diff: SessionHistoryDiff) -> Vec<SessionHistoryDiff> {
        debug!("pushing a past entry; removing future");
        self.current_navigation_entries
            .insert(diff.browsing_context_id(), diff.new_entry());
        self.past.push(diff);
        let discarded = std::mem::take(&mut self.future);
        if !discarded.is_empty() {
            self.discard_unreachable_navigation_entries();
        }
        discarded
    }

    pub fn replace_reloader(&mut self, old_reloader: NeedsToReload, new_reloader: NeedsToReload) {
        for diff in self.past.iter_mut().chain(self.future.iter_mut()) {
            diff.replace_reloader(&old_reloader, &new_reloader);
        }
        // The session history entries of the old pipeline now belong to the document of the
        // new one.
        let old_pipeline_id = old_reloader.pipeline_id();
        let new_pipeline_id = new_reloader.pipeline_id();
        if old_pipeline_id != new_pipeline_id {
            for entry in self.navigation_entries.values_mut() {
                if entry.pipeline_id == old_pipeline_id {
                    entry.pipeline_id = new_pipeline_id;
                }
            }
        }
    }

    /// Record that the current session history entry of the given browsing context was
    /// replaced by one with the given URL and, for `history.replaceState()`, history state:
    /// the diffs that lead to the current entry from either side have to lead to the new one.
    pub fn replace_history_state(
        &mut self,
        browsing_context_id: BrowsingContextId,
        history_state_id: Option<HistoryStateId>,
        url: ServoUrl,
    ) {
        // The most recent past diff is at the back of `past`.
        match self
            .past
            .iter_mut()
            .rev()
            .find(|diff| diff.browsing_context_id() == browsing_context_id)
        {
            Some(SessionHistoryDiff::Pipeline {
                new_history_state_id,
                new_url,
                ..
            }) => {
                if let Some(history_state_id) = history_state_id {
                    *new_history_state_id = history_state_id;
                }
                *new_url = url.clone();
            },
            Some(SessionHistoryDiff::Hash { new_url, .. }) => *new_url = url.clone(),
            Some(SessionHistoryDiff::BrowsingContext { .. }) | None => {},
        }

        // The nearest future diff is at the back of `future`.
        match self
            .future
            .iter_mut()
            .rev()
            .find(|diff| diff.browsing_context_id() == browsing_context_id)
        {
            Some(SessionHistoryDiff::Pipeline {
                old_history_state_id,
                old_url,
                ..
            }) => {
                if history_state_id.is_some() {
                    *old_history_state_id = history_state_id;
                }
                *old_url = url;
            },
            Some(SessionHistoryDiff::Hash { old_url, .. }) => *old_url = url,
            Some(SessionHistoryDiff::BrowsingContext { .. }) | None => {},
        }
    }

    pub fn remove_entries_for_browsing_context(&mut self, context_id: BrowsingContextId) {
        debug!("{}: Removing entries for browsing context", context_id);
        self.past.retain(|diff| match diff {
            SessionHistoryDiff::BrowsingContext {
                browsing_context_id,
                ..
            } => *browsing_context_id != context_id,
            _ => true,
        });
        self.future.retain(|diff| match diff {
            SessionHistoryDiff::BrowsingContext {
                browsing_context_id,
                ..
            } => *browsing_context_id != context_id,
            _ => true,
        });
        self.current_navigation_entries.remove(&context_id);
        self.discard_unreachable_navigation_entries();
    }
}

/// Represents a pending change in a session history, that will be applied
/// once the new pipeline has loaded and completed initial layout / paint.
#[derive(Debug)]
pub struct SessionHistoryChange {
    /// The browsing context to change.
    pub browsing_context_id: BrowsingContextId,

    /// The top-level browsing context ancestor.
    pub webview_id: WebViewId,

    /// The pipeline for the document being loaded.
    pub new_pipeline_id: PipelineId,

    /// The old pipeline that the new pipeline should replace.
    pub replace: Option<NeedsToReload>,

    /// Holds data for not-yet constructed browsing contexts that are not
    /// easily available when they need to be constructed.
    pub new_browsing_context_info: Option<NewBrowsingContextInfo>,

    /// The size and hidpi scale factor of the viewport for the browsing context.
    pub viewport_details: ViewportDetails,

    /// What happens to the navigation API key, ID and state of the replaced session
    /// history entry, when `replace` is set.
    pub replaced_entry: ReplacedNavigationEntry,
}

/// What a replacing [`SessionHistoryChange`] does to the navigation API data of the
/// session history entry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ReplacedNavigationEntry {
    /// The entry is replaced by a new one, which keeps the key only: a "replace" navigation.
    Replaced,
    /// The same entry gets a new document: a reload, or a traversal to an entry whose
    /// document was discarded.
    Kept,
}

/// Represents a pipeline or discarded pipeline in a history entry.
// FIXME: https://github.com/servo/servo/issues/34591
#[expect(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum NeedsToReload {
    /// Represents a pipeline that has not been discarded
    No(PipelineId),
    /// Represents a pipeline that has been discarded and must be reloaded with the given `LoadData`
    /// if ever traversed to.
    Yes(PipelineId, LoadData),
}

impl fmt::Display for NeedsToReload {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            NeedsToReload::No(pipeline_id) => write!(fmt, "Alive({})", pipeline_id),
            NeedsToReload::Yes(pipeline_id, ..) => write!(fmt, "Dead({})", pipeline_id),
        }
    }
}

impl NeedsToReload {
    pub fn alive_pipeline_id(&self) -> Option<PipelineId> {
        match *self {
            NeedsToReload::No(pipeline_id) => Some(pipeline_id),
            NeedsToReload::Yes(..) => None,
        }
    }

    /// The pipeline of the document, whether or not it has been discarded.
    pub fn pipeline_id(&self) -> PipelineId {
        match *self {
            NeedsToReload::No(pipeline_id) | NeedsToReload::Yes(pipeline_id, ..) => pipeline_id,
        }
    }
}

// Custom `PartialEq` that only compares the `PipelineId`s of the same variants while ignoring `LoadData`
impl PartialEq for NeedsToReload {
    fn eq(&self, other: &NeedsToReload) -> bool {
        match *self {
            NeedsToReload::No(pipeline_id) => match *other {
                NeedsToReload::No(other_pipeline_id) => pipeline_id == other_pipeline_id,
                _ => false,
            },
            NeedsToReload::Yes(pipeline_id, _) => match *other {
                NeedsToReload::Yes(other_pipeline_id, _) => pipeline_id == other_pipeline_id,
                _ => false,
            },
        }
    }
}

/// Represents a the difference between two adjacent session history entries.
// FIXME: https://github.com/servo/servo/issues/34591
#[expect(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum SessionHistoryDiff {
    /// Represents a diff where the active pipeline of an entry changed.
    BrowsingContext {
        /// The browsing context whose pipeline changed
        browsing_context_id: BrowsingContextId,
        /// The previous pipeline (used when traversing into the past)
        old_reloader: NeedsToReload,
        /// The next pipeline (used when traversing into the future)
        new_reloader: NeedsToReload,
        /// The session history entry before this diff.
        old_entry: NavigationEntryHandle,
        /// The session history entry after this diff.
        new_entry: NavigationEntryHandle,
    },
    /// Represents a diff where the active state of a pipeline changed.
    Pipeline {
        /// The browsing context of the pipeline.
        browsing_context_id: BrowsingContextId,
        /// The pipeline whose history state changed.
        pipeline_reloader: NeedsToReload,
        /// The old history state id.
        old_history_state_id: Option<HistoryStateId>,
        /// The old url
        old_url: ServoUrl,
        /// The new history state id.
        new_history_state_id: HistoryStateId,
        /// The new url
        new_url: ServoUrl,
        /// The session history entry before this diff.
        old_entry: NavigationEntryHandle,
        /// The session history entry after this diff.
        new_entry: NavigationEntryHandle,
    },
    Hash {
        /// The browsing context of the pipeline.
        browsing_context_id: BrowsingContextId,
        pipeline_reloader: NeedsToReload,
        old_url: ServoUrl,
        new_url: ServoUrl,
        /// The session history entry before this diff.
        old_entry: NavigationEntryHandle,
        /// The session history entry after this diff.
        new_entry: NavigationEntryHandle,
    },
}

impl SessionHistoryDiff {
    /// The browsing context whose session history entry this diff changes.
    pub fn browsing_context_id(&self) -> BrowsingContextId {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                browsing_context_id,
                ..
            } |
            SessionHistoryDiff::Pipeline {
                browsing_context_id,
                ..
            } |
            SessionHistoryDiff::Hash {
                browsing_context_id,
                ..
            } => browsing_context_id,
        }
    }

    /// The session history entry of the browsing context before this diff.
    pub fn old_entry(&self) -> NavigationEntryHandle {
        match *self {
            SessionHistoryDiff::BrowsingContext { old_entry, .. } |
            SessionHistoryDiff::Pipeline { old_entry, .. } |
            SessionHistoryDiff::Hash { old_entry, .. } => old_entry,
        }
    }

    /// The session history entry of the browsing context after this diff.
    pub fn new_entry(&self) -> NavigationEntryHandle {
        match *self {
            SessionHistoryDiff::BrowsingContext { new_entry, .. } |
            SessionHistoryDiff::Pipeline { new_entry, .. } |
            SessionHistoryDiff::Hash { new_entry, .. } => new_entry,
        }
    }

    /// Whether traversing this diff changes the document of the browsing context.
    pub fn changes_document(&self) -> bool {
        matches!(self, SessionHistoryDiff::BrowsingContext { .. })
    }

    /// Returns the old pipeline id if that pipeline is still alive, otherwise returns `None`
    pub fn alive_old_pipeline(&self) -> Option<PipelineId> {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref old_reloader, ..
            } => match *old_reloader {
                NeedsToReload::No(pipeline_id) => Some(pipeline_id),
                NeedsToReload::Yes(..) => None,
            },
            _ => None,
        }
    }

    /// Returns the new pipeline id if that pipeline is still alive, otherwise returns `None`
    pub fn alive_new_pipeline(&self) -> Option<PipelineId> {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref new_reloader, ..
            } => match *new_reloader {
                NeedsToReload::No(pipeline_id) => Some(pipeline_id),
                NeedsToReload::Yes(..) => None,
            },
            _ => None,
        }
    }

    /// Replaces all occurances of the replaced pipeline with a new pipeline
    pub fn replace_reloader(
        &mut self,
        replaced_reloader: &NeedsToReload,
        reloader: &NeedsToReload,
    ) {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref mut old_reloader,
                ref mut new_reloader,
                ..
            } => {
                if *old_reloader == *replaced_reloader {
                    *old_reloader = reloader.clone();
                }
                if *new_reloader == *replaced_reloader {
                    *new_reloader = reloader.clone();
                }
            },
            SessionHistoryDiff::Pipeline {
                ref mut pipeline_reloader,
                ..
            } => {
                if *pipeline_reloader == *replaced_reloader {
                    *pipeline_reloader = reloader.clone();
                }
            },
            SessionHistoryDiff::Hash {
                ref mut pipeline_reloader,
                ..
            } => {
                if *pipeline_reloader == *replaced_reloader {
                    *pipeline_reloader = reloader.clone();
                }
            },
        }
    }
}
