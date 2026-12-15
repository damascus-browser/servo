/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::rc::Rc;

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix};
use js::context::JSContext;
use js::rust::HandleObject;
use stylo_dom::ElementState;

use crate::dom::bindings::codegen::Bindings::ElementBinding::ElementMethods;
use crate::dom::bindings::codegen::Bindings::SVGFEGaussianBlurElementBinding::SVGFEGaussianBlurElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::node::Node;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::svg::svgelement::SVGElement;

#[dom_struct]
pub(crate) struct SVGFEGaussianBlurElement {
    svgelement: SVGElement,
}

impl SVGFEGaussianBlurElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGFEGaussianBlurElement {
        SVGFEGaussianBlurElement {
            svgelement: SVGElement::new_inherited_with_state(
                ElementState::empty(),
                local_name,
                prefix,
                document,
            ),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGFEGaussianBlurElement> {
        Node::reflect_weak_referenceable_node_with_proto(
            cx,
            Rc::new(SVGFEGaussianBlurElement::new_inherited(
                local_name, prefix, document,
            )),
            document,
            proto,
        )
    }
}

impl SVGFEGaussianBlurElementMethods<crate::DomTypeHolder> for SVGFEGaussianBlurElement {
    /// <https://drafts.fxtf.org/filter-effects/#dom-svgfegaussianblurelement-setstddeviation>
    fn SetStdDeviation(
        &self,
        cx: &mut JSContext,
        std_deviation_x: Finite<f32>,
        std_deviation_y: Finite<f32>,
    ) {
        let value = if (*std_deviation_x - *std_deviation_y).abs() < f32::EPSILON {
            format!("{}", *std_deviation_x)
        } else {
            format!("{} {}", *std_deviation_x, *std_deviation_y)
        };
        let _ = self.upcast::<Element>().SetAttribute(
            cx,
            DOMString::from_static("stdDeviation"),
            crate::dom::bindings::codegen::UnionTypes::TrustedHTMLOrTrustedScriptOrTrustedScriptURLOrString::String(
                DOMString::from(value),
            ),
        );
    }
}

impl VirtualMethods for SVGFEGaussianBlurElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGElement>() as &dyn VirtualMethods)
    }
}
