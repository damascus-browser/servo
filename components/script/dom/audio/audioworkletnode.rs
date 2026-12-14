/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::ToJSValConvertible;
use js::jsval::UndefinedValue;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_weak_referenceable_dom_object_with_proto;
use script_bindings::weakref::WeakRef;
use servo_media::audio::audio_node::{AudioNodeInit, AudioNodeType};
use servo_media::audio::graph::NodeId;
use servo_media::audio::param::{ParamRate, ParamType};
use servo_media::audio::worklet_node::AudioWorkletNodeOptions as ServoMediaAudioWorkletNodeOptions;
use stylo_atoms::Atom;

use crate::dom::audio::audionode::{AudioNode, AudioNodeOptionsHelper, UnwrappedAudioNodeOptions};
use crate::dom::audio::audioparam::AudioParam;
use crate::dom::audio::audioparammap::AudioParamMap;
use crate::dom::audio::baseaudiocontext::BaseAudioContext;
use crate::dom::audioworkletglobalscope::{
    AudioWorkletProcessorConstructionData, AudioWorkletProcessorId,
};
use crate::dom::bindings::codegen::Bindings::AudioNodeBinding::{
    ChannelCountMode, ChannelInterpretation,
};
use crate::dom::bindings::codegen::Bindings::AudioParamBinding::{
    AudioParamMethods, AutomationRate,
};
use crate::dom::bindings::codegen::Bindings::AudioWorkletNodeBinding::{
    AudioWorkletNodeMethods, AudioWorkletNodeOptions,
};
use crate::dom::bindings::codegen::Bindings::BaseAudioContextBinding::BaseAudioContextMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::structuredclone;
use crate::dom::bindings::transferable::Transferable;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::messageport::MessagePort;
use crate::dom::types::ErrorEvent;
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;

/// The most inputs, and the most outputs, that an `AudioWorkletNode` can have.
const MAX_WORKLET_NODE_PORTS: u32 = 256;

/// The source of the identifiers of the processors.
static NEXT_PROCESSOR_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// The nodes of this script thread, by the identifier of their processor.
    ///
    /// A failing processor has to find its node from another thread, to have a
    /// `processorerror` event fired at it. Holding a weak reference here, rather
    /// than a root in the worklet thread, does not keep the node, and with it
    /// its context and its worklet, alive for as long as the processor exists.
    static NODES: RefCell<HashMap<AudioWorkletProcessorId, WeakRef<AudioWorkletNode>>> =
        RefCell::new(HashMap::new());
}

/// <https://webaudio.github.io/web-audio-api/#AudioWorkletNode>
#[dom_struct]
pub(crate) struct AudioWorkletNode {
    node: AudioNode,
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-parameters>
    parameters: Dom<AudioParamMap>,
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-port>
    port: Dom<MessagePort>,
}

impl AudioWorkletNode {
    fn new_inherited(
        node_id: Option<NodeId>,
        context: &BaseAudioContext,
        node_options: UnwrappedAudioNodeOptions,
        number_of_inputs: u32,
        number_of_outputs: u32,
        parameters: &AudioParamMap,
        port: &MessagePort,
    ) -> AudioWorkletNode {
        AudioWorkletNode {
            node: AudioNode::new_inherited(
                node_id,
                context,
                node_options,
                number_of_inputs,
                number_of_outputs,
            ),
            parameters: Dom::from_ref(parameters),
            port: Dom::from_ref(port),
        }
    }

