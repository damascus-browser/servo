/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::rc::Rc;
use std::sync::Arc;

use crossbeam_channel::Sender;
use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::reflect_dom_object;

use crate::dom::audioworkletglobalscope::{
    AudioWorkletGlobalScope, AudioWorkletParamDescriptor, AudioWorkletProcessorConnection,
    AudioWorkletProcessorConstructionData, AudioWorkletProcessorId, AudioWorkletShared,
};
use crate::dom::bindings::codegen::Bindings::AudioWorkletBinding::AudioWorkletMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::window::Window;
use crate::dom::worklet::{SingleThreadWorkletThreadPool, Worklet};
use crate::dom::workletglobalscope::{WorkletGlobalScopeInit, WorkletGlobalScopeType};
use crate::messaging::MainThreadScriptMsg;

/// <https://webaudio.github.io/web-audio-api/#AudioWorklet>
#[dom_struct]
pub(crate) struct AudioWorklet {
    worklet: Worklet,
    /// The state shared with the `AudioWorkletGlobalScope`.
    #[no_trace]
    #[ignore_malloc_size_of = "Arc"]
    shared: Arc<AudioWorkletShared>,
    /// The script thread of this worklet, which the rendering thread reports a
    /// processor to that hangs.
    #[no_trace]
    #[ignore_malloc_size_of = "channel"]
    to_script_thread_sender: Sender<MainThreadScriptMsg>,
}

impl AudioWorklet {
    /// Create the audio worklet of a `BaseAudioContext` with the given sample rate.
    ///
    /// The worklet has one global scope, which lives on a thread of its own. The
    /// thread is only started when the worklet is first used.
    pub(crate) fn new(cx: &mut JSContext, window: &Window, sample_rate: f32) -> DomRoot<Self> {
        let shared = Arc::new(AudioWorkletShared::new(sample_rate));
        let mut worklet_global_scope_init = WorkletGlobalScopeInit::from(window);
        worklet_global_scope_init.audio_worklet = Some(shared.clone());
        reflect_dom_object(
            cx,
            Box::new(AudioWorklet {
                worklet: Worklet::new_inherited(
                    window,
                    WorkletGlobalScopeType::Audio,
                    Box::new(|| {
                        Rc::new(SingleThreadWorkletThreadPool::spawn(
                            worklet_global_scope_init,
                        ))
                    }),
                ),
                shared,
                to_script_thread_sender: window.main_thread_script_chan().clone(),
            }),
            window,
        )
    }

    /// Look up `name` in the
    /// <https://webaudio.github.io/web-audio-api/#node-name-to-parameter-descriptor-map>
    pub(crate) fn parameter_descriptors(
        &self,
        name: &str,
    ) -> Option<Vec<AudioWorkletParamDescriptor>> {
        self.shared
            .parameter_descriptors
            .lock()
            .unwrap()
            .get(name)
            .cloned()
    }

    /// The connection that the rendering thread uses to have a processor render.
    pub(crate) fn processor_connection(
        &self,
        id: AudioWorkletProcessorId,
    ) -> AudioWorkletProcessorConnection {
        AudioWorkletProcessorConnection {
            id,
            executor: self
                .worklet
                .worklet_thread_pool()
                .executor(self.worklet.worklet_id()),
            to_script_thread_sender: self.to_script_thread_sender.clone(),
            interrupter: self.worklet.worklet_thread_pool().interrupter(),
        }
    }

    /// Stop the thread of the global scope, because the context was closed and
    /// will never render again.
    ///
    /// The thread first performs the tasks which were queued so far, so that a
    /// render quantum in flight is still rendered. A processor which is asked to
    /// render afterwards is gone, which the rendering thread notices at once.
    pub(crate) fn terminate(&self) {
        self.worklet.terminate();
    }

    /// Queue the construction of a processor in the global scope.
    pub(crate) fn construct_processor(&self, data: AudioWorkletProcessorConstructionData) {
        self.worklet.worklet_thread_pool().perform_a_worklet_task(
            self.worklet.worklet_id(),
            Box::new(move |cx, global| {
                if let Some(global) = global.downcast::<AudioWorkletGlobalScope>() {
                    global.construct_processor(cx, data);
                }
            }),
        );
    }
}

impl AudioWorkletMethods<crate::DomTypeHolder> for AudioWorklet {}
