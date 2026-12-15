/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cmp::{PartialEq, Reverse};
use std::fmt;

use embedder_traits::ViewportDetails;
use log::debug;
use rustc_hash::{FxHashMap, FxHashSet};
use servo_base::id::{BrowsingContextId, HistoryStateId, PipelineId, WebViewId};
use servo_constellation_traits::{
    LoadData, MAX_NAVIGATION_API_STATE_SIZE, NavigationApiEntries, NavigationApiEntry,
};
use servo_url::{ImmutableOrigin, ServoUrl};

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

    /// The [classic history API state] of the session history entries that have one. It
    /// was set by a document of the origin that the entry has in `navigation_entries`,
    /// and is only ever given to a document of that origin. This is kept apart from
    /// [`NavigationApiEntry`], which script gets to see.
    ///
    /// [classic history API state]: https://html.spec.whatwg.org/multipage/#she-classic-history-api-state
    history_states: FxHashMap<NavigationEntryHandle, HistoryStateId>,

    /// The current session history entry of each browsing context.
    current_navigation_entries: FxHashMap<BrowsingContextId, NavigationEntryHandle>,

    /// The next unused [`NavigationEntryHandle`].
    next_navigation_entry_handle: u64,
}

/// Identifies a session history entry in [`JointSessionHistory::navigation_entries`].
/// Handles are given out in order, so that of two entries the older one has the lesser handle.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct NavigationEntryHandle(u64);

/// The most session history entries that the navigation API shows to a document: those
/// nearest to the current one. Without a bound, a document that keeps adding entries would
/// make every one of its navigations slower than the last.
pub const MAX_NAVIGATION_API_ENTRIES: usize = 256;

/// The most bytes of navigation API state that are kept for the session history entries that
/// one origin has in one browsing context. Past that, the entries of that origin that are
/// farthest from the current one lose theirs.
pub const MAX_NAVIGATION_API_STATE_SIZE_PER_BROWSING_CONTEXT: usize = 32 * 1024 * 1024;

/// The most bytes of navigation API state that are kept for all session history entries of a
/// joint session history: those of every origin, in a top-level browsing context and all of
/// its descendants. Past that, the origin that has the most of it loses some. What an origin
/// has is counted as [`counted_navigation_api_state_size`] does.
pub const MAX_NAVIGATION_API_STATE_SIZE_PER_JOINT_SESSION_HISTORY: usize = 64 * 1024 * 1024;

/// The bytes of navigation API state of an origin that are not counted towards
/// [`MAX_NAVIGATION_API_STATE_SIZE_PER_JOINT_SESSION_HISTORY`].
const UNCOUNTED_NAVIGATION_API_STATE_SIZE: usize = 64 * 1024;

/// The steps in which the rest of the navigation API state of an origin is counted.
const NAVIGATION_API_STATE_SIZE_STEP: usize = 1024 * 1024;

/// The most origins that keep navigation API state in a joint session history: those with the
/// most recent entries. This bounds what [`UNCOUNTED_NAVIGATION_API_STATE_SIZE`] adds up to.
const MAX_ORIGINS_WITH_NAVIGATION_API_STATE: usize = 256;

/// What an origin with `size` bytes of navigation API state is taken to have when the state
/// of all origins is limited. A document can find out when the limit is reached, by looking
/// at which of its own entries still have state. This is coarse so that it does not tell how
/// much state other origins have: most have none or little, which is the same here.
fn counted_navigation_api_state_size(size: usize) -> usize {
    size.saturating_sub(UNCOUNTED_NAVIGATION_API_STATE_SIZE)
        .next_multiple_of(NAVIGATION_API_STATE_SIZE_STEP)
}

