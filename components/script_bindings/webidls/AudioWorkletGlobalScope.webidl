/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
/*
 * The origin of this IDL file is
 * https://webaudio.github.io/web-audio-api/#AudioWorkletGlobalScope
 */

callback AudioWorkletProcessorConstructor = AudioWorkletProcessor (object options);

[Global=(Worklet,AudioWorklet), Exposed=AudioWorklet, Pref="dom_audioworklet_enabled"]
interface AudioWorkletGlobalScope : WorkletGlobalScope {
  [Throws] undefined registerProcessor(DOMString name,
                                       AudioWorkletProcessorConstructor processorCtor);
  readonly attribute unsigned long long currentFrame;
  readonly attribute double currentTime;
  readonly attribute float sampleRate;
  // readonly attribute unsigned long renderQuantumSize;
  // readonly attribute MessagePort port;
};
