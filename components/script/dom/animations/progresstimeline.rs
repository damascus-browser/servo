/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Evaluation of scroll progress timelines and view progress timelines, which is shared
//! by CSS animations that have an `animation-timeline` and by the `ScrollTimeline` and
//! `ViewTimeline` interfaces.
//!
//! <https://drafts.csswg.org/scroll-animations-1/>
//!
//! Timelines are evaluated against the geometry of the most recent layout and never
//! force one. They are sampled once per rendering update, see
//! `AnimationManager::sample_progress_timelines`.

use js::context::NoGC;
use layout_api::{ScrollContainerQueryFlags, ScrollContainerResponse, ScrollTimelineGeometry};
use rustc_hash::FxHashMap;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;
use style::animation::ProgressTimelineSample;
use style::context::QuirksMode;
use style::dom::OpaqueNode;
use style::values::computed::{
    AnimationRangeEnd, AnimationRangeStart, AnimationTimeline, Length, LengthPercentage,
    ViewTimelineInset,
};
use style::values::generics::length::GenericLengthPercentageOrAuto;
use style::values::specified::animation::{ScrollAxis, Scroller, TimelineRangeName};

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::element::Element;
use crate::dom::node::{Node, NodeTraits, from_untrusted_node_address};
use crate::dom::window::Window;

/// The scroll container whose scroll position drives a progress timeline.
#[derive(Clone)]
pub(crate) enum ProgressTimelineSource {
    /// The viewport of the document.
    Viewport,
    /// A specific element, which only produces an active timeline while it is a scroll
    /// container.
    Element(DomRoot<Element>),
    /// The nearest ancestor scroll container of a node, as of the most recent layout.
    NearestAncestor(DomRoot<Node>),
    /// The nearest scroll container of a node, considering the node itself. This is used
    /// for pseudo-elements, whose nearest ancestor may be their originating element.
    NearestInclusiveAncestor(DomRoot<Node>),
}

impl ProgressTimelineSource {
    /// The source for a scroll progress timeline that names a specific element. The
    /// overflow of the root element (and of the `<body>` in quirks mode) propagates to the
    /// viewport, so the viewport is the scroll container in those cases.
    pub(crate) fn for_element(element: &Element) -> Self {
        let document = element.owner_document();
        let is_viewport_scrolling_element = if document.quirks_mode() == QuirksMode::Quirks {
            document
                .GetBody()
                .is_some_and(|body| body.upcast::<Element>() == element)
        } else {
            element.is_document_element()
        };
        if is_viewport_scrolling_element {
            return ProgressTimelineSource::Viewport;
        }
        ProgressTimelineSource::Element(DomRoot::from_ref(element))
    }
}

/// The subject of a view progress timeline.
#[derive(Clone)]
pub(crate) struct ViewTimelineSubject {
    /// The node whose principal box is tracked.
    pub(crate) subject: DomRoot<Node>,
    /// The adjustment of the view progress visibility range.
    pub(crate) inset: ViewTimelineInset,
}

/// The geometry that layout reported for the sources and subjects of the timelines that
/// were measured so far in one sampling pass, in which neither the layout nor the scroll
/// offsets change. Many animations on the same scroller then cost one layout query.
#[derive(Default)]
pub(crate) struct ProgressTimelineGeometryCache {
    geometries: FxHashMap<ProgressTimelineGeometryKey, Option<ScrollTimelineGeometry>>,
}

/// The source, which is `None` for the viewport, and the subject of a timeline.
type ProgressTimelineGeometryKey = (Option<OpaqueNode>, Option<OpaqueNode>);

/// A scroll or view progress timeline with its source and subject resolved to nodes.
#[derive(Clone)]
pub(crate) struct ProgressTimeline {
    pub(crate) source: ProgressTimelineSource,
    pub(crate) axis: ScrollAxis,
    /// The subject, if this is a view progress timeline.
    pub(crate) view: Option<ViewTimelineSubject>,
}

