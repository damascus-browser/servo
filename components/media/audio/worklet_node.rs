/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The audio graph side of an `AudioWorkletNode`.
//!
//! The node's `AudioWorkletProcessor` is a script object that lives on a worklet
//! thread, not on the rendering thread. For every render quantum the engine hands
//! the processor a request holding the inputs and the computed parameter values,
//! and blocks until the processor has rendered that quantum or until the context's
//! budget for a quantum runs out.
//!
//! The processor is only called while the node is actively processing: once
//! `process()` returned a falsy value, it is not called again before one of the
//! inputs of the node is actively processing.
//!
//! <https://webaudio.github.io/web-audio-api/#AudioWorkletNode>

use std::any::Any;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

use malloc_size_of_derive::MallocSizeOf;

use crate::audio_node::{
    AudioNodeEngine, AudioNodeType, BlockInfo, ChannelInfo, ChannelInterpretation,
};
use crate::block::{Block, Chunk, FRAMES_PER_BLOCK_USIZE, Tick};
use crate::param::{Param, ParamRate, ParamType};

/// How long an offline rendering waits for the processor to render one quantum.
///
/// An offline context has no deadline to meet, so that it always waits for the
/// processor and the rendered buffer does not depend on timing. The limit only
/// exists so that a processor which never returns does not block the rendering
/// thread, and with it the control thread, forever. A processor which exceeds it
/// has failed: it is never asked to render again, so that a rendering waits this
/// long at most once for each node.
pub const OFFLINE_QUANTUM_BUDGET: Duration = Duration::from_secs(5);

/// How long a real-time rendering waits for the processor to render one quantum,
/// before it plays silence for that quantum.
pub const REAL_TIME_QUANTUM_BUDGET: Duration = Duration::from_millis(50);

/// One `AudioParam` of an `AudioWorkletNode`, in the order of the processor's
/// `parameterDescriptors`.
///
/// <https://webaudio.github.io/web-audio-api/#dictdef-audioparamdescriptor>
#[derive(Clone, Copy, Debug, MallocSizeOf)]
pub struct AudioWorkletParamOptions {
    pub default_value: f32,
    pub min_value: f32,
    pub max_value: f32,
    pub rate: ParamRate,
}

/// The data handed to `AudioWorkletProcessor.process()` for one render quantum.
pub struct AudioWorkletProcessRequest {
    /// The first frame of the quantum.
    pub frame: u64,
    /// The context time at the start of the quantum, in seconds.
    pub time: f64,
    /// For each input, the samples of each of its channels. An input that has no
    /// actively processing connection has no channels.
    pub inputs: Vec<Vec<Vec<f32>>>,
    /// The number of channels of each output.
    pub output_channel_counts: Vec<u8>,
    /// For each parameter, either one value per frame, or a single value if the
    /// parameter is k-rate.
    pub params: Vec<Vec<f32>>,
    /// When the rendering thread handed the request over.
    pub sent_at: Instant,
}

/// Where the time went that a processor took to render one quantum, for the
/// statistics of the node.
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioWorkletProcessTiming {
    /// From the rendering thread handing the request over until the thread of
    /// the processor started to work on it.
    pub queued: Duration,
    /// Creating the arrays and objects that `process()` is called with.
    pub prepared: Duration,
    /// The call of `process()` itself.
    pub called: Duration,
    /// Copying what `process()` wrote out of the arrays of the outputs.
    pub read_back: Duration,
}

/// The result of `AudioWorkletProcessor.process()` for one render quantum.
pub enum AudioWorkletProcessReply {
    /// The processor rendered the quantum.
    Rendered {
        /// For each output, the samples of each of its channels.
        outputs: Vec<Vec<Vec<f32>>>,
        /// The value returned by `process()`.
        keep_alive: bool,
        /// Where the time went.
        timing: AudioWorkletProcessTiming,
    },
    /// The processor does not exist, failed to be constructed, or threw. It is
    /// never asked to render again and the node outputs silence from now on.
    Failed,
}

