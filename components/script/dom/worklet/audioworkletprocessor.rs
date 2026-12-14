/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto};

use crate::dom::audioworkletglobalscope::AudioWorkletGlobalScope;
use crate::dom::bindings::codegen::Bindings::AudioWorkletProcessorBinding::AudioWorkletProcessorMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::messageport::MessagePort;

/// <https://webaudio.github.io/web-audio-api/#AudioWorkletProcessor>
#[dom_struct]
pub(crate) struct AudioWorkletProcessor {
    reflector_: Reflector,
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletprocessor-port>
    port: Dom<MessagePort>,
}

impl AudioWorkletProcessor {
    fn new_inherited(port: &MessagePort) -> AudioWorkletProcessor {
        AudioWorkletProcessor {
            reflector_: Reflector::new(),
            port: Dom::from_ref(port),
        }
    }
}

impl AudioWorkletProcessorMethods<crate::DomTypeHolder> for AudioWorkletProcessor {
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletprocessor-audioworkletprocessor>
    fn Constructor(
        cx: &mut JSContext,
        global: &AudioWorkletGlobalScope,
        proto: Option<HandleObject>,
    ) -> Fallible<DomRoot<AudioWorkletProcessor>> {
        // Step 1. Let nodeReference be the result of looking up the node reference
        // of the pending processor construction data of the current
        // AudioWorkletGlobalScope. If the slot is empty, throw a TypeError.
        // Step 3. Let deserializedPort be the result of looking up the transferred
        // port from the pending processor construction data.
        // Step 5. Clear the pending processor construction data slot.
        let port = global.take_pending_processor_port().ok_or_else(|| {
            Error::Type(
                c"An AudioWorkletProcessor can only be constructed for an AudioWorkletNode"
                    .to_owned(),
            )
        })?;

        // Step 2. Let processor be the this value.
        // Step 4. Set processor's port to deserializedPort.
        Ok(reflect_dom_object_with_proto(
            cx,
            Box::new(AudioWorkletProcessor::new_inherited(&port)),
            global,
            proto,
        ))
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletprocessor-port>
    fn Port(&self) -> DomRoot<MessagePort> {
        DomRoot::from_ref(&*self.port)
    }
}
