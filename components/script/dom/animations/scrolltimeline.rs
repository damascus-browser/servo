/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::HandleObject;
use layout_api::{ScrollContainerQueryFlags, ScrollContainerResponse};
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::{Dom, DomRoot};
use style::context::QuirksMode;
use style::values::specified::animation::ScrollAxis as StyleScrollAxis;
use time::Duration;

use crate::dom::animations::progresstimeline::{
    ProgressTimeline, ProgressTimelineGeometryCache, ProgressTimelineMeasurement,
    ProgressTimelineSource,
};
use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::ScrollTimelineBinding::{
    ScrollAxis, ScrollTimelineMethods, ScrollTimelineOptions,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::element::Element;
use crate::dom::node::{Node, NodeTraits, from_untrusted_node_address};
use crate::dom::types::{AnimationTimeline, ViewTimeline, Window};

/// <https://drafts.csswg.org/scroll-animations-1/#scrolltimeline-interface>
#[dom_struct]
pub(crate) struct ScrollTimeline {
    animation_timeline: AnimationTimeline,
    /// <https://drafts.csswg.org/scroll-animations-1/#dom-scrolltimeline-source>
    ///
    /// This is always `None` for a `ViewTimeline`, whose source is the nearest ancestor
    /// scroll container of its subject.
    source: Option<Dom<Element>>,
    /// <https://drafts.csswg.org/scroll-animations-1/#dom-scrolltimeline-axis>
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

    pub(crate) fn style_axis(&self) -> StyleScrollAxis {
        match self.axis {
            ScrollAxis::Block => StyleScrollAxis::Block,
            ScrollAxis::Inline => StyleScrollAxis::Inline,
            ScrollAxis::X => StyleScrollAxis::X,
            ScrollAxis::Y => StyleScrollAxis::Y,
        }
    }

    /// The description of this timeline that is used to evaluate it, or `None` if it has
    /// no source and so is always inactive.
    pub(crate) fn progress_timeline(&self) -> Option<ProgressTimeline> {
        if let Some(view_timeline) = self.downcast::<ViewTimeline>() {
            return view_timeline.progress_timeline();
        }
        // A timeline is evaluated against the layout of the document of its window. A
        // source in another document is not part of that layout, so the timeline is
        // inactive.
        let source = self.source.as_deref()?;
        if source.owner_document() != self.global().as_window().Document() {
            return None;
        }
        Some(ProgressTimeline {
            source: ProgressTimelineSource::for_element(source),
            axis: self.style_axis(),
            view: None,
        })
    }

    /// Measure this timeline against the most recent layout, without forcing one.
    /// Returns `None` if the timeline is inactive.
    pub(crate) fn measure(&self) -> Option<ProgressTimelineMeasurement> {
        self.progress_timeline()?.measure(self.global().as_window())
    }

    /// Like [`Self::measure`], sharing layout queries with the other timelines that are
    /// measured with `cache`.
    pub(crate) fn measure_with_cache(
        &self,
        cache: &mut ProgressTimelineGeometryCache,
    ) -> Option<ProgressTimelineMeasurement> {
        self.progress_timeline()?
            .measure_with_cache(self.global().as_window(), cache)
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
        // > 2. Set the source of timeline to: If the source member of options is present,
        // > the source member of options. Otherwise, the scrollingElement of the Document
        // > associated with the Window that is the current global object.
        let source = match &options.source {
            Some(source) => source.as_ref().map(|source| DomRoot::from_ref(&**source)),
            None => window.Document().GetScrollingElement(cx),
        };
        // > 3. Set the axis property of timeline to the corresponding value from options.
        reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(source.as_deref(), options.axis)),
            window,
            proto,
        )
    }

    /// <https://drafts.csswg.org/scroll-animations-1/#dom-scrolltimeline-source>
    #[expect(unsafe_code)]
    fn GetSource(&self, cx: &mut JSContext) -> Option<DomRoot<Element>> {
        let Some(view_timeline) = self.downcast::<ViewTimeline>() else {
            return self.source.as_deref().map(DomRoot::from_ref);
        };

        // <https://drafts.csswg.org/scroll-animations-1/#dom-viewtimeline-subject>
        // > The source of a view progress timeline is the nearest ancestor scroll
        // > container of its subject.
        //
        // Like other getters that expose layout, this one answers for the current state
        // of the document, which takes a reflow if the layout is out of date.
        let subject = view_timeline.subject()?;
        if !subject.is_connected() {
            return None;
        }
        // The subject can be in another document, whose layout has the answer.
        let window = subject.owner_window();
        match window.scroll_container_query(
            cx,
            Some(subject.upcast::<Node>()),
            ScrollContainerQueryFlags::empty(),
        )? {
            ScrollContainerResponse::Element(address, ..) => {
                // SAFETY: Layout has just handed out this address for a node in the box
                // tree of this document and no script has run in between.
                DomRoot::downcast::<Element>(unsafe { from_untrusted_node_address(address) })
            },
            // The viewport is represented by the element that scrolls it.
            ScrollContainerResponse::Viewport(..) => {
                let document = window.Document();
                if document.quirks_mode() == QuirksMode::Quirks {
                    document.GetBody().map(DomRoot::upcast)
                } else {
                    document.GetDocumentElement()
                }
            },
        }
    }

    /// <https://drafts.csswg.org/scroll-animations-1/#dom-scrolltimeline-axis>
    fn Axis(&self) -> ScrollAxis {
        self.axis
    }
}
