/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::collections::HashMap;
use std::ptr::{self, null_mut};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::ValueArray;
use js::jsapi::{HandleValueArray, Heap, IsCallable, IsConstructor, JSObject, JSPROP_ENUMERATE};
use js::jsval::{JSVal, ObjectValue, UndefinedValue};
use js::rust::wrappers2::{
    Call, Construct1, JS_ClearPendingException, JS_DefineElement2, JS_DefineUCProperty2,
    JS_FreezeObject, JS_GetElement, JS_GetPendingException, JS_NewPlainObject, NewArrayObject1,
};
use js::rust::{HandleObject, HandleValue, MutableHandleObject, ToBoolean};
use js::typedarray::{Float32, Float32Array};
use script_bindings::callback::{HasCallbackHolder, RootedCallback};
use script_bindings::cell::DomRefCell;
use script_bindings::conversions::root_from_object;
use script_bindings::interfaces::HasOrigin;
use script_bindings::js::JS_IsExceptionPending;
use script_bindings::settings_stack::run_a_script;
use servo_base::id::{MessagePortId, PipelineId};
use servo_constellation_traits::{MessagePortImpl, StructuredSerializedData};
use servo_media::audio::block::FRAMES_PER_BLOCK_USIZE;
use servo_media::audio::worklet_node::{
    AudioWorkletParamOptions, AudioWorkletProcessReply, AudioWorkletProcessRequest,
    AudioWorkletProcessTiming, AudioWorkletProcessorHandle, OFFLINE_QUANTUM_BUDGET,
};
use servo_url::{MutableOrigin, ServoUrl};

