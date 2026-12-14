/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/webcodecs/#audioencoder-interface

[Exposed=(Window,DedicatedWorker), SecureContext, Pref="dom_webcodecs_enabled"]
interface AudioEncoder : EventTarget {
  constructor(AudioEncoderInit init);

  readonly attribute CodecState state;
  readonly attribute unsigned long encodeQueueSize;
  attribute EventHandler ondequeue;

  [Throws] undefined configure(AudioEncoderConfig config);
  [Throws] undefined encode(AudioData data);
  [NewObject] Promise<undefined> flush();
  [Throws] undefined reset();
  [Throws] undefined close();

  [NewObject] static Promise<AudioEncoderSupport> isConfigSupported(AudioEncoderConfig config);
};

dictionary AudioEncoderInit {
  required EncodedAudioChunkOutputCallback output;
  required WebCodecsErrorCallback error;
};

callback EncodedAudioChunkOutputCallback =
    undefined (EncodedAudioChunk output,
               optional EncodedAudioChunkMetadata metadata = {});

dictionary EncodedAudioChunkMetadata {
  AudioDecoderConfig decoderConfig;
};

dictionary AudioEncoderSupport {
  boolean supported;
  AudioEncoderConfig config;
};

dictionary AudioEncoderConfig {
  required DOMString codec;
  required [EnforceRange] unsigned long sampleRate;
  required [EnforceRange] unsigned long numberOfChannels;
  [EnforceRange] unsigned long long bitrate;
  AudioEncoderBitrateMode bitrateMode = "variable";

  // https://w3c.github.io/webcodecs/opus_codec_registration.html#opus-encoder-config
  OpusEncoderConfig opus;
};

// This is the BitrateMode enumeration of MediaStream Recording
// (https://w3c.github.io/mediacapture-record/#bitratemode), under a name of its own so that
// it does not depend on an implementation of that specification.
enum AudioEncoderBitrateMode {
  "constant",
  "variable",
};

// https://w3c.github.io/webcodecs/opus_codec_registration.html#opus-encoder-config
dictionary OpusEncoderConfig {
  OpusBitstreamFormat format = "opus";
  [EnforceRange] unsigned long long frameDuration = 20000;
  [EnforceRange] unsigned long complexity;
  [EnforceRange] unsigned long packetlossperc = 0;
  boolean useinbandfec = false;
  boolean usedtx = false;
};

enum OpusBitstreamFormat {
  "opus",
  "ogg",
};
