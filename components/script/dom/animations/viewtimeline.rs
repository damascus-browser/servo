/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::HandleObject;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::{Dom, DomRoot};

use crate::dom::bindings::codegen::Bindings::DOMRectBinding::DOMRectMethods;
use crate::dom::bindings::codegen::Bindings::ElementBinding::ElementMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::ScrollTimelineBinding::ScrollAxis;
use crate::dom::bindings::codegen::Bindings::ViewTimelineBinding::{
    ViewTimelineMethods, ViewTimelineOptions,
};
use crate::dom::element::Element;
use crate::dom::node::Node;
use crate::dom::types::{ScrollTimeline, Window};
use crate::dom::bindings::inheritance::Castable;

/// <https://drafts.csswg.org/scroll-animations-1/#viewtimeline-interface>
#[dom_struct]
pub(crate) struct ViewTimeline {
    scroll_timeline: ScrollTimeline,
    subject: Option<Dom<Element>>,
}

impl ViewTimeline {
    fn find_scroll_container(cx: &mut JSContext, subject: &Element) -> Option<DomRoot<Element>> {
        let mut cur = subject.upcast::<Node>().GetParentElement();
        while let Some(el) = cur {
            if el.ScrollHeight(cx) > el.ClientHeight(cx) || el.ScrollWidth(cx) > el.ClientWidth(cx) {
                return Some(el);
            }
            cur = el.upcast::<Node>().GetParentElement();
        }
        None
    }

    fn offsets(&self, cx: &mut JSContext) -> (f64, f64) {
        let Some(ref subject) = self.subject else {
            return (0.0, 0.0);
        };
        let Some(source) = self.scroll_timeline.effective_source(cx) else {
            return (0.0, 0.0);
        };
        let s_rect = subject.GetBoundingClientRect(cx);
        let c_rect = source.GetBoundingClientRect(cx);
        match self.scroll_timeline.axis() {
            ScrollAxis::Inline | ScrollAxis::X => {
                let rel_start = s_rect.X() - c_rect.X() + source.ScrollLeft(cx);
                let start = (rel_start - source.ClientWidth(cx) as f64).max(0.0);
                let end = (rel_start + s_rect.Width()).max(start);
                (start, end)
            },
            ScrollAxis::Block | ScrollAxis::Y => {
                let rel_start = s_rect.Y() - c_rect.Y() + source.ScrollTop(cx);
                let start = (rel_start - source.ClientHeight(cx) as f64).max(0.0);
                let end = (rel_start + s_rect.Height()).max(start);
                (start, end)
            },
        }
    }

    pub(crate) fn compute_view_progress(&self, cx: &mut JSContext) -> Option<f64> {
        let source = self.scroll_timeline.effective_source(cx)?;
        let (start, end) = self.offsets(cx);
        let span = end - start;
        if span <= 0.0 {
            return Some(0.0);
        }
        let scroll_pos = match self.scroll_timeline.axis() {
            ScrollAxis::Inline | ScrollAxis::X => source.ScrollLeft(cx),
            ScrollAxis::Block | ScrollAxis::Y => source.ScrollTop(cx),
        };
        Some(((scroll_pos - start) / span).clamp(0.0, 1.0) * 100.0)
    }
}

impl ViewTimelineMethods<crate::DomTypeHolder> for ViewTimeline {
    /// <https://drafts.csswg.org/scroll-animations-1/#dom-viewtimeline-viewtimeline>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        options: &ViewTimelineOptions,
    ) -> DomRoot<Self> {
        let subject = options.subject.as_deref();
        let source = subject.and_then(|s| Self::find_scroll_container(cx, s));
        reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                scroll_timeline: ScrollTimeline::new_inherited(source.as_deref(), options.axis),
                subject: subject.map(Dom::from_ref),
            }),
            window,
            proto,
        )
    }

    /// <https://drafts.csswg.org/scroll-animations-1/#dom-viewtimeline-subject>
    fn GetSubject(&self) -> Option<DomRoot<Element>> {
        self.subject.as_ref().map(|s| DomRoot::from_ref(&**s))
    }

    /// <https://drafts.csswg.org/scroll-animations-1/#dom-viewtimeline-startoffset>
    fn StartOffset(&self, cx: &mut JSContext) -> Finite<f64> {
        Finite::wrap(self.offsets(cx).0)
    }

    /// <https://drafts.csswg.org/scroll-animations-1/#dom-viewtimeline-endoffset>
    fn EndOffset(&self, cx: &mut JSContext) -> Finite<f64> {
        Finite::wrap(self.offsets(cx).1)
    }
}
