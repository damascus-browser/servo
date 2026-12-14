/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::ImageTrackBinding::ImageTrackMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::globalscope::GlobalScope;
use crate::dom::webcodecs::imagedecoder::ImageDecoder;

/// <https://w3c.github.io/webcodecs/#imagetrack-interface>
#[dom_struct]
pub(crate) struct ImageTrack {
    reflector_: Reflector,
    /// <https://w3c.github.io/webcodecs/#dom-imagetrack-imagedecoder-slot>
    decoder: Dom<ImageDecoder>,
    /// <https://w3c.github.io/webcodecs/#dom-imagetrack-animated-slot>
    animated: bool,
    /// <https://w3c.github.io/webcodecs/#dom-imagetrack-frame-count-slot>
    frame_count: u32,
    /// <https://w3c.github.io/webcodecs/#dom-imagetrack-repetition-count-slot>
    repetition_count: f32,
    /// <https://w3c.github.io/webcodecs/#dom-imagetrack-selected-slot>
    selected: Cell<bool>,
}

impl ImageTrack {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        decoder: &ImageDecoder,
        animated: bool,
        frame_count: u32,
        repetition_count: f32,
        selected: bool,
    ) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                decoder: Dom::from_ref(decoder),
                animated,
                frame_count,
                repetition_count,
                selected: Cell::new(selected),
            }),
            global,
        )
    }

    pub(crate) fn set_selected(&self, selected: bool) {
        self.selected.set(selected);
    }
}

impl ImageTrackMethods<crate::DomTypeHolder> for ImageTrack {
    /// <https://w3c.github.io/webcodecs/#dom-imagetrack-animated>
    fn Animated(&self) -> bool {
        self.animated
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagetrack-framecount>
    fn FrameCount(&self) -> u32 {
        self.frame_count
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagetrack-repetitioncount>
    fn RepetitionCount(&self) -> f32 {
        self.repetition_count
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagetrack-selected>
    fn Selected(&self) -> bool {
        self.selected.get()
    }

    /// <https://w3c.github.io/webcodecs/#dom-imagetrack-selected>
    fn SetSelected(&self, cx: &mut JSContext, new_value: bool) {
        // Step 1. If [[ImageDecoder]]'s [[closed]] slot is true, abort these steps.
        if self.decoder.is_closed() {
            return;
        }
        // Step 2. Let newValue be the given value.
        // Step 3. If newValue equals [[selected]], abort these steps.
        if new_value == self.selected.get() {
            return;
        }
        // Step 4. Assign newValue to [[selected]].
        self.selected.set(new_value);
        // Steps 5 to 9. Update the selected index of the parent ImageTrackList.
        self.decoder.tracks().update_selection(self, new_value);
        // Step 10. Run the Reset ImageDecoder algorithm on [[ImageDecoder]].
        self.decoder.reset_decoder(cx);
        // Steps 11 and 12. The decoder reads the selected index of its track list whenever it
        // decodes, so there is no internal selected track index to update.
    }
}