/// The connection from the rendering thread to the `AudioWorkletProcessor`.
pub trait AudioWorkletProcessorHandle: Send {
    /// Ask the processor to render one quantum. The result has to be sent to
    /// `reply`. Dropping `reply` without an answer means that the processor is gone.
    ///
    /// This must not block: the rendering thread does the waiting.
    fn process(&self, request: AudioWorkletProcessRequest, reply: Sender<AudioWorkletProcessReply>);

    /// The processor did not render a quantum of an offline rendering within
    /// [`OFFLINE_QUANTUM_BUDGET`]. It is never asked to render again, and the
    /// node outputs silence from now on.
    ///
    /// This is called on the rendering thread, which it may only hold up for a
    /// moment, to have the processor interrupted.
    fn timed_out(&self);
}

#[derive(MallocSizeOf)]
pub struct AudioWorkletNodeOptions {
    pub number_of_inputs: u32,
    pub number_of_outputs: u32,
    /// The number of channels of each output. If absent, a node with one input
    /// and one output outputs as many channels as its input has, and any other
    /// node has mono outputs.
    pub output_channel_count: Option<Vec<u8>>,
    pub params: Vec<AudioWorkletParamOptions>,
    #[ignore_malloc_size_of = "trait object"]
    pub processor: Box<dyn AudioWorkletProcessorHandle>,
}

/// A histogram of durations with four buckets for each power of two of
/// microseconds, which bounds the error of a quantile to a quarter of its value
/// at a fixed size.
struct DurationHistogram {
    buckets: [u64; Self::BUCKETS],
    count: u64,
    sum: Duration,
    max: Duration,
}

impl DurationHistogram {
    const BUCKETS: usize = 4 * 32;

    fn new() -> Self {
        Self {
            buckets: [0; Self::BUCKETS],
            count: 0,
            sum: Duration::ZERO,
            max: Duration::ZERO,
        }
    }

    fn bucket(micros: u64) -> usize {
        if micros < 4 {
            return micros as usize;
        }
        let octave = 63 - micros.leading_zeros() as usize;
        let quarter = ((micros >> (octave - 2)) & 3) as usize;
        (octave * 4 + quarter).min(Self::BUCKETS - 1)
    }

    /// The first value that does not belong to `bucket` anymore, in microseconds.
    fn bucket_end(bucket: usize) -> u64 {
        if bucket < 4 {
            return bucket as u64 + 1;
        }
        let octave = bucket / 4;
        let quarter = (bucket % 4) as u64;
        (4 + quarter + 1) << (octave - 2)
    }

    fn record(&mut self, duration: Duration) {
        self.buckets[Self::bucket(duration.as_micros() as u64)] += 1;
        self.count += 1;
        self.sum += duration;
        self.max = self.max.max(duration);
    }

    /// An upper bound of the given quantile, in microseconds.
    fn quantile(&self, quantile: f64) -> u64 {
        let rank = ((self.count as f64) * quantile).ceil().max(1.) as u64;
        let mut seen = 0;
        for (bucket, count) in self.buckets.iter().enumerate() {
            seen += count;
            if seen >= rank {
                return Self::bucket_end(bucket).min(self.max.as_micros() as u64);
            }
        }
        self.max.as_micros() as u64
    }

    fn mean(&self) -> u64 {
        if self.count == 0 {
            return 0;
        }
        (self.sum.as_micros() / self.count as u128) as u64
    }
}

impl std::fmt::Display for DurationHistogram {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "mean={} p50<={} p90<={} p99<={} p99.9<={} max={}",
            self.mean(),
            self.quantile(0.5),
            self.quantile(0.9),
            self.quantile(0.99),
            self.quantile(0.999),
            self.max.as_micros()
        )
    }
}