impl ProgressTimeline {
    /// Find the timeline that a computed `animation-timeline` value refers to for an
    /// animation on the given node. Returns `None` if the value does not refer to any
    /// timeline, in which case the animation is not associated with a timeline.
    ///
    /// This only reads computed styles and never forces a layout.
    pub(crate) fn for_css_animation(
        no_gc: &NoGC,
        node: &Node,
        is_pseudo_element: bool,
        timeline: &AnimationTimeline,
    ) -> Option<Self> {
        match timeline {
            AnimationTimeline::Auto => None,
            // <https://drafts.csswg.org/scroll-animations-1/#scroll-notation>
            AnimationTimeline::Scroll(scroll) => {
                let source = match scroll.scroller {
                    Scroller::Root => ProgressTimelineSource::Viewport,
                    Scroller::Nearest if is_pseudo_element => {
                        ProgressTimelineSource::NearestInclusiveAncestor(DomRoot::from_ref(node))
                    },
                    Scroller::Nearest => {
                        ProgressTimelineSource::NearestAncestor(DomRoot::from_ref(node))
                    },
                    Scroller::SelfElement => {
                        ProgressTimelineSource::for_element(node.downcast::<Element>()?)
                    },
                };
                Some(Self {
                    source,
                    axis: scroll.axis,
                    view: None,
                })
            },
            // <https://drafts.csswg.org/scroll-animations-1/#view-notation>
            AnimationTimeline::View(view) => Some(Self {
                source: ProgressTimelineSource::NearestAncestor(DomRoot::from_ref(node)),
                axis: view.axis,
                view: Some(ViewTimelineSubject {
                    subject: DomRoot::from_ref(node),
                    inset: view.inset.clone(),
                }),
            }),
            // <https://drafts.csswg.org/scroll-animations-1/#timeline-scoping>
            //
            // > A named scroll progress timeline or view progress timeline is referenceable
            // > by: the name-declaring element itself [and] that element's descendants.
            // > If multiple elements have declared the same timeline name, the matching
            // > timeline is the one declared on the nearest element in tree order. In case
            // > of a name conflict on the same element, [...] scroll progress timelines take
            // > precedence over view progress timelines.
            AnimationTimeline::Timeline(name) => {
                if name.value.is_none() {
                    return None;
                }
                for ancestor in node.inclusive_ancestors_in_flat_tree_unrooted(no_gc) {
                    let Some(element) = ancestor.downcast::<Element>() else {
                        continue;
                    };
                    let Some(style) = element.style_without_reflow() else {
                        continue;
                    };
                    let ui = style.get_ui();
                    // Unlike other list-valued properties, a name beyond the end of the
                    // axis list repeats the list of axes.
                    for (index, declared_name) in ui.scroll_timeline_name_iter().enumerate() {
                        if declared_name.value == name.value {
                            return Some(Self {
                                source: ProgressTimelineSource::for_element(element),
                                axis: ui.scroll_timeline_axis_mod(index),
                                view: None,
                            });
                        }
                    }
                    for (index, declared_name) in ui.view_timeline_name_iter().enumerate() {
                        if declared_name.value == name.value {
                            let subject = DomRoot::from_ref(element.upcast::<Node>());
                            return Some(Self {
                                source: ProgressTimelineSource::NearestAncestor(subject.clone()),
                                axis: ui.view_timeline_axis_mod(index),
                                view: Some(ViewTimelineSubject {
                                    subject,
                                    inset: ui.view_timeline_inset_mod(index),
                                }),
                            });
                        }
                    }
                }
                None
            },
        }
    }

    /// The scroll container of this timeline as of the most recent layout: `Some(None)`
    /// for the viewport, `Some(Some(element))` for an element and `None` if the timeline
    /// has no source.
    ///
    /// Finding the nearest ancestor scroll container is a single query against the box
    /// tree of the most recent layout, which follows the containing block chain. It does
    /// not lay anything out.
    #[expect(unsafe_code)]
    pub(crate) fn source_node(&self, window: &Window) -> Option<Option<DomRoot<Node>>> {
        let (node, flags) = match &self.source {
            ProgressTimelineSource::Viewport => return Some(None),
            ProgressTimelineSource::Element(element) => {
                return Some(Some(DomRoot::from_ref(element.upcast::<Node>())));
            },
            ProgressTimelineSource::NearestAncestor(node) => {
                (node, ScrollContainerQueryFlags::empty())
            },
            ProgressTimelineSource::NearestInclusiveAncestor(node) => {
                (node, ScrollContainerQueryFlags::Inclusive)
            },
        };
        if !node.is_connected() {
            return None;
        }
        match window
            .layout()
            .query_scroll_container(Some(node.to_trusted_node_address()), flags)?
        {
            ScrollContainerResponse::Viewport(..) => Some(None),
            ScrollContainerResponse::Element(address, ..) => {
                // SAFETY: Layout has just handed out this address for a node in the box
                // tree of this document and no script has run in between.
                Some(Some(unsafe { from_untrusted_node_address(address) }))
            },
        }
    }

