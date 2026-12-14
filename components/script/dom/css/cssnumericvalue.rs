/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::Reflector;

use crate::dom::bindings::codegen::Bindings::CSSNumericValueBinding::CSSNumericValueMethods;
use crate::dom::bindings::str::DOMString;
use crate::dom::cssunitvalue::CSSUnitValue;

/// <https://drafts.css-houdini.org/css-typed-om-1/#numeric-value>
#[dom_struct]
pub(crate) struct CSSNumericValue {
    reflector: Reflector,
}

impl CSSNumericValue {
    pub(crate) fn new_inherited() -> Self {
        Self {
            reflector: Reflector::new(),
        }
    }
}

impl CSSNumericValueMethods<crate::DomTypeHolder> for CSSNumericValue {
    /// <https://drafts.css-houdini.org/css-typed-om-1/#numeric-value-serialization>
    fn Stringifier(&self) -> DOMString {
        match self.downcast::<CSSUnitValue>() {
            Some(unit_value) => DOMString::from(unit_value.serialize()),
            None => DOMString::new(),
        }
    }
}
