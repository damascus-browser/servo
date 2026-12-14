/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::{Dom, DomRoot};
use time::Duration;

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::ElementBinding::ElementMethods;
use crate::dom::bindings::codegen::Bindings::ScrollTimelineBinding::{
    ScrollAxis, ScrollTimelineMethods, ScrollTimelineOptions,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::element::Element;
use crate::dom::types::{AnimationTimeline, Window};

/// <https://drafts.csswg.org/scroll-animations-1/#scrolltimeline-interface>
#[dom_struct]
pub(crate) struct ScrollTimeline {
    animation_timeline: AnimationTimeline,
    source: Option<Dom<Element>>,
    axis: ScrollAxis,
}

impl ScrollTimeline {
    pub(crate) fn new_inherited(source: Option<&Element>, axis: ScrollAxis) -> Self {
        Self {
            animation_timeline: AnimationTimeline::new_inherited(Duration::ZERO),
            source: source.map(Dom::from_ref),
            axis,
        }
    }

    pub(crate) fn effective_source(&self, cx: &mut JSContext) -> Option<DomRoot<Element>> {
        if let Some(ref src) = self.source {
            return Some(DomRoot::from_ref(&**src));
        }
        self.global()
            .as_window()
            .Document()
            .GetScrollingElement(cx)
    }

    pub(crate) fn axis(&self) -> ScrollAxis {
        self.axis
    }

    /// Compute scroll progress in `[0.0, 100.0]` (percentage of scrollable range),
    /// matching W3C Scroll-Driven Animations Level 1.
    pub(crate) fn compute_scroll_progress(&self, cx: &mut JSContext) -> Option<f64> {
        let src = self.effective_source(cx)?;
        let (scroll_pos, scroll_size, client_size) = match self.axis {
            ScrollAxis::Inline | ScrollAxis::X => (
                src.ScrollLeft(cx),
                src.ScrollWidth(cx) as f64,
                src.ClientWidth(cx) as f64,
            ),
            ScrollAxis::Block | ScrollAxis::Y => (
                src.ScrollTop(cx),
                src.ScrollHeight(cx) as f64,
                src.ClientHeight(cx) as f64,
            ),
        };
        let max_scroll = scroll_size - client_size;
        if max_scroll <= 0.0 {
            return Some(0.0);
        }
        Some((scroll_pos / max_scroll).clamp(0.0, 1.0) * 100.0)
    }
}

impl ScrollTimelineMethods<crate::DomTypeHolder> for ScrollTimeline {
    /// <https://drafts.csswg.org/scroll-animations-1/#dom-scrolltimeline-scrolltimeline>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        options: &ScrollTimelineOptions,
    ) -> DomRoot<Self> {
        let source = match &options.source {
            Some(Some(el)) => Some(&**el),
            Some(None) => None,
            None => None,
        };
        reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(source, options.axis)),
            window,
            proto,
        )
    }

    /// <https://drafts.csswg.org/scroll-animations-1/#dom-scrolltimeline-source>
    fn GetSource(&self, cx: &mut JSContext) -> Option<DomRoot<Element>> {
        self.effective_source(cx)
    }

    /// <https://drafts.csswg.org/scroll-animations-1/#dom-scrolltimeline-axis>
    fn Axis(&self) -> ScrollAxis {
        self.axis
    }
}
