/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::HandleObject;
use script_bindings::error::{Error, Fallible};
use script_bindings::num::Finite;
use script_bindings::reflector::{reflect_dom_object, reflect_dom_object_with_proto};
use script_bindings::root::DomRoot;
use script_bindings::str::USVString;

use crate::dom::bindings::codegen::Bindings::CSSUnitValueBinding::CSSUnitValueMethods;
use crate::dom::cssnumericvalue::CSSNumericValue;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;

/// The units that a `CSSUnitValue` can be created with, which are the units of
/// <https://drafts.css-houdini.org/css-typed-om-1/#cssnumericvalue-create-a-type>
/// that this engine parses.
const UNITS: &[&str] = &[
    "number", "percent", // <length>
    "em", "rem", "ex", "rex", "cap", "rcap", "ch", "rch", "ic", "ric", "lh", "rlh", "vw", "vh",
    "vi", "vb", "vmin", "vmax", "svw", "svh", "svi", "svb", "svmin", "svmax", "lvw", "lvh", "lvi",
    "lvb", "lvmin", "lvmax", "dvw", "dvh", "dvi", "dvb", "dvmin", "dvmax", "cqw", "cqh", "cqi",
    "cqb", "cqmin", "cqmax", "cm", "mm", "q", "in", "pt", "pc", "px", // <angle>
    "deg", "grad", "rad", "turn", // <time>
    "s", "ms", // <frequency>
    "hz", "khz", // <resolution>
    "dpi", "dpcm", "dppx", // <flex>
    "fr",
];

/// <https://drafts.css-houdini.org/css-typed-om-1/#simple-numeric>
#[dom_struct]
pub(crate) struct CSSUnitValue {
    numeric_value: CSSNumericValue,
    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssunitvalue-value>
    value: Cell<f64>,
    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssunitvalue-unit>
    ///
    /// The unit in its canonical lowercase form.
    unit: String,
}

impl CSSUnitValue {
    fn new_inherited(value: f64, unit: String) -> Self {
        Self {
            numeric_value: CSSNumericValue::new_inherited(),
            value: Cell::new(value),
            unit,
        }
    }

    /// Create a new `CSSUnitValue` with one of the units in [`UNITS`].
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        value: f64,
        unit: &'static str,
    ) -> DomRoot<Self> {
        debug_assert!(UNITS.contains(&unit));
        reflect_dom_object(
            cx,
            Box::new(Self::new_inherited(value, unit.to_owned())),
            global,
        )
    }

    pub(crate) fn value(&self) -> f64 {
        self.value.get()
    }

    pub(crate) fn unit(&self) -> &str {
        &self.unit
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#serialize-a-cssunitvalue>
    pub(crate) fn serialize(&self) -> String {
        let unit = match &*self.unit {
            "number" => "",
            "percent" => "%",
            unit => unit,
        };
        format!("{}{}", self.value.get(), unit)
    }
}

impl CSSUnitValueMethods<crate::DomTypeHolder> for CSSUnitValue {
    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssunitvalue-cssunitvalue>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        value: Finite<f64>,
        unit: USVString,
    ) -> Fallible<DomRoot<Self>> {
        // > 1. If creating a type from unit returns failure, throw a TypeError and abort
        // > this algorithm.
        let unit = unit.0.to_ascii_lowercase();
        if !UNITS.contains(&&*unit) {
            return Err(Error::Type(c"Invalid unit for a CSSUnitValue".to_owned()));
        }
        // > 2. Return a new CSSUnitValue with its value internal slot set to value and its
        // > unit set to unit.
        Ok(reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(*value, unit)),
            window,
            proto,
        ))
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssunitvalue-value>
    fn Value(&self) -> Finite<f64> {
        Finite::wrap(self.value.get())
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssunitvalue-value>
    fn SetValue(&self, value: Finite<f64>) {
        self.value.set(*value);
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssunitvalue-unit>
    fn Unit(&self) -> USVString {
        USVString(self.unit.clone())
    }
}
