/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::ImageTrackListBinding::ImageTrackListMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::webcodecs::imagetrack::ImageTrack;

/// <https://w3c.github.io/webcodecs/#imagetracklist-interface>
#[dom_struct]
pub(crate) struct ImageTrackList {
    reflector_: Reflector,
    /// <https://w3c.github.io/webcodecs/#dom-imagetracklist-ready-promise-slot>
    #[ignore_malloc_size_of = "Promise"]
    ready_promise: TracedPromise,
    /// <https://w3c.github.io/webcodecs/#dom-imagetracklist-track-list-slot>
    track_list: DomRefCell<Vec<Dom<ImageTrack>>>,
    /// <https://w3c.github.io/webcodecs/#dom-imagetracklist-selected-index-slot>
    selected_index: Cell<i32>,
    /// Whether the tracks of the image have been established.
    established: Cell<bool>,
}

impl ImageTrackList {
    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Self> {
        // The promise stays rooted until the list that refers to it has its reflector,
        // which is created by an allocation that can trigger a collection.
        let ready_promise = Promise::new(cx, global);
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                ready_promise: ready_promise.to_traced(),
                track_list: DomRefCell::new(Vec::new()),
                selected_index: Cell::new(-1),
                established: Cell::new(false),
            }),
            global,
        )
    }

    pub(crate) fn selected_index(&self) -> i32 {
        self.selected_index.get()
    }

    /// Whether the [Establish Tracks](https://w3c.github.io/webcodecs/#imagedecoder-establish-tracks)
    /// algorithm has completed.
    pub(crate) fn is_established(&self) -> bool {
        self.established.get()
    }

    /// The final steps of <https://w3c.github.io/webcodecs/#imagedecoder-establish-tracks>.
    pub(crate) fn establish(&self, cx: &mut JSContext, tracks: &[&ImageTrack], selected: i32) {
        // Step 6. Assign newTrackList to the tracks [[track list]] internal slot.
        *self.track_list.borrow_mut() = tracks.iter().map(|track| Dom::from_ref(*track)).collect();
        // Step 7. Assign selectedTrackIndex to [[selected index]].
        self.selected_index.set(selected);
        self.established.set(true);
        // Step 8. Resolve [[ready promise]].
        self.ready_promise.root(cx).resolve_native(cx, &());
    }

    /// The steps of <https://w3c.github.io/webcodecs/#imagedecoder-close-imagedecoder> that
    /// apply to the track list.
    pub(crate) fn close(&self, cx: &mut JSContext, error: Error) {
        // Step 4. If [[ImageTrackList]] is empty, reject [[ready promise]] with exception.
        // Otherwise perform these steps:
        if !self.established.get() {
            let promise = self.ready_promise.root(cx);
            if promise.is_pending() {
                promise.reject_error(cx, error);
            }
            return;
        }
        // Step 4.1. Remove all entries from [[ImageTrackList]].
        self.track_list.borrow_mut().clear();
        // Step 4.2. Assign -1 to [[ImageTrackList]]'s [[selected index]].
        self.selected_index.set(-1);
    }

    /// Steps 5 to 9 of <https://w3c.github.io/webcodecs/#dom-imagetrack-selected>.
    pub(crate) fn update_selection(&self, track: &ImageTrack, selected: bool) {
        let tracks = self.track_list.borrow();
        // Step 6. Let oldSelectedIndex be the value of parentTrackList [[selected index]].
        // Step 7. If oldSelectedIndex is not -1: assign false to the [[selected]] slot of the
        // ImageTrack at position oldSelectedIndex.
        let old_selected_index = self.selected_index.get();
        if old_selected_index >= 0 {
            if let Some(old_selected_track) = tracks.get(old_selected_index as usize) {
                if !std::ptr::eq(&**old_selected_track, track) {
                    old_selected_track.set_selected(false);
                }
            }
        }
        // Step 8. If newValue is true, let selectedIndex be the index of this ImageTrack
        // within parentTrackList's [[track list]]. Otherwise, let selectedIndex be -1.
        let selected_index = if selected {
            tracks
                .iter()
                .position(|candidate| std::ptr::eq(&**candidate, track))
                .map_or(-1, |index| index as i32)
        } else {
            -1
        };
        // Step 9. Assign selectedIndex to parentTrackList [[selected index]].
        self.selected_index.set(selected_index);
    }
}

impl ImageTrackListMethods<crate::DomTypeHolder> for ImageTrackList {
    /// <https://w3c.github.io/webcodecs/#dom-imagetracklist-getter>
    fn IndexedGetter(&self, index: u32) -> Option<DomRoot<ImageTrack>> {
        self.track_list
            .borrow()
            .get(index as usize)
            .map(|track| DomRoot::from_ref(&**track))
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagetracklist-ready>
    fn Ready(&self, cx: &mut JSContext) -> RootedPromise {
        self.ready_promise.root(cx)
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagetracklist-length>
    fn Length(&self) -> u32 {
        self.track_list.borrow().len() as u32
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagetracklist-selectedindex>
    fn SelectedIndex(&self) -> i32 {
        self.selected_index.get()
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagetracklist-selectedtrack>
    fn GetSelectedTrack(&self) -> Option<DomRoot<ImageTrack>> {
        // Step 1. If [[selected index]] is -1, return null.
        let selected_index = usize::try_from(self.selected_index.get()).ok()?;
        // Step 2. Return the ImageTrack from [[track list]] at the position indicated by
        // [[selected index]].
        self.track_list
            .borrow()
            .get(selected_index)
            .map(|track| DomRoot::from_ref(&**track))
    }
}