use crate::DomTypeHolder;
use crate::conversions::Convert;
use crate::dom::audio::audioworkletnode::AudioWorkletNode;
use crate::dom::audioworkletprocessor::AudioWorkletProcessor;
use crate::dom::bindings::buffer_source::create_buffer_source;
use crate::dom::bindings::codegen::Bindings::AudioWorkletGlobalScopeBinding;
use crate::dom::bindings::codegen::Bindings::AudioWorkletGlobalScopeBinding::{
    AudioWorkletGlobalScopeMethods, AudioWorkletProcessorConstructor,
};
use crate::dom::bindings::codegen::Bindings::AudioWorkletProcessorBinding::AudioParamDescriptor;
use crate::dom::bindings::conversions::{get_property, get_property_jsval};
use crate::dom::bindings::error::{Error, ErrorInfo, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::structuredclone;
use crate::dom::bindings::trace::HashMapTracedValues;
use crate::dom::bindings::transferable::Transferable;
use crate::dom::globalscope::GlobalScope;
use crate::dom::messageport::MessagePort;
use crate::dom::worklet::{WorkletExecutor, WorkletInterrupter};
use crate::dom::workletglobalscope::{WorkletGlobalScope, WorkletGlobalScopeInit};
use crate::messaging::{CommonScriptMsg, MainThreadScriptMsg};
use crate::realms::enter_auto_realm;
use crate::runtime::script_runtime::ScriptThreadEventCategory;
use crate::tasks::task_source::TaskSourceName;

/// Identifies an `AudioWorkletProcessor`, and the `AudioWorkletNode` it belongs
/// to, across the control thread, the rendering thread and the worklet thread.
pub(crate) type AudioWorkletProcessorId = u64;

/// One entry of the `parameterDescriptors` of a registered processor.
///
/// <https://webaudio.github.io/web-audio-api/#dictdef-audioparamdescriptor>
#[derive(Clone, Debug)]
pub(crate) struct AudioWorkletParamDescriptor {
    pub(crate) name: String,
    pub(crate) options: AudioWorkletParamOptions,
}

/// The state that an `AudioWorkletGlobalScope` shares with the `BaseAudioContext`
/// that it belongs to.
pub(crate) struct AudioWorkletShared {
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-samplerate>
    pub(crate) sample_rate: f32,
    /// <https://webaudio.github.io/web-audio-api/#node-name-to-parameter-descriptor-map>
    ///
    /// The specification has the global scope queue a task which updates a map
    /// owned by the context. The map is shared instead, which makes a registered
    /// name known to the control thread no later than that task would.
    pub(crate) parameter_descriptors: Mutex<HashMap<String, Vec<AudioWorkletParamDescriptor>>>,
}

impl AudioWorkletShared {
    pub(crate) fn new(sample_rate: f32) -> Self {
        Self {
            sample_rate,
            parameter_descriptors: Default::default(),
        }
    }
}

/// What the control thread sends to the global scope to have it construct the
/// processor of a new `AudioWorkletNode`.
///
/// <https://webaudio.github.io/web-audio-api/#AudioWorkletProcessor-instantiation>
pub(crate) struct AudioWorkletProcessorConstructionData {
    pub(crate) id: AudioWorkletProcessorId,
    /// The name that the processor was registered with.
    pub(crate) name: String,
    /// The serialized `AudioWorkletNodeOptions`.
    pub(crate) options: StructuredSerializedData,
    /// The transferred port of the processor.
    pub(crate) port_id: MessagePortId,
    pub(crate) port: MessagePortImpl,
}

/// The connection from the rendering thread to an `AudioWorkletProcessor`.
pub(crate) struct AudioWorkletProcessorConnection {
    pub(crate) id: AudioWorkletProcessorId,
    pub(crate) executor: WorkletExecutor,
    /// The script thread of the `AudioWorkletNode`. A processor which hangs can
    /// not report its own failure, so that the rendering thread does.
    pub(crate) to_script_thread_sender: crossbeam_channel::Sender<MainThreadScriptMsg>,
    /// The means to abort a script of the worklet thread which does not return.
    pub(crate) interrupter: Option<WorkletInterrupter>,
}

/// How long the rendering thread waits for the worklet thread to abort a script
/// which it gave up on.
const HUNG_SCRIPT_GRACE: Duration = Duration::from_millis(500);

impl AudioWorkletProcessorConnection {
    /// Fire a `processorerror` event at the node, from a thread which is not
    /// the worklet thread.
    fn fire_processor_error(&self, message: String) {
        let id = self.id;
        let _ = self
            .to_script_thread_sender
            .send(MainThreadScriptMsg::Common(CommonScriptMsg::Task(
                ScriptThreadEventCategory::WorkletEvent,
                Box::new(task!(fire_processor_error: move |cx| {
                    AudioWorkletNode::fire_processor_error(cx, id, message, String::new(), 0, 0);
                })),
                None,
                TaskSourceName::DOMManipulation,
            )));
    }

    /// Have the global scope forget the processor, which is never called again.
    fn forget_processor(&self) {
        let id = self.id;
        self.executor
            .schedule_a_worklet_task(Box::new(move |cx, global| {
                if let Some(global) = global.downcast::<AudioWorkletGlobalScope>() {
                    global.processors.safe_borrow_mut(cx.no_gc()).remove(&id);
                }
            }));
    }
}

impl AudioWorkletProcessorHandle for AudioWorkletProcessorConnection {
    fn process(
        &self,
        request: AudioWorkletProcessRequest,
        reply: Sender<AudioWorkletProcessReply>,
    ) {
        let id = self.id;
        if self
            .interrupter
            .as_ref()
            .is_some_and(|interrupter| interrupter.is_unresponsive())
        {
            // A script of the worklet did not return and could not be aborted.
            // Waiting for this processor would only stall the rendering again.
            let _ = reply.send(AudioWorkletProcessReply::Failed);
            self.forget_processor();
            self.fire_processor_error("The AudioWorklet does not respond".into());
            return;
        }
        // If the worklet is gone, the task is dropped without being run, and
        // `reply` with it, which the rendering thread notices.
        self.executor
            .schedule_a_worklet_task(Box::new(move |cx, global| {
                let result = match global.downcast::<AudioWorkletGlobalScope>() {
                    Some(global) => global.process(cx, id, &request),
                    None => AudioWorkletProcessReply::Failed,
                };
                let _ = reply.send(result);
            }));
    }

    fn timed_out(&self) {
        // Report the failure before the call is aborted, which the worklet
        // thread reports as a failure as well, but can not tell the reason of.
        // The node only gets the first of the two events.
        self.fire_processor_error(format!(
            "The AudioWorkletProcessor did not render a quantum within {} seconds",
            OFFLINE_QUANTUM_BUDGET.as_secs()
        ));
        // Abort the script that the worklet thread is running, so that the thread
        // gets to render for the other nodes and to read its messages. If that
        // does not work, the thread is unresponsive, and the processors of all
        // nodes of the worklet fail as soon as they are asked to render, rather
        // than after a timeout of their own.
        if let Some(interrupter) = self.interrupter.as_ref() {
            interrupter.abort_hung_script(HUNG_SCRIPT_GRACE);
        }
        // The processor is dropped instead of being called again.
        self.forget_processor();
    }
}

impl Drop for AudioWorkletProcessorConnection {
    fn drop(&mut self) {
        // The node is no longer part of the audio graph, so that the processor
        // will never be called again.
        self.forget_processor();
    }
}

/// A processor which was constructed and did not throw so far.
/// This type is dangerous, because it contains an unboxed `Heap<JSVal>` value,
/// which can't be moved.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct ConstructedProcessor {
    /// The `AudioWorkletProcessor`.
    #[ignore_malloc_size_of = "mozjs"]
    object: Heap<JSVal>,
    /// The names of the parameters of the processor, in the order of its
    /// parameter descriptors, which is the order of the values that the rendering
    /// thread computes.
    parameter_names: Vec<String>,
}