/// What it took the processor of a node to render its quanta. The statistics are
/// only reported in a debug log line when the node is dropped, which is when its
/// context is closed.
struct AudioWorkletNodeStatistics {
    /// The quanta that the processor was asked to render.
    requested: u64,
    /// The quanta that the processor rendered within the budget.
    rendered: u64,
    /// The quanta of a real-time rendering which the processor did not render
    /// within the budget, and which were played as silence.
    late: u64,
    /// The quanta of a real-time rendering which the processor was not asked to
    /// render, because it was still busy with a late one. They are silent too.
    skipped: u64,
    /// The quanta which were rendered within the budget, but took longer than a
    /// quantum lasts, which a real-time rendering can not afford for long.
    over_quantum: u64,
    /// From handing a request over until its reply arrived.
    round_trip: DurationHistogram,
    /// The parts of a round trip that the processor reported.
    queued: DurationHistogram,
    prepared: DurationHistogram,
    called: DurationHistogram,
    read_back: DurationHistogram,
    /// The rest of a round trip: the reply getting back to the rendering thread.
    returned: DurationHistogram,
}

impl AudioWorkletNodeStatistics {
    fn new() -> Box<Self> {
        Box::new(Self {
            requested: 0,
            rendered: 0,
            late: 0,
            skipped: 0,
            over_quantum: 0,
            round_trip: DurationHistogram::new(),
            queued: DurationHistogram::new(),
            prepared: DurationHistogram::new(),
            called: DurationHistogram::new(),
            read_back: DurationHistogram::new(),
            returned: DurationHistogram::new(),
        })
    }

    fn record_rendered(
        &mut self,
        round_trip: Duration,
        timing: &AudioWorkletProcessTiming,
        quantum: Duration,
    ) {
        self.rendered += 1;
        if round_trip > quantum {
            self.over_quantum += 1;
        }
        self.round_trip.record(round_trip);
        self.queued.record(timing.queued);
        self.prepared.record(timing.prepared);
        self.called.record(timing.called);
        self.read_back.record(timing.read_back);
        let reported = timing.queued + timing.prepared + timing.called + timing.read_back;
        self.returned.record(round_trip.saturating_sub(reported));
    }
}

#[derive(AudioNodeCommon)]
pub(crate) struct AudioWorkletNode {
    channel_info: ChannelInfo,
    number_of_inputs: u32,
    number_of_outputs: u32,
    output_channel_count: Option<Vec<u8>>,
    params: Vec<Param>,
    processor: Box<dyn AudioWorkletProcessorHandle>,
    /// How long to wait for the processor to render one quantum.
    quantum_budget: Duration,
    /// Whether a processor which does not render a quantum within the budget has
    /// failed, which is the case for an offline rendering. A real-time rendering
    /// plays silence for the quantum and lets the processor catch up.
    fail_on_timeout: bool,
    /// <https://webaudio.github.io/web-audio-api/#active-source>
    ///
    /// The value that `process()` returned last, initially true. A processor whose
    /// flag is false is only called while one of its inputs is actively processing.
    active_source: bool,
    /// The reply of a quantum which was not rendered within the budget. No other
    /// quantum is requested until it arrives, and it is discarded when it does,
    /// since the quantum it was rendered for has already been played as silence.
    late_reply: Option<Receiver<AudioWorkletProcessReply>>,
    /// Whether the processor is gone or threw.
    failed: bool,
    statistics: Box<AudioWorkletNodeStatistics>,
}

impl Drop for AudioWorkletNode {
    fn drop(&mut self) {
        let statistics = &self.statistics;
        if statistics.requested == 0 || !log::log_enabled!(log::Level::Debug) {
            return;
        }
        log::debug!(
            "AudioWorkletNode statistics ({}, durations in microseconds): requested={} \
             rendered={} late={} skipped={} over_quantum={} | round_trip: {} | queued: {} | \
             prepared: {} | called: {} | read_back: {} | returned: {}",
            if self.fail_on_timeout {
                "offline"
            } else {
                "real-time"
            },
            statistics.requested,
            statistics.rendered,
            statistics.late,
            statistics.skipped,
            statistics.over_quantum,
            statistics.round_trip,
            statistics.queued,
            statistics.prepared,
            statistics.called,
            statistics.read_back,
            statistics.returned,
        );
    }
}