/// A session history entry of a browsing context as seen by the navigation API, together
/// with how far the joint session history has to be traversed to reach it.
pub struct ReachableNavigationEntry<'a> {
    /// The handle of the entry.
    pub handle: NavigationEntryHandle,
    /// The entry.
    pub entry: &'a NavigationApiEntry,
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
            history_states: FxHashMap::default(),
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

    /// The current session history entry of the given browsing context. The given one is
    /// recorded if the browsing context does not have one yet, with the given classic
    /// history API state: that of its document at that point.
    pub fn ensure_current_navigation_entry(
        &mut self,
        browsing_context_id: BrowsingContextId,
        history_state_id: Option<HistoryStateId>,
        new_entry: impl FnOnce() -> NavigationApiEntry,
    ) -> NavigationEntryHandle {
        if let Some(handle) = self.current_navigation_entry_handle(browsing_context_id) {
            return handle;
        }
        let handle = self.add_navigation_entry(new_entry());
        self.set_history_state(handle, history_state_id);
        self.current_navigation_entries
            .insert(browsing_context_id, handle);
        handle
    }

    /// <https://html.spec.whatwg.org/multipage/#she-classic-history-api-state>
    pub fn history_state(&self, handle: NavigationEntryHandle) -> Option<HistoryStateId> {
        self.history_states.get(&handle).copied()
    }

    /// Record the classic history API state of a session history entry, or that it has none.
    pub fn set_history_state(
        &mut self,
        handle: NavigationEntryHandle,
        history_state_id: Option<HistoryStateId>,
    ) {
        match history_state_id {
            Some(history_state_id) => self.history_states.insert(handle, history_state_id),
            None => self.history_states.remove(&handle),
        };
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
        self.history_states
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
    ) -> Option<(Vec<ReachableNavigationEntry<'_>>, usize)> {
        let current = self.current_navigation_entry_handle(browsing_context_id)?;
        let reachable = |handle: NavigationEntryHandle, joint_delta: isize| {
            self.navigation_entries
                .get(&handle)
                .map(|entry| ReachableNavigationEntry {
                    handle,
                    entry,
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

    /// The session history entries of the given browsing context that are exposed to a
    /// document of the given origin whose entry is the current one: those contiguous with
    /// the current entry and of that origin, and no more than
    /// [`MAX_NAVIGATION_API_ENTRIES`] of them. Nothing is exposed if the current entry
    /// does not have that origin.
    ///
    /// The origin is that of the document that asks, as the constellation recorded it, and
    /// not that of the current entry: what a document sees never depends on which entry
    /// happens to be the current one.
    ///
    /// <https://html.spec.whatwg.org/multipage/#getting-session-history-entries-for-the-navigation-api>
    pub fn navigation_api_entries(
        &self,
        browsing_context_id: BrowsingContextId,
        origin: &ImmutableOrigin,
    ) -> Option<(Vec<ReachableNavigationEntry<'_>>, usize)> {
        let current_handle = self.current_navigation_entry_handle(browsing_context_id)?;
        let current = self.navigation_entries.get(&current_handle)?;
        if current.origin != *origin {
            return None;
        }
        // Walk away from the current entry on both sides, for as long as the entries have
        // its origin. Origins are the only thing compared here: that two entries have, or
        // had, the same pipeline says nothing about who may see them.
        let limit = MAX_NAVIGATION_API_ENTRIES - 1;
        let contiguous = |handles: &mut dyn Iterator<Item = (NavigationEntryHandle, isize)>| {
            let mut entries = Vec::new();
            for (handle, joint_delta) in handles {
                let Some(entry) = self.navigation_entries.get(&handle) else {
                    break;
                };
                if entry.origin != *origin {
                    break;
                }
                entries.push(ReachableNavigationEntry {
                    handle,
                    entry,
                    joint_delta,
                });
                if entries.len() == limit {
                    break;
                }
            }
            entries
        };
        // The most recent past diff is at the back of `past`, and the nearest future diff
        // at the back of `future`.
        let mut before = contiguous(
            &mut self
                .past
                .iter()
                .rev()
                .enumerate()
                .filter(|(_, diff)| diff.browsing_context_id() == browsing_context_id)
                .map(|(steps, diff)| (diff.old_entry(), -(steps as isize + 1))),
        );
        let mut after = contiguous(
            &mut self
                .future
                .iter()
                .rev()
                .enumerate()
                .filter(|(_, diff)| diff.browsing_context_id() == browsing_context_id)
                .map(|(steps, diff)| (diff.new_entry(), steps as isize + 1)),
        );

        // Keep the entries nearest to the current one, on both sides if there are too many.
        let keep_after = after.len().min(MAX_NAVIGATION_API_ENTRIES / 2);
        let keep_before = before.len().min(limit - keep_after);
        let keep_after = after.len().min(limit - keep_before);
        before.truncate(keep_before);
        after.truncate(keep_after);

        let mut entries = before;
        entries.reverse();
        let current_index = entries.len();
        entries.push(ReachableNavigationEntry {
            handle: current_handle,
            entry: current,
            joint_delta: 0,
        });
        entries.append(&mut after);
        Some((entries, current_index))
    }

    /// The reply to a document asking for its navigation API entries. The entries are
    /// listed without their state, which a document asks for when script wants it.
    pub fn navigation_api_entries_for_script(
        &self,
        browsing_context_id: BrowsingContextId,
        origin: &ImmutableOrigin,
    ) -> Option<NavigationApiEntries> {
        let (entries, current_index) = self.navigation_api_entries(browsing_context_id, origin)?;
        Some(NavigationApiEntries {
            entries: entries
                .into_iter()
                .map(|reachable| reachable.entry.without_state())
                .collect(),
            current_index,
        })
    }

    /// Set the navigation API state of the current session history entry of the given
    /// browsing context. A state that is too large is not kept. Returns how many entries
    /// lost their state to make room, as [`Self::limit_navigation_api_state`] does.
    pub fn set_current_navigation_api_state(
        &mut self,
        browsing_context_id: BrowsingContextId,
        state: Option<Vec<u8>>,
    ) -> usize {
        let Some(entry) = self.current_navigation_entry_mut(browsing_context_id) else {
            return 0;
        };
        entry.state = state.filter(|state| state.len() <= MAX_NAVIGATION_API_STATE_SIZE);
        self.limit_navigation_api_state(browsing_context_id)
    }

    /// Keep the navigation API state of the session history entries of the given browsing
    /// context within [`MAX_NAVIGATION_API_STATE_SIZE_PER_BROWSING_CONTEXT`] for every
    /// origin that has entries there, by dropping the state of the entries of that origin
    /// that are farthest from the current one. This budget is per origin, so that a document
    /// can neither push out the state of another origin with it, nor learn from the fate of
    /// its own state how much the others keep.
    ///
    /// After that, the same is done for the whole joint session history, within
    /// [`MAX_NAVIGATION_API_STATE_SIZE_PER_JOINT_SESSION_HISTORY`], as described at
    /// [`Self::limit_total_navigation_api_state`].
    ///
    /// Returns how many entries of the origin of the current entry lost their state, which is
    /// what the document of that entry may be told. `getState()` of those returns
    /// `undefined` from now on, in every document that has not read the state yet.
    pub fn limit_navigation_api_state(&mut self, browsing_context_id: BrowsingContextId) -> usize {
        let Some((entries, _)) = self.navigation_entries_of_browsing_context(browsing_context_id)
        else {
            return 0;
        };
        // The entries with state of each origin, with their distance from the current one
        // and the size of their state.
        let mut by_origin: Vec<(&ImmutableOrigin, Vec<(NavigationEntryHandle, usize, usize)>)> =
            Vec::new();
        for reachable in &entries {
            let Some(state) = reachable.entry.state.as_ref() else {
                continue;
            };
            let with_state = (
                reachable.handle,
                reachable.joint_delta.unsigned_abs(),
                state.len(),
            );
            match by_origin
                .iter_mut()
                .find(|(origin, _)| **origin == reachable.entry.origin)
            {
                Some((_, entries)) => entries.push(with_state),
                None => by_origin.push((&reachable.entry.origin, vec![with_state])),
            }
        }
        let mut to_drop = Vec::new();
        for (_, mut with_state) in by_origin {
            let mut total: usize = with_state.iter().map(|&(_, _, size)| size).sum();
            // Nearest first, so that the farthest are popped first.
            with_state.sort_by_key(|&(_, distance, _)| distance);
            while total > MAX_NAVIGATION_API_STATE_SIZE_PER_BROWSING_CONTEXT {
                let Some((handle, _, size)) = with_state.pop() else {
                    break;
                };
                to_drop.push(handle);
                total -= size;
            }
        }
        for handle in &to_drop {
            if let Some(entry) = self.navigation_entries.get_mut(handle) {
                entry.state = None;
            }
        }
        to_drop.extend(self.limit_total_navigation_api_state());

        let entries = &self.navigation_entries;
        let current_origin = self
            .current_navigation_entry_handle(browsing_context_id)
            .and_then(|handle| entries.get(&handle))
            .map(|entry| &entry.origin);
        to_drop
            .iter()
            .filter(|handle| entries.get(handle).map(|entry| &entry.origin) == current_origin)
            .count()
    }

    /// Keep the navigation API state of all session history entries together within
    /// [`MAX_NAVIGATION_API_STATE_SIZE_PER_JOINT_SESSION_HISTORY`], and returns the entries
    /// that lost their state.
    ///
    /// Only the [`MAX_ORIGINS_WITH_NAVIGATION_API_STATE`] origins with the most recent entries
    /// keep state, where those of current entries go first. Whether the entries have state
    /// does not matter for that, so that it cannot be learned from it.
    ///
    /// Then, as long as there is too much, the origin that has the most loses the state of its
    /// oldest entry, where current entries are the last to lose theirs. What an origin has is
    /// only looked at as [`counted_navigation_api_state_size`] has it. So an origin does not
    /// lose state to one that has more by a whole step, and other origins only learn of its
    /// state if it has more than the uncounted part, and then only the number of steps.
    fn limit_total_navigation_api_state(&mut self) -> Vec<NavigationEntryHandle> {
        struct OriginState {
            /// Whether the origin has a current entry, and its most recent entry.
            rank: (bool, NavigationEntryHandle),
            size: usize,
            /// The entries with state, with whether they are current ones and their size.
            entries: Vec<(bool, NavigationEntryHandle, usize)>,
        }

        let state_size =
            |entry: &NavigationApiEntry| entry.state.as_ref().map_or(0, |state| state.len());
        // The usual case. None of the steps below would do anything.
        if self.navigation_entries.len() <= MAX_ORIGINS_WITH_NAVIGATION_API_STATE &&
            self.navigation_entries
                .values()
                .map(state_size)
                .sum::<usize>() <=
                UNCOUNTED_NAVIGATION_API_STATE_SIZE
        {
            return Vec::new();
        }

        let current: FxHashSet<NavigationEntryHandle> =
            self.current_navigation_entries.values().copied().collect();
        let mut dropped = Vec::new();
        let mut by_origin: FxHashMap<&ImmutableOrigin, OriginState> = FxHashMap::default();
        for (&handle, entry) in &self.navigation_entries {
            let size = state_size(entry);
            // The navigation API is disabled for documents with an opaque origin. There can
            // be any number of those origins, so they do not take the place of others.
            if !entry.origin.is_tuple() {
                if size != 0 {
                    dropped.push(handle);
                }
                continue;
            }
            let is_current = current.contains(&handle);
            let origin = by_origin.entry(&entry.origin).or_insert(OriginState {
                rank: (is_current, handle),
                size: 0,
                entries: Vec::new(),
            });
            origin.rank = (origin.rank.0 || is_current, origin.rank.1.max(handle));
            if size != 0 {
                origin.size += size;
                origin.entries.push((is_current, handle, size));
            }
        }

        let mut origins: Vec<OriginState> = by_origin.into_values().collect();
        origins.sort_unstable_by_key(|origin| Reverse(origin.rank));
        let excess = origins.split_off(origins.len().min(MAX_ORIGINS_WITH_NAVIGATION_API_STATE));
        dropped.extend(
            excess
                .iter()
                .flat_map(|origin| origin.entries.iter().map(|&(_, handle, _)| handle)),
        );

        for origin in &mut origins {
            // The entry to take the state of next is the last one.
            origin.entries.sort_unstable_by_key(|&entry| Reverse(entry));
        }
        let mut total: usize = origins
            .iter()
            .map(|origin| counted_navigation_api_state_size(origin.size))
            .sum();
        while total > MAX_NAVIGATION_API_STATE_SIZE_PER_JOINT_SESSION_HISTORY {
            // Of origins that count the same, the last one is taken: that with the oldest
            // entries. The actual sizes must not decide.
            let Some(origin) = origins
                .iter_mut()
                .max_by_key(|origin| counted_navigation_api_state_size(origin.size))
            else {
                break;
            };
            let Some((_, handle, size)) = origin.entries.pop() else {
                break;
            };
            total -= counted_navigation_api_state_size(origin.size);
            origin.size -= size;
            total += counted_navigation_api_state_size(origin.size);
            dropped.push(handle);
        }

        for handle in &dropped {
            if let Some(entry) = self.navigation_entries.get_mut(handle) {
                entry.state = None;
            }
        }
        dropped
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
    }

    /// The session history entries of the document of the old pipeline now have the
    /// document of the new one, which was loaded again for them and has the same origin.
    pub fn repoint_navigation_entries(
        &mut self,
        old_pipeline_id: PipelineId,
        new_pipeline_id: PipelineId,
    ) {
        for entry in self.navigation_entries.values_mut() {
            if entry.pipeline_id == old_pipeline_id {
                entry.pipeline_id = new_pipeline_id;
            }
        }
    }

    /// The document of the current session history entry of the given browsing context was
    /// replaced by the document of `new_pipeline_id`, which does not take over the other
    /// session history entries of the old document: it replaced only one of them, or it
    /// has another origin. Those entries keep the old document, which is to be loaded again
    /// if they are traversed to, as `dead_reloader` says.
    ///
    /// Without this, traversing to them would be taken for a same-document navigation of
    /// the new document, which would be given the URLs of the old one.
    ///
    /// <https://html.spec.whatwg.org/multipage/#finalize-a-cross-document-navigation>
    pub fn detach_replaced_document(
        &mut self,
        browsing_context_id: BrowsingContextId,
        old_reloader: &NeedsToReload,
        dead_reloader: &NeedsToReload,
        new_pipeline_id: PipelineId,
    ) {
        let new_reloader = NeedsToReload::No(new_pipeline_id);
        let dead_reloader_for = |url: &ServoUrl| match dead_reloader {
            NeedsToReload::Yes(pipeline_id, load_data) => {
                let mut load_data = load_data.clone();
                load_data.url = url.clone();
                NeedsToReload::Yes(*pipeline_id, load_data)
            },
            NeedsToReload::No(pipeline_id) => NeedsToReload::No(*pipeline_id),
        };

        // The diff that leads to the current entry from the past. The most recent past diff
        // is at the back of `past`.
        if let Some(diff) = self
            .past
            .iter_mut()
            .rev()
            .find(|diff| diff.browsing_context_id() == browsing_context_id)
        {
            match diff {
                SessionHistoryDiff::BrowsingContext {
                    new_reloader: reloader,
                    ..
                } => {
                    if *reloader == *old_reloader {
                        *reloader = new_reloader.clone();
                    }
                },
                SessionHistoryDiff::Pipeline {
                    pipeline_reloader,
                    old_url,
                    old_entry,
                    new_entry,
                    ..
                } |
                SessionHistoryDiff::Hash {
                    pipeline_reloader,
                    old_url,
                    old_entry,
                    new_entry,
                    ..
                } => {
                    if *pipeline_reloader == *old_reloader {
                        *diff = SessionHistoryDiff::BrowsingContext {
                            browsing_context_id,
                            old_reloader: dead_reloader_for(old_url),
                            new_reloader: new_reloader.clone(),
                            old_entry: *old_entry,
                            new_entry: *new_entry,
                        };
                    }
                },
            }
        }

        // The diff that leads away from the current entry to the future. The nearest future
        // diff is at the back of `future`.
        if let Some(diff) = self
            .future
            .iter_mut()
            .rev()
            .find(|diff| diff.browsing_context_id() == browsing_context_id)
        {
            match diff {
                SessionHistoryDiff::BrowsingContext {
                    old_reloader: reloader,
                    ..
                } => {
                    if *reloader == *old_reloader {
                        *reloader = new_reloader.clone();
                    }
                },
                SessionHistoryDiff::Pipeline {
                    pipeline_reloader,
                    new_url,
                    old_entry,
                    new_entry,
                    ..
                } |
                SessionHistoryDiff::Hash {
                    pipeline_reloader,
                    new_url,
                    old_entry,
                    new_entry,
                    ..
                } => {
                    if *pipeline_reloader == *old_reloader {
                        *diff = SessionHistoryDiff::BrowsingContext {
                            browsing_context_id,
                            old_reloader: new_reloader.clone(),
                            new_reloader: dead_reloader_for(new_url),
                            old_entry: *old_entry,
                            new_entry: *new_entry,
                        };
                    }
                },
            }
        }

        // Every other diff keeps the old document, which is gone.
        self.replace_reloader(old_reloader.clone(), dead_reloader.clone());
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
            Some(SessionHistoryDiff::Hash {
                old_history_state_id,
                old_url,
                ..
            }) => {
                if history_state_id.is_some() {
                    *old_history_state_id = history_state_id;
                }
                *old_url = url;
            },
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
        /// The history state of the entry before this diff. The entry after it, which a
        /// fragment navigation made, has none.
        old_history_state_id: Option<HistoryStateId>,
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
    /// The pipeline whose document this diff takes from one of its session history entries
    /// to another, if that document is alive.
    pub fn same_document_pipeline_id(&self) -> Option<PipelineId> {
        match self {
            SessionHistoryDiff::Pipeline {
                pipeline_reloader: NeedsToReload::No(pipeline_id),
                ..
            } |
            SessionHistoryDiff::Hash {
                pipeline_reloader: NeedsToReload::No(pipeline_id),
                ..
            } => Some(*pipeline_id),
            _ => None,
        }
    }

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