    /// Measure this timeline against the most recent layout. Returns `None` if the
    /// timeline is inactive.
    pub(crate) fn measure(&self, window: &Window) -> Option<ProgressTimelineMeasurement> {
        self.measure_with_cache(window, &mut ProgressTimelineGeometryCache::default())
    }

    /// Like [`Self::measure`], sharing the geometry that layout reports with the other
    /// timelines of the same source and subject that are measured with `cache`.
    pub(crate) fn measure_with_cache(
        &self,
        window: &Window,
        cache: &mut ProgressTimelineGeometryCache,
    ) -> Option<ProgressTimelineMeasurement> {
        let source = self.source_node(window)?;
        if source.as_ref().is_some_and(|source| !source.is_connected()) {
            return None;
        }
        if self
            .view
            .as_ref()
            .is_some_and(|view| !view.subject.is_connected())
        {
            return None;
        }

        let subject = self.view.as_ref().map(|view| &view.subject);
        let cache_key = (
            source.as_ref().map(|source| source.to_opaque()),
            subject.map(|subject| subject.to_opaque()),
        );
        let geometry = (*cache.geometries.entry(cache_key).or_insert_with(|| {
            window.layout().query_scroll_timeline_geometry(
                source
                    .as_ref()
                    .map(|source| source.to_trusted_node_address()),
                subject.map(|subject| subject.to_trusted_node_address()),
            )
        }))?;
        ProgressTimelineMeasurement::new(
            &geometry,
            self.axis,
            self.view.as_ref().map(|view| &view.inset),
        )
    }
}

/// The geometry of the subject of a view progress timeline along the axis of the
/// timeline, in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ViewTimelineMeasurement {
    /// The distance from the start edge of the scrollable area to the start edge of the
    /// border box of the subject.
    subject_start: f64,
    /// The size of the border box of the subject.
    subject_size: f64,
    /// The size of the scrollport.
    scrollport_size: f64,
    /// The inset of the view progress visibility range at the start of the scrollport.
    inset_start: f64,
    /// The inset of the view progress visibility range at the end of the scrollport.
    inset_end: f64,
}

impl ViewTimelineMeasurement {
    /// The scroll offset at which the given position is at the end edge of the view
    /// progress visibility range.
    fn offset_aligning_with_end(&self, position: f64) -> f64 {
        position - self.scrollport_size + self.inset_end
    }

    /// The scroll offset at which the given position is at the start edge of the view
    /// progress visibility range.
    fn offset_aligning_with_start(&self, position: f64) -> f64 {
        position - self.inset_start
    }

    /// The scroll offsets of the start and end of a named view progress timeline range.
    ///
    /// <https://drafts.csswg.org/scroll-animations-1/#view-timelines-ranges>
    fn named_range(&self, name: TimelineRangeName) -> Option<(f64, f64)> {
        let subject_end = self.subject_start + self.subject_size;
        // > cover: Represents the full range of the view progress timeline: 0% progress
        // > represents the latest position at which the start border edge of the element's
        // > principal box coincides with the end edge of its view progress visibility
        // > range. 100% progress represents the earliest position at which the end border
        // > edge of the element's principal box coincides with the start edge of its view
        // > progress visibility range.
        let cover = (
            self.offset_aligning_with_end(self.subject_start),
            self.offset_aligning_with_start(subject_end),
        );
        // > contain: Represents the range during which the principal box is either fully
        // > contained by, or fully covers, its view progress visibility range within the
        // > scrollport. 0% progress represents the earliest position at which either: the
        // > start border edge of the element's principal box coincides with the start edge
        // > of its view progress visibility range [or] the end border edge of the element's
        // > principal box coincides with the end edge of its view progress visibility range.
        let contain_candidates = (
            self.offset_aligning_with_end(subject_end),
            self.offset_aligning_with_start(self.subject_start),
        );
        let contain = (
            contain_candidates.0.min(contain_candidates.1),
            contain_candidates.0.max(contain_candidates.1),
        );
        Some(match name {
            TimelineRangeName::Cover => cover,
            TimelineRangeName::Contain => contain,
            // > entry: 0% is equivalent to 0% of the cover range. 100% is equivalent to 0%
            // > of the contain range.
            TimelineRangeName::Entry => (cover.0, contain.0),
            // > exit: 0% is equivalent to 100% of the contain range. 100% is equivalent to
            // > 100% of the cover range.
            TimelineRangeName::Exit => (contain.1, cover.1),
            // > entry-crossing: 0% progress represents the latest position at which the
            // > start border edge of the element's principal box coincides with the end
            // > edge of its view progress visibility range. 100% progress represents the
            // > earliest position at which the end border edge of the element's principal
            // > box coincides with the end edge of its view progress visibility range.
            TimelineRangeName::EntryCrossing => {
                (cover.0, self.offset_aligning_with_end(subject_end))
            },
            // > exit-crossing: 0% progress represents the latest position at which the
            // > start border edge of the element's principal box coincides with the start
            // > edge of its view progress visibility range. 100% progress represents the
            // > earliest position at which the end border edge of the element's principal
            // > box coincides with the start edge of its view progress visibility range.
            TimelineRangeName::ExitCrossing => {
                (self.offset_aligning_with_start(self.subject_start), cover.1)
            },
            TimelineRangeName::Normal | TimelineRangeName::None | TimelineRangeName::Scroll => {
                return None;
            },
        })
    }
}