impl AudioWorkletNode {
    pub fn new(
        options: AudioWorkletNodeOptions,
        channel_info: ChannelInfo,
        is_offline: bool,
    ) -> Self {
        let params = options
            .params
            .iter()
            .map(|param_options| {
                let mut param = match param_options.rate {
                    ParamRate::ARate => Param::new(param_options.default_value),
                    ParamRate::KRate => Param::new_krate(param_options.default_value),
                };
                param.set_range((param_options.min_value, param_options.max_value));
                param
            })
            .collect();
        Self {
            channel_info,
            number_of_inputs: options.number_of_inputs,
            number_of_outputs: options.number_of_outputs,
            output_channel_count: options.output_channel_count,
            params,
            processor: options.processor,
            quantum_budget: if is_offline {
                OFFLINE_QUANTUM_BUDGET
            } else {
                REAL_TIME_QUANTUM_BUDGET
            },
            fail_on_timeout: is_offline,
            active_source: true,
            late_reply: None,
            failed: false,
            statistics: AudioWorkletNodeStatistics::new(),
        }
    }

    /// Compute the values of every parameter for this quantum.
    ///
    /// This has to happen for every quantum, including the ones for which the
    /// processor is not called, because the automation timelines are a function
    /// of time.
    fn compute_params(&mut self, info: &BlockInfo) -> Vec<Vec<f32>> {
        self.params
            .iter_mut()
            .map(|param| match param.rate() {
                ParamRate::KRate => {
                    param.update(info, Tick(0));
                    vec![param.value()]
                },
                ParamRate::ARate => (0..FRAMES_PER_BLOCK_USIZE)
                    .map(|tick| {
                        param.update(info, Tick(tick as u64));
                        param.value()
                    })
                    .collect(),
            })
            .collect()
    }

    /// <https://webaudio.github.io/web-audio-api/#dom-audioworkletnodeoptions-outputchannelcount>
    fn output_channel_counts(&self, inputs: &[Vec<Vec<f32>>]) -> Vec<u8> {
        if let Some(ref counts) = self.output_channel_count {
            return counts.clone();
        }
        if self.number_of_inputs == 1 && self.number_of_outputs == 1 {
            // The output follows the computed number of channels of the input.
            return vec![inputs[0].len().max(1) as u8];
        }
        vec![1; self.number_of_outputs as usize]
    }

    fn silence(output_channel_counts: &[u8]) -> Chunk {
        let mut chunk = Chunk::default();
        for count in output_channel_counts {
            chunk.blocks.push(Self::silent_block(*count));
        }
        chunk
    }

    /// A block of `channels` channels of silence, which stays recognizable as
    /// silence by the nodes it is handed to.
    fn silent_block(channels: u8) -> Block {
        let mut block = Block::default();
        block.mix(channels, ChannelInterpretation::Discrete);
        block
    }

    /// Whether the processor may be asked to render this quantum.
    fn processor_is_available(&mut self) -> bool {
        if self.failed {
            return false;
        }
        let Some(late_reply) = self.late_reply.as_ref() else {
            return true;
        };
        match late_reply.try_recv() {
            Ok(AudioWorkletProcessReply::Rendered { keep_alive, .. }) => {
                // The processor caught up. Whatever it rendered was for a quantum
                // which is over, the current one is requested anew.
                self.late_reply = None;
                self.active_source = keep_alive;
                true
            },
            Ok(AudioWorkletProcessReply::Failed) | Err(TryRecvError::Disconnected) => {
                self.late_reply = None;
                self.failed = true;
                self.active_source = false;
                false
            },
            // The processor is still busy with an earlier quantum.
            Err(TryRecvError::Empty) => {
                self.statistics.skipped += 1;
                false
            },
        }
    }
}

impl AudioNodeEngine for AudioWorkletNode {
    fn node_type(&self) -> AudioNodeType {
        AudioNodeType::AudioWorkletNode
    }