    /// Fire a `processorerror` event at the node whose processor is identified by
    /// `id`, if it still exists.
    ///
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-onprocessorerror>
    pub(crate) fn fire_processor_error(
        cx: &mut JSContext,
        id: AudioWorkletProcessorId,
        message: String,
        filename: String,
        lineno: u32,
        column: u32,
    ) {
        let Some(node) =
            NODES.with(|nodes| nodes.borrow_mut().remove(&id).and_then(|node| node.root()))
        else {
            return;
        };
        let global = node.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm;
        // The error itself belongs to the realm of the worklet, so that the event
        // only describes it.
        rooted!(&in(cx) let error = UndefinedValue());
        let event = ErrorEvent::new(
            cx,
            &global,
            Atom::from("processorerror"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
            message.into(),
            filename.into(),
            lineno,
            column,
            error.handle(),
        );
        event
            .upcast::<Event>()
            .fire(cx, node.upcast::<EventTarget>());
    }
}

impl AudioWorkletNodeMethods<crate::DomTypeHolder> for AudioWorkletNode {
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-audioworkletnode>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        context: &BaseAudioContext,
        name: DOMString,
        options: &AudioWorkletNodeOptions,
    ) -> Fallible<DomRoot<AudioWorkletNode>> {
        let name = String::from(name);
        let audio_worklet = context.AudioWorklet(cx);

        // Step 1. If nodeName does not exist as a key in the BaseAudioContext's
        // node name to parameter descriptor map, throw an InvalidStateError
        // exception and abort these steps.
        let Some(descriptors) = audio_worklet.parameter_descriptors(&name) else {
            return Err(Error::InvalidState(Some(format!(
                "No processor is registered with the name \"{name}\""
            ))));
        };

        // <https://webaudio.github.io/web-audio-api/#configuring-channels-with-audioworkletnodeoptions>
        // Step 2. If both numberOfInputs and numberOfOutputs are zero, throw a
        // NotSupportedError and abort the remaining steps.
        let number_of_inputs = options.numberOfInputs;
        let number_of_outputs = options.numberOfOutputs;
        if number_of_inputs == 0 && number_of_outputs == 0 {
            return Err(Error::NotSupported(Some(
                "An AudioWorkletNode needs an input or an output".into(),
            )));
        }
        // Step 3. If outputChannelCount exists,
        let output_channel_count = match options.outputChannelCount.as_ref() {
            Some(counts) => {
                // Step 3.1. If any value in outputChannelCount is zero or greater
                // than the implementation's maximum number of channels, throw a
                // NotSupportedError and abort the remaining steps.
                if counts
                    .iter()
                    .any(|count| AudioNode::channel_count_check(*count))
                {
                    return Err(Error::NotSupported(Some(
                        "Output channel count not supported".into(),
                    )));
                }
                // Step 3.2. If the length of outputChannelCount does not equal
                // numberOfOutputs, throw an IndexSizeError and abort the remaining
                // steps.
                if counts.len() != number_of_outputs as usize {
                    return Err(Error::IndexSize(Some(
                        "outputChannelCount needs one entry for each output".into(),
                    )));
                }
                Some(counts.iter().map(|count| *count as u8).collect())
            },
            // Step 4. If outputChannelCount does not exist, the number of channels
            // of the outputs is decided by the rendering thread.
            None => None,
        };
        // The specification does not limit the number of inputs and outputs. An
        // implementation has to: every one of them costs a buffer on the rendering
        // thread and an array in the worklet for each render quantum, so that
        // content could otherwise exhaust memory with a single node. A count
        // above the limit is not supported, which is reported like the other
        // configurations that an implementation does not support.
        if number_of_inputs > MAX_WORKLET_NODE_PORTS || number_of_outputs > MAX_WORKLET_NODE_PORTS {
            return Err(Error::NotSupported(Some(format!(
                "An AudioWorkletNode can not have more than {MAX_WORKLET_NODE_PORTS} inputs or outputs"
            ))));
        }

        let node_options =
            options
                .parent
                .unwrap_or(2, ChannelCountMode::Max, ChannelInterpretation::Speakers);
        if AudioNode::channel_count_check(node_options.count) {
            return Err(Error::NotSupported(Some(
                "Channel count not supported".into(),
            )));
        }

        // Step 9. Let optionsObject be the result of converting options to an
        // ECMAScript value.
        // Step 10. Let serializedOptions be the result of
        // StructuredSerialize(optionsObject).
        rooted!(&in(cx) let mut options_object = UndefinedValue());
        options.to_jsval(cx, options_object.handle_mut());
        let serialized_options = structuredclone::write(cx, options_object.handle(), None)?;

        // Step 5. Let messageChannel be a new MessageChannel.
        // Step 6. Let nodePort be the value of messageChannel's port1 attribute.
        // Step 7. Let processorPortOnThisSide be the value of messageChannel's
        // port2 attribute.
        let global = window.upcast::<GlobalScope>();
        let node_port = MessagePort::new(cx, global);
        let processor_port = MessagePort::new(cx, global);
        global.track_message_port(&node_port, None);
        global.track_message_port(&processor_port, None);
        global.entangle_ports(
            *node_port.message_port_id(),
            *processor_port.message_port_id(),
        );
        // Step 8. Let serializedProcessorPort be the result of
        // StructuredSerializeWithTransfer(processorPortOnThisSide,
        // « processorPortOnThisSide »).
        let (processor_port_id, processor_port) = processor_port.transfer(cx)?;

        // Step 13. Queue a control message to construct the processor.
        //
        // The processor is asked to be constructed before the node becomes part of
        // the audio graph, so that the rendering thread can not ask a processor to
        // render which does not exist yet.
        let id = NEXT_PROCESSOR_ID.fetch_add(1, Ordering::Relaxed);
        audio_worklet.construct_processor(AudioWorkletProcessorConstructionData {
            id,
            name,
            options: serialized_options,
            port_id: processor_port_id,
            port: processor_port,
        });

        let node_id = AudioNode::generate_audio_node_id(
            cx,
            &node_options,
            AudioNodeInit::AudioWorkletNode(ServoMediaAudioWorkletNodeOptions {
                number_of_inputs,
                number_of_outputs,
                output_channel_count,
                params: descriptors
                    .iter()
                    .map(|descriptor| descriptor.options)
                    .collect(),
                processor: Box::new(audio_worklet.processor_connection(id)),
            }),
            context,
        );

        // Step 12. Let parameterDescriptors be the result of retrieval of nodeName
        // from node name to parameter descriptor map.
        // The parameters are created along with the node, they are AudioParams
        // which belong to it.
        let mut parameters = Vec::with_capacity(descriptors.len());
        for (index, descriptor) in descriptors.iter().enumerate() {
            let parameter = AudioParam::new(
                cx,
                window,
                context,
                node_id,
                AudioNodeType::AudioWorkletNode,
                ParamType::Worklet(index as u32),
                match descriptor.options.rate {
                    ParamRate::ARate => AutomationRate::A_rate,
                    ParamRate::KRate => AutomationRate::K_rate,
                },
                descriptor.options.default_value,
                descriptor.options.min_value,
                descriptor.options.max_value,
            );
            // If parameterData holds a value for the parameter, it is the initial
            // value of the parameter.
            // <https://webaudio.github.io/web-audio-api/#dom-audioworkletnodeoptions-parameterdata>
            let name = DOMString::from(descriptor.name.clone());
            if let Some(value) = options
                .parameterData
                .as_ref()
                .and_then(|data| data.get(&name))
            {
                parameter.SetValue(Finite::wrap(**value as f32));
            }
            parameters.push((name, parameter));
        }
        let parameters = AudioParamMap::new(cx, window, &parameters);

        // Step 11. Set node's port to nodePort.
        let node = reflect_weak_referenceable_dom_object_with_proto(
            cx,
            Rc::new(AudioWorkletNode::new_inherited(
                node_id,
                context,
                node_options,
                number_of_inputs,
                number_of_outputs,
                &parameters,
                &node_port,
            )),
            window,
            proto,
        );
        NODES.with(|nodes| {
            let mut nodes = nodes.borrow_mut();
            nodes.retain(|_, node| node.root().is_some());
            nodes.insert(id, WeakRef::new(&*node));
        });
        Ok(node)
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-parameters>
    fn Parameters(&self) -> DomRoot<AudioParamMap> {
        DomRoot::from_ref(&*self.parameters)
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-port>
    fn Port(&self) -> DomRoot<MessagePort> {
        DomRoot::from_ref(&*self.port)
    }

    // https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-onprocessorerror
    event_handler!(processorerror, GetOnprocessorerror, SetOnprocessorerror);
}
