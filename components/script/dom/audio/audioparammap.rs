/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::like::Maplike;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::audio::audioparam::AudioParam;
use crate::dom::bindings::codegen::Bindings::AudioParamMapBinding::AudioParamMapMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::window::Window;

/// <https://webaudio.github.io/web-audio-api/#audioparammap>
#[dom_struct]
pub(crate) struct AudioParamMap {
    reflector_: Reflector,
    /// The parameters of an `AudioWorkletNode`, in the order of the parameter
    /// descriptors of its processor. The map is read-only.
    parameters: Vec<(DOMString, Dom<AudioParam>)>,
}

impl AudioParamMap {
    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        parameters: &[(DOMString, DomRoot<AudioParam>)],
    ) -> DomRoot<AudioParamMap> {
        let parameters = parameters
            .iter()
            .map(|(name, parameter)| (name.clone(), Dom::from_ref(&**parameter)))
            .collect();
        reflect_dom_object(
            cx,
            Box::new(AudioParamMap {
                reflector_: Reflector::new(),
                parameters,
            }),
            window,
        )
    }

    fn find(&self, key: &DOMString) -> Option<DomRoot<AudioParam>> {
        self.parameters
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, parameter)| DomRoot::from_ref(&**parameter))
    }
}

impl Maplike for AudioParamMap {
    type Key = DOMString;
    type Value = DomRoot<AudioParam>;

    fn get_index(&self, _cx: &mut JSContext, index: u32) -> Option<(Self::Key, Self::Value)> {
        self.parameters
            .get(index as usize)
            .map(|(name, parameter)| (name.clone(), DomRoot::from_ref(&**parameter)))
    }

    fn get(&self, _cx: &mut JSContext, key: Self::Key) -> Option<Self::Value> {
        self.find(&key)
    }

    fn size(&self, _cx: &mut JSContext) -> u32 {
        self.parameters.len() as u32
    }

    fn has(&self, _cx: &mut JSContext, key: Self::Key) -> bool {
        self.find(&key).is_some()
    }

    // The map is declared as a readonly maplike, so that script has no way to
    // reach the operations which would change it.
    fn set(&self, _cx: &mut JSContext, _key: Self::Key, _value: Self::Value) {}

    fn clear(&self, _cx: &mut JSContext) {}

    fn delete(&self, _cx: &mut JSContext, _key: Self::Key) -> bool {
        false
    }
}

impl AudioParamMapMethods<crate::DomTypeHolder> for AudioParamMap {
    /// <https://webidl.spec.whatwg.org/#es-map-size>
    fn Size(&self) -> u32 {
        self.parameters.len() as u32
    }
}