    fn process(&mut self, inputs: Chunk, info: &BlockInfo) -> Chunk {
        debug_assert!(inputs.len() == self.number_of_inputs as usize);

        let params = self.compute_params(info);
        let inputs: Vec<Vec<Vec<f32>>> = inputs
            .blocks
            .iter()
            .map(|block| {
                if block.is_silence() {
                    // Nothing is actively processing on this input.
                    return Vec::new();
                }
                (0..block.chan_count())
                    .map(|channel| block.data_chan(channel).to_vec())
                    .collect()
            })
            .collect();
        let output_channel_counts = self.output_channel_counts(&inputs);

        if !self.processor_is_available() {
            return Self::silence(&output_channel_counts);
        }

        // <https://webaudio.github.io/web-audio-api/#actively-processing>
        // An AudioWorkletNode is actively processing when its active source flag
        // is true or any AudioNode connected to one of its inputs is actively
        // processing. A node which is not actively processing outputs silence,
        // and its processor is not called, until one of its inputs is actively
        // processing again.
        let has_active_input = inputs.iter().any(|input| !input.is_empty());
        if !self.active_source && !has_active_input {
            return Self::silence(&output_channel_counts);
        }

        let (sender, receiver) = mpsc::channel();
        let sent_at = Instant::now();
        self.statistics.requested += 1;
        self.processor.process(
            AudioWorkletProcessRequest {
                frame: info.frame.0,
                time: info.time,
                inputs,
                output_channel_counts: output_channel_counts.clone(),
                params,
                sent_at,
            },
            sender,
        );

        let outputs = match receiver.recv_timeout(self.quantum_budget) {
            Ok(AudioWorkletProcessReply::Rendered {
                outputs,
                keep_alive,
                timing,
            }) => {
                self.statistics.record_rendered(
                    sent_at.elapsed(),
                    &timing,
                    Duration::from_secs_f64(
                        FRAMES_PER_BLOCK_USIZE as f64 / info.sample_rate as f64,
                    ),
                );
                // Set processor's active source flag to ToBoolean(callResult).
                self.active_source = keep_alive;
                outputs
            },
            Ok(AudioWorkletProcessReply::Failed) | Err(RecvTimeoutError::Disconnected) => {
                self.failed = true;
                self.active_source = false;
                return Self::silence(&output_channel_counts);
            },
            Err(RecvTimeoutError::Timeout) if self.fail_on_timeout => {
                // Whatever the processor still renders is discarded along with
                // the receiver.
                self.failed = true;
                self.active_source = false;
                self.processor.timed_out();
                return Self::silence(&output_channel_counts);
            },
            Err(RecvTimeoutError::Timeout) => {
                self.statistics.late += 1;
                self.late_reply = Some(receiver);
                return Self::silence(&output_channel_counts);
            },
        };

        let mut chunk = Chunk::default();
        for (index, count) in output_channel_counts.iter().enumerate() {
            let channels = outputs.get(index).map(Vec::as_slice).unwrap_or_default();
            let is_silent = channels.iter().all(|channel| {
                channel.len() != FRAMES_PER_BLOCK_USIZE ||
                    channel.iter().all(|sample| *sample == 0.)
            });
            if is_silent {
                chunk.blocks.push(Self::silent_block(*count));
                continue;
            }
            let mut block = Block::empty();
            for channel in 0..*count as usize {
                match channels.get(channel) {
                    Some(samples) if samples.len() == FRAMES_PER_BLOCK_USIZE => {
                        block.push_chan(samples)
                    },
                    _ => block.push_chan(&[0.; FRAMES_PER_BLOCK_USIZE]),
                }
            }
            chunk.blocks.push(block);
        }
        chunk
    }

    fn input_count(&self) -> u32 {
        self.number_of_inputs
    }

    fn output_count(&self) -> u32 {
        self.number_of_outputs
    }

    fn get_param(&mut self, id: ParamType) -> &mut Param {
        match id {
            ParamType::Worklet(index) => &mut self.params[index as usize],
            _ => panic!("Unknown param {:?} for AudioWorkletNode", id),
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}