/// A snapshot of an active progress timeline along its axis. All offsets are scroll
/// offsets in CSS pixels that grow in the direction of the scrollable overflow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ProgressTimelineMeasurement {
    /// The current scroll offset of the source.
    scroll_offset: f64,
    /// The largest scroll offset that the source can be scrolled to.
    scroll_range: f64,
    /// The scroll offset of 0% progress of the timeline.
    start_offset: f64,
    /// The scroll offset of 100% progress of the timeline.
    end_offset: f64,
    /// The geometry of the subject, if this is a view progress timeline.
    view: Option<ViewTimelineMeasurement>,
}

impl ProgressTimelineMeasurement {
    fn new(
        geometry: &ScrollTimelineGeometry,
        axis: ScrollAxis,
        inset: Option<&ViewTimelineInset>,
    ) -> Option<Self> {
        // Map the axis of the timeline to a physical one using the writing mode of the
        // source, and work out whether scroll offsets grow in the negative direction.
        let writing_mode = geometry.writing_mode;
        let is_horizontal = match axis {
            ScrollAxis::X => true,
            ScrollAxis::Y => false,
            ScrollAxis::Block => writing_mode.is_vertical(),
            ScrollAxis::Inline => !writing_mode.is_vertical(),
        };
        let is_reversed = match (is_horizontal, writing_mode.is_vertical()) {
            (true, false) => !writing_mode.is_bidi_ltr(),
            (true, true) => !writing_mode.is_vertical_lr(),
            (false, false) => false,
            (false, true) => !writing_mode.is_inline_tb(),
        };

        let (raw_scroll_offset, scroll_range, scrollport_size) = if is_horizontal {
            (
                geometry.scroll_offset.x,
                geometry.scroll_range.width,
                geometry.scrollport_size.width,
            )
        } else {
            (
                geometry.scroll_offset.y,
                geometry.scroll_range.height,
                geometry.scrollport_size.height,
            )
        };
        let scroll_range = f64::from(scroll_range.max(0.));
        // The scroll offset comes from the scroll tree and the scroll range from the
        // fragment tree, which can be one frame apart and which round differently. An
        // offset outside of the range would put an animation that covers the whole
        // timeline into its before or after phase at the limits of the scroller.
        let scroll_offset = f64::from(raw_scroll_offset.abs()).clamp(0., scroll_range);
        let scrollport_size = f64::from(scrollport_size);

        let Some(inset) = inset else {
            // <https://drafts.csswg.org/scroll-animations-1/#scroll-timeline-progress>
            // > If the 0% position and 100% position coincide (i.e. the denominator in the
            // > current time formula is zero), the timeline is inactive.
            if scroll_range <= 0. {
                return None;
            }
            return Some(Self {
                scroll_offset,
                scroll_range,
                start_offset: 0.,
                end_offset: scroll_range,
                view: None,
            });
        };

        // > If the subject of a view progress timeline is an element whose principal box
        // > does not exist, [...] the timeline is inactive.
        let subject_rect = geometry.subject_rect?;
        let (subject_origin, subject_size) = if is_horizontal {
            (subject_rect.origin.x, subject_rect.size.width)
        } else {
            (subject_rect.origin.y, subject_rect.size.height)
        };
        let subject_size = f64::from(subject_size);
        let subject_start = if is_reversed {
            scrollport_size - (f64::from(subject_origin) + subject_size)
        } else {
            f64::from(subject_origin)
        };

        // <https://drafts.csswg.org/scroll-animations-1/#view-timeline-inset>
        // > Percentages are relative to the corresponding dimension of the relevant
        // > scrollport.
        //
        // TODO: `auto` should use the value of `scroll-padding`, which is not supported
        // yet and so is always zero.
        let resolve_inset = |inset: &GenericLengthPercentageOrAuto<LengthPercentage>| match inset {
            GenericLengthPercentageOrAuto::Auto => 0.,
            GenericLengthPercentageOrAuto::LengthPercentage(length_percentage) => f64::from(
                length_percentage
                    .resolve(Length::new(scrollport_size as f32))
                    .px(),
            ),
        };
        let view = ViewTimelineMeasurement {
            subject_start,
            subject_size,
            scrollport_size,
            inset_start: resolve_inset(&inset.start),
            inset_end: resolve_inset(&inset.end),
        };
        let (start_offset, end_offset) = view.named_range(TimelineRangeName::Cover)?;
        if end_offset <= start_offset {
            return None;
        }
        Some(Self {
            scroll_offset,
            scroll_range,
            start_offset,
            end_offset,
            view: Some(view),
        })
    }

