/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cssparser::{Parser, Token};
use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::HandleObject;
use script_bindings::codegen::GenericUnionTypes::StringOrCSSNumericValueSequence;
use script_bindings::error::{Error, Fallible};
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::{Dom, DomRoot};
use style::values::computed::{Length, LengthPercentage, Percentage, ViewTimelineInset};
use style::values::generics::length::GenericLengthPercentageOrAuto;

use crate::dom::animations::progresstimeline::{
    ProgressTimeline, ProgressTimelineSource, ViewTimelineSubject,
};
use crate::dom::bindings::codegen::Bindings::ViewTimelineBinding::{
    ViewTimelineMethods, ViewTimelineOptions,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::cssnumericvalue::CSSNumericValue;
use crate::dom::cssunitvalue::CSSUnitValue;
use crate::dom::element::Element;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::types::{ScrollTimeline, Window};

type InsetValue = GenericLengthPercentageOrAuto<LengthPercentage>;

/// <https://drafts.csswg.org/scroll-animations-1/#viewtimeline-interface>
#[dom_struct]
pub(crate) struct ViewTimeline {
    scroll_timeline: ScrollTimeline,
    /// <https://drafts.csswg.org/scroll-animations-1/#dom-viewtimeline-subject>
    subject: Option<Dom<Element>>,
    /// The inset of the view progress visibility range.
    #[ignore_malloc_size_of = "Defined in Stylo"]
    #[no_trace]
    inset: ViewTimelineInset,
}

impl ViewTimeline {
    /// The description of this timeline that is used to evaluate it, or `None` if it has
    /// no subject and so is always inactive.
    /// <https://drafts.csswg.org/scroll-animations-1/#dom-viewtimeline-subject>
    pub(crate) fn subject(&self) -> Option<DomRoot<Element>> {
        self.subject.as_deref().map(DomRoot::from_ref)
    }

    pub(crate) fn progress_timeline(&self) -> Option<ProgressTimeline> {
        // A timeline is evaluated against the layout of the document of its window. A
        // subject in another document is not part of that layout, so the timeline is
        // inactive.
        let subject = self.subject.as_deref()?;
        if subject.owner_document() != self.global().as_window().Document() {
            return None;
        }
        let subject = DomRoot::from_ref(subject.upcast::<Node>());
        Some(ProgressTimeline {
            source: ProgressTimelineSource::NearestAncestor(subject.clone()),
            axis: self.scroll_timeline.style_axis(),
            view: Some(ViewTimelineSubject {
                subject,
                inset: self.inset.clone(),
            }),
        })
    }

    fn offset_as_unit_value(
        &self,
        cx: &mut JSContext,
        offset: Option<f64>,
    ) -> Option<DomRoot<CSSNumericValue>> {
        let offset = offset?;
        Some(DomRoot::upcast(CSSUnitValue::new(
            cx,
            &self.global(),
            offset,
            "px",
        )))
    }
}

/// A length in one of the units that do not depend on any element or on the viewport,
/// in CSS pixels.
fn absolute_length_in_px(value: f32, unit: &str) -> Option<f32> {
    Some(match &*unit.to_ascii_lowercase() {
        "px" => value,
        "cm" => value * 96. / 2.54,
        "mm" => value * 96. / 25.4,
        "q" => value * 96. / 101.6,
        "in" => value * 96.,
        "pt" => value * 96. / 72.,
        "pc" => value * 16.,
        _ => return None,
    })
}

/// Parse the string form of `ViewTimelineOptions.inset`, which has the grammar of the
/// `view-timeline-inset` property: `[ auto | <length-percentage> ]{1,2}`.
///
/// Lengths in font-relative and viewport-relative units are not supported here.
fn parse_inset_string(input: &str) -> Result<ViewTimelineInset, ()> {
    let mut parser = Parser::new(input);
    let mut values = Vec::with_capacity(2);
    while !parser.is_exhausted() {
        if values.len() == 2 {
            return Err(());
        }
        let value = match parser.next().map_err(|_| ())? {
            Token::Ident(ident) if ident.eq_ignore_ascii_case("auto") => InsetValue::Auto,
            Token::Percentage { unit_value, .. } => {
                InsetValue::LengthPercentage(LengthPercentage::new_percent(Percentage(*unit_value)))
            },
            Token::Dimension { value, unit, .. } => {
                InsetValue::LengthPercentage(LengthPercentage::new_length(Length::new(
                    absolute_length_in_px(*value, unit).ok_or(())?,
                )))
            },
            Token::Number { value, .. } if *value == 0. => {
                InsetValue::LengthPercentage(LengthPercentage::new_length(Length::new(0.)))
            },
            _ => return Err(()),
        };
        values.push(value);
    }

    let mut values = values.into_iter();
    let start = values.next().ok_or(())?;
    let end = values.next().unwrap_or_else(|| start.clone());
    Ok(ViewTimelineInset { start, end })
}

/// Convert the sequence form of `ViewTimelineOptions.inset`.
fn inset_from_numeric_values(values: &[DomRoot<CSSNumericValue>]) -> Result<ViewTimelineInset, ()> {
    let convert = |value: &DomRoot<CSSNumericValue>| -> Result<InsetValue, ()> {
        let unit_value = value.downcast::<CSSUnitValue>().ok_or(())?;
        let value = unit_value.value() as f32;
        Ok(InsetValue::LengthPercentage(match unit_value.unit() {
            "percent" => LengthPercentage::new_percent(Percentage(value / 100.)),
            unit => LengthPercentage::new_length(Length::new(
                absolute_length_in_px(value, unit).ok_or(())?,
            )),
        }))
    };
    match values {
        [both] => {
            let both = convert(both)?;
            Ok(ViewTimelineInset {
                start: both.clone(),
                end: both,
            })
        },
        [start, end] => Ok(ViewTimelineInset {
            start: convert(start)?,
            end: convert(end)?,
        }),
        _ => Err(()),
    }
}

impl ViewTimelineMethods<crate::DomTypeHolder> for ViewTimeline {
    /// <https://drafts.csswg.org/scroll-animations-1/#dom-viewtimeline-viewtimeline>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        options: &ViewTimelineOptions,
    ) -> Fallible<DomRoot<Self>> {
        // > 3. If a DOMString value is provided as an inset, parse it as a
        // > <'view-timeline-inset'> value; if a sequence is provided, the first value
        // > represents the start inset and the second value represents the end inset. If
        // > the sequence has only one value, it is duplicated. If it has zero values or
        // > more than two values, or if it contains a CSSKeywordValue whose value is not
        // > "auto", throw a TypeError.
        let inset = match &options.inset {
            StringOrCSSNumericValueSequence::String(string) => parse_inset_string(&string.str()),
            StringOrCSSNumericValueSequence::CSSNumericValueSequence(values) => {
                inset_from_numeric_values(values)
            },
        }
        .map_err(|_| Error::Type(c"Invalid inset for a ViewTimeline".to_owned()))?;

        // > 2. Set the subject and axis properties of timeline to the corresponding values
        // > from options.
        Ok(reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                scroll_timeline: ScrollTimeline::new_inherited(None, options.axis),
                subject: options.subject.as_deref().map(Dom::from_ref),
                inset,
            }),
            window,
            proto,
        ))
    }

    /// <https://drafts.csswg.org/scroll-animations-1/#dom-viewtimeline-subject>
    fn GetSubject(&self) -> Option<DomRoot<Element>> {
        self.subject.as_deref().map(DomRoot::from_ref)
    }

    /// <https://drafts.csswg.org/scroll-animations-1/#dom-viewtimeline-startoffset>
    fn GetStartOffset(&self, cx: &mut JSContext) -> Option<DomRoot<CSSNumericValue>> {
        let offset = self
            .scroll_timeline
            .measure()
            .map(|measurement| measurement.start_offset());
        self.offset_as_unit_value(cx, offset)
    }

    /// <https://drafts.csswg.org/scroll-animations-1/#dom-viewtimeline-endoffset>
    fn GetEndOffset(&self, cx: &mut JSContext) -> Option<DomRoot<CSSNumericValue>> {
        let offset = self
            .scroll_timeline
            .measure()
            .map(|measurement| measurement.end_offset());
        self.offset_as_unit_value(cx, offset)
    }
}
