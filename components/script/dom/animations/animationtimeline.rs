/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::codegen::GenericUnionTypes::DoubleOrCSSNumericValue;
use script_bindings::inheritance::Castable;
use script_bindings::num::Finite;
use script_bindings::reflector::Reflector;
use time::Duration;

use crate::dom::bindings::codegen::Bindings::AnimationTimelineBinding::AnimationTimelineMethods;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::cssunitvalue::CSSUnitValue;
use crate::dom::scrolltimeline::ScrollTimeline;

/// <https://drafts.csswg.org/web-animations-1/#animationtimeline>
#[dom_struct]
pub(crate) struct AnimationTimeline {
    reflector_: Reflector,
    /// <https://drafts.csswg.org/web-animations-1/#dom-animationtimeline-currenttime>
    ///
    /// The current time of this [`AnimationTimeline`] expressed as a [`time::Duration`] since the
    /// Document's "time origin." Note that this Duration may be negative.
    #[no_trace]
    current_time: Cell<Duration>,
}

impl AnimationTimeline {
    pub(crate) fn new_inherited(current_time: Duration) -> Self {
        Self {
            reflector_: Reflector::new(),
            current_time: Cell::new(current_time),
        }
    }

    pub(crate) fn current_time_in_seconds(&self) -> f64 {
        self.current_time.get().as_seconds_f64()
    }

    pub(crate) fn set_current_time(&self, duration: Duration) {
        self.current_time.set(duration);
    }

    pub(crate) fn advance_specific(&self, by: Duration) {
        self.current_time.set(self.current_time.get() + by);
    }
}

impl AnimationTimelineMethods<crate::DomTypeHolder> for AnimationTimeline {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animationtimeline-currenttime>
    fn GetCurrentTime(
        &self,
        cx: &mut JSContext,
    ) -> Option<DoubleOrCSSNumericValue<crate::DomTypeHolder>> {
        // <https://drafts.csswg.org/scroll-animations-1/#scroll-timeline-progress>
        // > Progress (the current time) for a scroll progress timeline is calculated as:
        // > scroll offset ÷ (scrollable overflow size − scroll container size). [...]
        // > A scroll progress timeline's current time is a percentage.
        //
        // The timeline is evaluated against the most recent layout, without forcing one.
        // An inactive timeline has an unresolved current time.
        if let Some(scroll_timeline) = self.downcast::<ScrollTimeline>() {
            let progress = scroll_timeline.measure()?.progress();
            let percentage = CSSUnitValue::new(cx, &self.global(), progress * 100., "percent");
            return Some(DoubleOrCSSNumericValue::CSSNumericValue(DomRoot::upcast(
                percentage,
            )));
        }
        Finite::new(self.current_time.get().as_seconds_f64() * 1000.0)
            .map(DoubleOrCSSNumericValue::Double)
    }

    /// <https://drafts.csswg.org/web-animations-2/#dom-animationtimeline-duration>
    fn GetDuration(
        &self,
        cx: &mut JSContext,
    ) -> Option<DoubleOrCSSNumericValue<crate::DomTypeHolder>> {
        // > The duration of a progress-based timeline is 100%. A monotonic timeline has
        // > no duration.
        if !self.is::<ScrollTimeline>() {
            return None;
        }
        let percentage = CSSUnitValue::new(cx, &self.global(), 100., "percent");
        Some(DoubleOrCSSNumericValue::CSSNumericValue(DomRoot::upcast(
            percentage,
        )))
    }
}