    /// The progress of the timeline, where `0.0` is its start and `1.0` is its end. This
    /// is outside of that interval when a view progress timeline's subject is not in
    /// view.
    pub(crate) fn progress(&self) -> f64 {
        (self.scroll_offset - self.start_offset) / (self.end_offset - self.start_offset)
    }

    /// The scroll offset of the start of a view progress timeline.
    pub(crate) fn start_offset(&self) -> f64 {
        self.start_offset
    }

    /// The scroll offset of the end of a view progress timeline.
    pub(crate) fn end_offset(&self) -> f64 {
        self.end_offset
    }

    /// The scroll offset that one end of an animation attachment range resolves to.
    ///
    /// <https://drafts.csswg.org/scroll-animations-1/#animation-range>
    fn range_offset(
        &self,
        name: TimelineRangeName,
        length_percentage: &LengthPercentage,
        default_progress: f64,
    ) -> f64 {
        let (range_start, range_end) = match name {
            // > normal: The start of the animation's attachment range is the start of its
            // > associated timeline; the start of the animation's active interval is
            // > determined as normal.
            TimelineRangeName::Normal => {
                return self.start_offset +
                    default_progress * (self.end_offset - self.start_offset);
            },
            // > <length-percentage>: The animation attachment range starts at the specified
            // > point on the timeline measuring from the start of the timeline.
            TimelineRangeName::None => (self.start_offset, self.end_offset),
            // > scroll: Represents the full range of the scroll container on which the
            // > view progress timeline is defined.
            TimelineRangeName::Scroll => (0., self.scroll_range),
            // > <timeline-range-name> <length-percentage>?: The animation attachment range
            // > starts at the specified point on the timeline measuring from the start of
            // > the specified named timeline range.
            //
            // > If the timeline does not have that named timeline range, [the value is
            // > ignored and the range is that of `normal`].
            _ => match self.view.and_then(|view| view.named_range(name)) {
                Some(range) => range,
                None => {
                    return self.start_offset +
                        default_progress * (self.end_offset - self.start_offset);
                },
            },
        };
        let range_length = range_end - range_start;
        range_start +
            f64::from(
                length_percentage
                    .resolve(Length::new(range_length as f32))
                    .px(),
            )
    }

    /// Sample this timeline for an animation with the given attachment range.
    pub(crate) fn sample(
        &self,
        range_start: &AnimationRangeStart,
        range_end: &AnimationRangeEnd,
    ) -> ProgressTimelineSample {
        let attachment_start = self.range_offset(range_start.0.name, &range_start.0.lp, 0.);
        let attachment_end = self.range_offset(range_end.0.name, &range_end.0.lp, 1.);
        let attachment_length = attachment_end - attachment_start;
        let progress = if attachment_length > 0. {
            (self.scroll_offset - attachment_start) / attachment_length
        } else if self.scroll_offset < attachment_start {
            // An empty attachment range has no interior: the animation is either
            // entirely before it or entirely after it.
            -1.
        } else {
            2.
        };

        ProgressTimelineSample::Active {
            progress,
            // <https://drafts.csswg.org/web-animations-2/#at-progress-timeline-boundary>
            // The boundaries are the 0% and 100% positions of the timeline itself: the
            // limits of the scroll range for a scroll progress timeline and the ends of
            // the cover range for a view progress timeline. Scroll offsets are not always
            // whole numbers, so allow for a small error.
            at_boundary: self.scroll_offset <= self.start_offset + 0.01 ||
                self.scroll_offset >= self.end_offset - 0.01,
        }
    }
}