impl ConstructedProcessor {
    fn new(object: *mut JSObject, parameter_names: Vec<String>) -> Box<ConstructedProcessor> {
        let result = Box::new(ConstructedProcessor {
            object: Heap::default(),
            parameter_names,
        });
        result.object.set(ObjectValue(object));
        result
    }
}

/// <https://webaudio.github.io/web-audio-api/#AudioWorkletGlobalScope>
#[dom_struct]
pub(crate) struct AudioWorkletGlobalScope {
    /// The worklet global for this object
    worklet_global: WorkletGlobalScope,
    /// The state shared with the `BaseAudioContext`.
    #[no_trace]
    #[ignore_malloc_size_of = "Arc"]
    shared: Arc<AudioWorkletShared>,
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-currentframe>
    current_frame: Cell<u64>,
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-currenttime>
    current_time: Cell<f64>,
    /// <https://webaudio.github.io/web-audio-api/#node-name-to-processor-constructor-map>
    #[ignore_malloc_size_of = "mozjs"]
    processor_constructors: DomRefCell<HashMapTracedValues<String, Box<Heap<JSVal>>>>,
    /// The processors that were constructed and did not throw so far.
    #[ignore_malloc_size_of = "mozjs"]
    processors: DomRefCell<HashMapTracedValues<AudioWorkletProcessorId, Box<ConstructedProcessor>>>,
    /// The port of the
    /// <https://webaudio.github.io/web-audio-api/#pending-processor-construction-data>
    pending_processor_port: MutNullableDom<MessagePort>,
}

