/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/webcodecs/#videoencoder-interface

[Exposed=(Window,DedicatedWorker), SecureContext, Pref="dom_webcodecs_enabled"]
interface VideoEncoder : EventTarget {
  constructor(VideoEncoderInit init);

  readonly attribute CodecState state;
  readonly attribute unsigned long encodeQueueSize;
  attribute EventHandler ondequeue;

  [Throws] undefined configure(VideoEncoderConfig config);
  [Throws] undefined encode(VideoFrame frame, optional VideoEncoderEncodeOptions options = {});
  [NewObject] Promise<undefined> flush();
  [Throws] undefined reset();
  [Throws] undefined close();

  [NewObject] static Promise<VideoEncoderSupport> isConfigSupported(VideoEncoderConfig config);
};

dictionary VideoEncoderInit {
  required EncodedVideoChunkOutputCallback output;
  required WebCodecsErrorCallback error;
};

callback EncodedVideoChunkOutputCallback =
    undefined (EncodedVideoChunk chunk,
               optional EncodedVideoChunkMetadata metadata = {});

dictionary EncodedVideoChunkMetadata {
  VideoDecoderConfig decoderConfig;
  SvcOutputMetadata svc;
  BufferSource alphaSideData;
};

dictionary SvcOutputMetadata {
  unsigned long temporalLayerId;
};

dictionary VideoEncoderSupport {
  boolean supported;
  VideoEncoderConfig config;
};

dictionary VideoEncoderConfig {
  required DOMString codec;
  required [EnforceRange] unsigned long width;
  required [EnforceRange] unsigned long height;
  [EnforceRange] unsigned long displayWidth;
  [EnforceRange] unsigned long displayHeight;
  [EnforceRange] unsigned long long bitrate;
  double framerate;
  HardwareAcceleration hardwareAcceleration = "no-preference";
  AlphaOption alpha = "discard";
  DOMString scalabilityMode;
  VideoEncoderBitrateMode bitrateMode = "variable";
  LatencyMode latencyMode = "quality";
  DOMString contentHint;

  // https://w3c.github.io/webcodecs/avc_codec_registration.html#avc-encoder-config
  AvcEncoderConfig avc;
};

// https://w3c.github.io/webcodecs/avc_codec_registration.html#avc-encoder-config
dictionary AvcEncoderConfig {
  AvcBitstreamFormat format = "avc";
};

enum AvcBitstreamFormat {
  "annexb",
  "avc",
};

enum LatencyMode {
  "quality",
  "realtime"
};

enum VideoEncoderBitrateMode {
  "constant",
  "variable",
  "quantizer"
};

dictionary VideoEncoderEncodeOptions {
  boolean keyFrame = false;
};
