/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/webcodecs/#videodecoder-interface

[Exposed=(Window,DedicatedWorker), SecureContext, Pref="dom_webcodecs_enabled"]
interface VideoDecoder : EventTarget {
  constructor(VideoDecoderInit init);

  readonly attribute CodecState state;
  readonly attribute unsigned long decodeQueueSize;
  attribute EventHandler ondequeue;

  [Throws] undefined configure(VideoDecoderConfig config);
  [Throws] undefined decode(EncodedVideoChunk chunk);
  [NewObject] Promise<undefined> flush();
  [Throws] undefined reset();
  [Throws] undefined close();

  [NewObject] static Promise<VideoDecoderSupport> isConfigSupported(VideoDecoderConfig config);
};

dictionary VideoDecoderInit {
  required VideoFrameOutputCallback output;
  required WebCodecsErrorCallback error;
};

callback VideoFrameOutputCallback = undefined(VideoFrame output);

dictionary VideoDecoderSupport {
  boolean supported;
  VideoDecoderConfig config;
};

dictionary VideoDecoderConfig {
  required DOMString codec;
  BufferSource description;
  [EnforceRange] unsigned long codedWidth;
  [EnforceRange] unsigned long codedHeight;
  [EnforceRange] unsigned long displayAspectWidth;
  [EnforceRange] unsigned long displayAspectHeight;
  VideoColorSpaceInit colorSpace;
  HardwareAcceleration hardwareAcceleration = "no-preference";
  boolean optimizeForLatency;
  double rotation = 0;
  boolean flip = false;
};

enum HardwareAcceleration {
  "no-preference",
  "prefer-hardware",
  "prefer-software",
};

// https://w3c.github.io/webcodecs/#enumdef-codecstate
enum CodecState {
  "unconfigured",
  "configured",
  "closed"
};

// https://w3c.github.io/webcodecs/#callbackdef-webcodecserrorcallback
callback WebCodecsErrorCallback = undefined(DOMException error);