impl AudioWorkletGlobalScope {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut JSContext,
        pipeline_id: PipelineId,
        base_url: ServoUrl,
        inherited_secure_context: Option<bool>,
        executor: WorkletExecutor,
        init: &WorkletGlobalScopeInit,
        closing: Arc<AtomicBool>,
    ) -> DomRoot<AudioWorkletGlobalScope> {
        debug!(
            "Creating audio worklet global scope for pipeline {}.",
            pipeline_id
        );
        let shared = init
            .audio_worklet
            .clone()
            .expect("An audio worklet global scope needs the state of its context");
        let global = Box::new(AudioWorkletGlobalScope {
            worklet_global: WorkletGlobalScope::new_inherited(
                pipeline_id,
                base_url,
                inherited_secure_context,
                executor,
                init,
                closing,
            ),
            shared,
            current_frame: Cell::new(0),
            current_time: Cell::new(0.),
            processor_constructors: Default::default(),
            processors: Default::default(),
            pending_processor_port: Default::default(),
        });
        AudioWorkletGlobalScopeBinding::Wrap::<DomTypeHolder>(cx, &global.origin(), global)
    }

    /// Take the port of the pending processor construction data, which is what the
    /// constructor of `AudioWorkletProcessor` does.
    pub(crate) fn take_pending_processor_port(&self) -> Option<DomRoot<MessagePort>> {
        self.pending_processor_port.take()
    }

    /// Tell the `AudioWorkletNode` that its processor failed.
    ///
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-onprocessorerror>
    fn queue_a_processor_error(&self, id: AudioWorkletProcessorId, error: ErrorInfo) {
        let ErrorInfo {
            message,
            filename,
            lineno,
            column,
        } = error;
        self.worklet_global.queue_a_script_thread_task(Box::new(
            task!(fire_processor_error: move |cx| {
                AudioWorkletNode::fire_processor_error(cx, id, message, filename, lineno, column);
            }),
        ));
    }

    #[expect(unsafe_code)]
    /// Clear the pending exception and describe it.
    fn take_pending_exception(&self, cx: &mut JSContext) -> ErrorInfo {
        rooted!(&in(cx) let mut exception = UndefinedValue());
        if !JS_IsExceptionPending(cx) ||
            !unsafe { JS_GetPendingException(cx, exception.handle_mut()) }
        {
            return ErrorInfo {
                message: "AudioWorkletProcessor failed".into(),
                filename: String::new(),
                lineno: 0,
                column: 0,
            };
        }
        unsafe { JS_ClearPendingException(cx) };
        if exception.is_symbol() {
            // A symbol can not be converted to a string.
            return Self::error("uncaught exception: a symbol");
        }
        ErrorInfo::from_value(cx, exception.handle())
    }

    fn error(message: &str) -> ErrorInfo {
        ErrorInfo {
            message: message.into(),
            filename: String::new(),
            lineno: 0,
            column: 0,
        }
    }

    /// <https://webaudio.github.io/web-audio-api/#AudioWorkletProcessor-instantiation>
    pub(crate) fn construct_processor(
        &self,
        cx: &mut JSContext,
        data: AudioWorkletProcessorConstructionData,
    ) {
        let id = data.id;
        let global = self.upcast::<GlobalScope>();
        let mut realm = enter_auto_realm(cx, self);
        let cx = &mut realm.current_realm();
        let result = run_a_script::<DomTypeHolder, _, _>(cx, global, |cx| {
            self.construct_processor_in_realm(cx, data)
        });
        if let Err(error) = result {
            self.pending_processor_port.set(None);
            self.queue_a_processor_error(id, error);
        }
    }

    #[expect(unsafe_code)]
    fn construct_processor_in_realm(
        &self,
        cx: &mut JSContext,
        data: AudioWorkletProcessorConstructionData,
    ) -> Result<(), ErrorInfo> {
        let global = self.upcast::<GlobalScope>();

        // The transferred port becomes the port of the processor.
        let port = MessagePort::transfer_receive(cx, global, data.port_id, data.port)
            .map_err(|_| Self::error("Failed to transfer the port of the processor"))?;

        // Deserialize the options of the node, to hand them to the constructor.
        rooted!(&in(cx) let mut options = UndefinedValue());
        if structuredclone::read(cx, global, data.options, options.handle_mut()).is_err() {
            if JS_IsExceptionPending(cx) {
                return Err(self.take_pending_exception(cx));
            }
            return Err(Self::error("Failed to deserialize the options of the node"));
        }

        rooted!(&in(cx) let mut constructor = UndefinedValue());
        match self.processor_constructors.borrow().get(&data.name) {
            Some(registered) => constructor.set(registered.get()),
            None => return Err(Self::error("The processor is not registered")),
        }

        // Store the pending processor construction data, construct the processor,
        // and clear the data: a constructor which does not reach the constructor of
        // AudioWorkletProcessor leaves it behind.
        self.pending_processor_port.set(Some(&port));
        rooted!(&in(cx) let arguments = ValueArray::new([options.get()]));
        let arguments = HandleValueArray::from(&arguments);
        rooted!(&in(cx) let mut processor = null_mut::<JSObject>());
        let constructed =
            unsafe { Construct1(cx, constructor.handle(), &arguments, processor.handle_mut()) };
        self.pending_processor_port.set(None);
        if !constructed || JS_IsExceptionPending(cx) {
            return Err(self.take_pending_exception(cx));
        }

        // The constructor may return any object.
        if unsafe { root_from_object::<AudioWorkletProcessor>(cx, processor.get()) }.is_err() {
            return Err(Self::error(
                "TypeError: the processor constructor did not return an AudioWorkletProcessor",
            ));
        }

        let parameter_names = self
            .shared
            .parameter_descriptors
            .lock()
            .unwrap()
            .get(&data.name)
            .map(|descriptors| {
                descriptors
                    .iter()
                    .map(|descriptor| descriptor.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        self.processors.safe_borrow_mut(cx.no_gc()).insert(
            data.id,
            ConstructedProcessor::new(processor.get(), parameter_names),
        );
        Ok(())
    }

    /// Render one quantum with the processor identified by `id`.
    ///
    /// <https://webaudio.github.io/web-audio-api/#rendering-loop>
    pub(crate) fn process(
        &self,
        cx: &mut JSContext,
        id: AudioWorkletProcessorId,
        request: &AudioWorkletProcessRequest,
    ) -> AudioWorkletProcessReply {
        self.current_frame.set(request.frame);
        self.current_time.set(request.time);

        let global = self.upcast::<GlobalScope>();
        let mut realm = enter_auto_realm(cx, self);
        let cx = &mut realm.current_realm();

        rooted!(&in(cx) let mut processor = UndefinedValue());
        let parameter_names = match self.processors.borrow().get(&id) {
            Some(constructed) => {
                processor.set(constructed.object.get());
                constructed.parameter_names.clone()
            },
            // The processor failed to be constructed, or threw before.
            None => return AudioWorkletProcessReply::Failed,
        };

        let result = run_a_script::<DomTypeHolder, _, _>(cx, global, |cx| {
            self.call_process(cx, processor.handle(), &parameter_names, request)
        });
        match result {
            Ok(reply) => reply,
            Err(error) => {
                // The processor is never called again, and the node outputs
                // silence for the rest of its lifetime.
                self.processors.safe_borrow_mut(cx.no_gc()).remove(&id);
                self.queue_a_processor_error(id, error);
                AudioWorkletProcessReply::Failed
            },
        }
    }

    #[expect(unsafe_code)]
    /// Create the `sequence<sequence<Float32Array>>` that `process()` is called
    /// with for its inputs or outputs, and store it in `result`.
    ///
    /// Creating an array or freezing one can collect garbage, which moves the
    /// objects that were created so far. Every object is therefore held by a
    /// `Rooted` until it is an element of a rooted array.
    ///
    /// A `rooted_vec!` of values would not do. It is traced by a tracer for extra
    /// roots that the embedding registers with `JS_AddExtraGCRootsTracer`, and
    /// SpiderMonkey does not call those tracers during a minor collection
    /// (`GCRuntime::traceRuntimeCommon` in `js/src/gc/RootMarking.cpp`), because
    /// it expects every pointer into the nursery from outside of the stack roots
    /// to be in the store buffer, where a bare `JSVal` in a vector is not. The
    /// minor collection moves the object and the value in the vector dangles.
    fn new_port_arrays(
        cx: &mut JSContext,
        ports: &[Vec<Vec<f32>>],
        mut result: MutableHandleObject,
    ) -> Result<(), ErrorInfo> {
        let failed = || Self::error("Failed to create the buffers of the processor");
        result.set(unsafe { NewArrayObject1(cx, ports.len()) });
        if result.is_null() {
            return Err(failed());
        }
        for (port_index, channels) in ports.iter().enumerate() {
            rooted!(&in(cx) let port = unsafe { NewArrayObject1(cx, channels.len()) });
            if port.is_null() {
                return Err(failed());
            }
            for (channel_index, samples) in channels.iter().enumerate() {
                rooted!(&in(cx) let mut array = ptr::null_mut::<JSObject>());
                create_buffer_source::<Float32>(cx, samples, array.handle_mut())
                    .map_err(|_| failed())?;
                if !unsafe {
                    JS_DefineElement2(
                        cx,
                        port.handle(),
                        channel_index as u32,
                        array.handle(),
                        JSPROP_ENUMERATE as u32,
                    )
                } {
                    return Err(failed());
                }
            }
            if !unsafe { JS_FreezeObject(cx, port.handle()) } ||
                !unsafe {
                    JS_DefineElement2(
                        cx,
                        result.handle(),
                        port_index as u32,
                        port.handle(),
                        JSPROP_ENUMERATE as u32,
                    )
                }
            {
                return Err(failed());
            }
        }
        if !unsafe { JS_FreezeObject(cx, result.handle()) } {
            return Err(failed());
        }
        Ok(())
    }

    #[expect(unsafe_code)]
    /// Copy the samples out of the `Float32Array` at `ports[port_index][channel_index]`,
    /// where `ports` was created by [`Self::new_port_arrays`]. The arrays which hold
    /// the `Float32Array`s are frozen, so that it is the one that was put there.
    ///
    /// Returns `None` if the array does not hold a render quantum anymore, which
    /// is the case if the processor detached or transferred its buffer.
    fn read_port_array(
        cx: &mut JSContext,
        ports: HandleObject,
        port_index: usize,
        channel_index: usize,
    ) -> Option<Vec<f32>> {
        rooted!(&in(cx) let mut port = UndefinedValue());
        if !unsafe { JS_GetElement(cx, ports, port_index as u32, port.handle_mut()) } ||
            !port.is_object()
        {
            return None;
        }
        rooted!(&in(cx) let port = port.to_object());
        rooted!(&in(cx) let mut array = UndefinedValue());
        if !unsafe { JS_GetElement(cx, port.handle(), channel_index as u32, array.handle_mut()) } ||
            !array.is_object()
        {
            return None;
        }
        let samples = Float32Array::from(array.to_object()).ok()?.to_vec()?;
        (samples.len() == FRAMES_PER_BLOCK_USIZE).then_some(samples)
    }

    #[expect(unsafe_code)]
    /// Call the `process()` method of a processor.
    ///
    /// <https://webaudio.github.io/web-audio-api/#callback-audioworketprocess-callback>
    fn call_process(
        &self,
        cx: &mut JSContext,
        processor: HandleValue,
        parameter_names: &[String],
        request: &AudioWorkletProcessRequest,
    ) -> Result<AudioWorkletProcessReply, ErrorInfo> {
        let started = Instant::now();
        let mut timing = AudioWorkletProcessTiming {
            queued: started.saturating_duration_since(request.sent_at),
            ..Default::default()
        };
        let failed = || Self::error("Failed to create the buffers of the processor");
        rooted!(&in(cx) let processor_object = processor.to_object());

        // The arrays are created anew for every quantum.
        rooted!(&in(cx) let mut inputs = ptr::null_mut::<JSObject>());
        Self::new_port_arrays(cx, &request.inputs, inputs.handle_mut())?;

        let silent_outputs: Vec<Vec<Vec<f32>>> = request
            .output_channel_counts
            .iter()
            .map(|count| vec![vec![0.; FRAMES_PER_BLOCK_USIZE]; *count as usize])
            .collect();
        rooted!(&in(cx) let mut outputs = ptr::null_mut::<JSObject>());
        Self::new_port_arrays(cx, &silent_outputs, outputs.handle_mut())?;

        // The parameters, keyed by the names of the parameter descriptors.
        rooted!(&in(cx) let parameters = unsafe { JS_NewPlainObject(cx) });
        if parameters.is_null() {
            return Err(failed());
        }
        for (name, values) in parameter_names.iter().zip(request.params.iter()) {
            rooted!(&in(cx) let mut array = ptr::null_mut::<JSObject>());
            create_buffer_source::<Float32>(cx, values, array.handle_mut())
                .map_err(|_| failed())?;
            rooted!(&in(cx) let value = ObjectValue(array.get()));
            // The name is any string, which only UTF-16 holds faithfully.
            let name: Vec<u16> = name.encode_utf16().collect();
            if !unsafe {
                JS_DefineUCProperty2(
                    cx,
                    parameters.handle(),
                    name.as_ptr(),
                    name.len(),
                    value.handle(),
                    JSPROP_ENUMERATE as u32,
                )
            } {
                return Err(self.take_pending_exception(cx));
            }
        }
        if !unsafe { JS_FreezeObject(cx, parameters.handle()) } {
            return Err(failed());
        }

        // Get the process() method on every quantum, like a callback interface
        // would.
        rooted!(&in(cx) let mut process = UndefinedValue());
        if get_property_jsval(
            cx,
            processor_object.handle(),
            c"process",
            process.handle_mut(),
        )
        .is_err()
        {
            return Err(self.take_pending_exception(cx));
        }
        if !process.is_object() || !unsafe { IsCallable(process.to_object()) } {
            return Err(Self::error(
                "TypeError: the process() method of the processor is not callable",
            ));
        }

        rooted!(&in(cx) let arguments = ValueArray::new([
            ObjectValue(inputs.get()),
            ObjectValue(outputs.get()),
            ObjectValue(parameters.get()),
        ]));
        let arguments = HandleValueArray::from(&arguments);
        rooted!(&in(cx) let mut result = UndefinedValue());
        let prepared = Instant::now();
        timing.prepared = prepared - started;
        let called = unsafe {
            Call(
                cx,
                processor,
                process.handle(),
                &arguments,
                result.handle_mut(),
            )
        };
        let returned = Instant::now();
        timing.called = returned - prepared;
        if !called || JS_IsExceptionPending(cx) {
            return Err(self.take_pending_exception(cx));
        }

        // Copy what the processor wrote to the buffers of its outputs. A buffer
        // which the processor detached is silent.
        let keep_alive = unsafe { ToBoolean(result.handle()) };
        let mut rendered = silent_outputs;
        for (port_index, channels) in rendered.iter_mut().enumerate() {
            for (channel_index, samples) in channels.iter_mut().enumerate() {
                if let Some(written) =
                    Self::read_port_array(cx, outputs.handle(), port_index, channel_index)
                {
                    *samples = written;
                }
            }
        }
        if JS_IsExceptionPending(cx) {
            return Err(self.take_pending_exception(cx));
        }

        timing.read_back = returned.elapsed();
        Ok(AudioWorkletProcessReply::Rendered {
            outputs: rendered,
            keep_alive,
            timing,
        })
    }
}

impl AudioWorkletGlobalScopeMethods<DomTypeHolder> for AudioWorkletGlobalScope {
    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-registerprocessor>
    #[expect(unsafe_code)]
    fn RegisterProcessor(
        &self,
        cx: &mut JSContext,
        name: DOMString,
        processor_ctor: RootedCallback<AudioWorkletProcessorConstructor>,
    ) -> Fallible<()> {
        let name = String::from(name);
        rooted!(&in(cx) let constructor = processor_ctor.callback_holder().get());
        rooted!(&in(cx) let constructor_value = ObjectValue(constructor.get()));

        // Step 1. If name is an empty string, throw a NotSupportedError.
        if name.is_empty() {
            return Err(Error::NotSupported(Some(
                "The name of a processor can not be empty".into(),
            )));
        }

        // Step 2. If name already exists as a key in the node name to processor
        // constructor map, throw a NotSupportedError.
        if self.processor_constructors.borrow().contains_key(&name) {
            return Err(Error::NotSupported(Some(
                "A processor with this name is already registered".into(),
            )));
        }

        // Step 3. If the result of IsConstructor(argument=processorCtor) is false,
        // throw a TypeError.
        if unsafe { !IsConstructor(constructor.get()) } {
            return Err(Error::Type(c"Not a constructor.".to_owned()));
        }

        // Step 4. Let prototype be the result of Get(O=processorCtor, P="prototype").
        // Step 5. If the result of Type(argument=prototype) is not Object, throw a
        // TypeError.
        rooted!(&in(cx) let mut prototype = UndefinedValue());
        get_property_jsval(
            cx,
            constructor.handle(),
            c"prototype",
            prototype.handle_mut(),
        )?;
        if !prototype.is_object() {
            return Err(Error::Type(c"Prototype is not an object.".to_owned()));
        }

        // Step 6. Let parameterDescriptorsValue be the result of
        // Get(O=processorCtor, P="parameterDescriptors").
        // Step 7. If parameterDescriptorsValue is not undefined, convert it to a
        // sequence<AudioParamDescriptor>.
        let parameter_descriptors: Vec<AudioParamDescriptor> =
            get_property(cx, constructor.handle(), c"parameterDescriptors", ())?
                .unwrap_or_default();

        let mut descriptors: Vec<AudioWorkletParamDescriptor> = Vec::new();
        for descriptor in parameter_descriptors {
            let descriptor_name = String::from(descriptor.name);
            // Step 7.4.2. If paramNames already contains paramName, throw a
            // NotSupportedError.
            if descriptors
                .iter()
                .any(|existing| existing.name == descriptor_name)
            {
                return Err(Error::NotSupported(Some(
                    "The names of the parameters of a processor have to be unique".into(),
                )));
            }
            // Step 7.4.4-7.4.6. If defaultValue is less than minValue or greater
            // than maxValue, throw an InvalidStateError.
            let default_value = *descriptor.defaultValue;
            let min_value = *descriptor.minValue;
            let max_value = *descriptor.maxValue;
            if default_value < min_value || default_value > max_value {
                return Err(Error::InvalidState(Some(
                    "The default value of a parameter has to be within its range".into(),
                )));
            }
            descriptors.push(AudioWorkletParamDescriptor {
                name: descriptor_name,
                options: AudioWorkletParamOptions {
                    default_value,
                    min_value,
                    max_value,
                    rate: descriptor.automationRate.convert(),
                },
            });
        }

        // Step 8. Append the key-value pair name → processorCtor to node name to
        // processor constructor map of the associated AudioWorkletGlobalScope.
        self.processor_constructors
            .safe_borrow_mut(cx.no_gc())
            .entry(name.clone())
            .or_default()
            .set(constructor_value.get());

        // Step 9. Queue a media element task to append the key-value pair name →
        // parameterDescriptors to the node name to parameter descriptor map of the
        // associated BaseAudioContext.
        self.shared
            .parameter_descriptors
            .lock()
            .unwrap()
            .entry(name)
            .or_insert(descriptors);

        Ok(())
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-currentframe>
    fn CurrentFrame(&self) -> u64 {
        self.current_frame.get()
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-currenttime>
    fn CurrentTime(&self) -> Finite<f64> {
        Finite::wrap(self.current_time.get())
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-samplerate>
    fn SampleRate(&self) -> Finite<f32> {
        Finite::wrap(self.shared.sample_rate)
    }
}

impl HasOrigin for AudioWorkletGlobalScope {
    fn origin(&self) -> MutableOrigin {
        self.upcast::<WorkletGlobalScope>().origin()
    }
}
