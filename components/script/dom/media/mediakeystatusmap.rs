/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::{JSContext, NoGC};
use js::conversions::ToJSValConvertible;
use js::jsval::UndefinedValue;
use js::rust::MutableHandleValue;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::MediaKeyStatusMapBinding::{
    MediaKeyStatus, MediaKeyStatusMapMethods,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;

#[dom_struct]
pub(crate) struct MediaKeyStatusMap {
    reflector_: Reflector,
    entries: DomRefCell<Vec<(Vec<u8>, MediaKeyStatus)>>,
}

impl MediaKeyStatusMap {
    fn new_inherited() -> Self {
        Self {
            reflector_: Reflector::new(),
            entries: DomRefCell::new(Vec::new()),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Self> {
        reflect_dom_object(cx, Box::new(Self::new_inherited()), global)
    }

    pub(crate) fn set_status(&self, key_id: Vec<u8>, status: MediaKeyStatus) {
        let mut entries = self.entries.borrow_mut();
        if let Some(existing) = entries.iter_mut().find(|(k, _)| *k == key_id) {
            existing.1 = status;
        } else {
            entries.push((key_id, status));
        }
    }

    pub(crate) fn clear(&self) {
        self.entries.borrow_mut().clear();
    }
}

impl MediaKeyStatusMapMethods<crate::DomTypeHolder> for MediaKeyStatusMap {
    /// <https://w3c.github.io/encrypted-media/#dom-mediakeystatusmap-size>
    fn Size(&self) -> u32 {
        self.entries.borrow().len() as u32
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeystatusmap-has>
    fn Has(&self, no_gc: &NoGC, key_id: ArrayBufferViewOrArrayBuffer) -> bool {
        let needle = get_buffer_source_slice(&key_id, no_gc);
        self.entries.borrow().iter().any(|(k, _)| k.as_slice() == needle)
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeystatusmap-get>
    fn Get(
        &self,
        cx: &mut JSContext,
        key_id: ArrayBufferViewOrArrayBuffer,
        mut retval: MutableHandleValue,
    ) {
        let status = {
            let no_gc = cx.no_gc();
            let needle = get_buffer_source_slice(&key_id, &no_gc);
            self.entries
                .borrow()
                .iter()
                .find(|(k, _)| k.as_slice() == needle)
                .map(|(_, s)| *s)
        };
        match status {
            Some(status) => {
                status.to_jsval(cx, retval);
            },
            None => retval.set(UndefinedValue()),
        }
    }
}
