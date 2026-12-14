/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/webcodecs/#videoframe-interface

// The specification declares two constructor overloads,
//   constructor(CanvasImageSource image, optional VideoFrameInit init = {});
//   constructor(AllowSharedBufferSource data, VideoFrameBufferInit init);
// which are expressed here as a single constructor taking a union, because the
// two overloads are only distinguishable by the type of their first argument.
// The members that are required by VideoFrameBufferInit are checked by the
// implementation when the first argument is a buffer.
typedef (CanvasImageSource or VideoFrame or BufferSource) VideoFrameSource;

[Exposed=(Window,DedicatedWorker), Pref="dom_webcodecs_enabled"]
interface VideoFrame {
  [Throws] constructor(VideoFrameSource source, optional VideoFrameConstructorInit init = {});

  readonly attribute VideoPixelFormat? format;
  readonly attribute unsigned long codedWidth;
  readonly attribute unsigned long codedHeight;
  readonly attribute DOMRectReadOnly? codedRect;
  readonly attribute DOMRectReadOnly? visibleRect;
  readonly attribute double rotation;
  readonly attribute boolean flip;
  readonly attribute unsigned long displayWidth;
  readonly attribute unsigned long displayHeight;
  readonly attribute unsigned long long? duration;  // microseconds
  readonly attribute long long timestamp;           // microseconds
  readonly attribute VideoColorSpace colorSpace;

  [Throws] VideoFrameMetadata metadata();

  [Throws] unsigned long allocationSize(optional VideoFrameCopyToOptions options = {});
  [NewObject] Promise<sequence<PlaneLayout>> copyTo(
      BufferSource destination,
      optional VideoFrameCopyToOptions options = {});
  [Throws] VideoFrame clone();
  undefined close();
};

// The union of VideoFrameInit and VideoFrameBufferInit.
dictionary VideoFrameConstructorInit {
  // VideoFrameInit and VideoFrameBufferInit
  [EnforceRange] unsigned long long duration;  // microseconds
  [EnforceRange] long long timestamp;          // microseconds
  DOMRectInit visibleRect;
  double rotation = 0;
  boolean flip = false;
  [EnforceRange] unsigned long displayWidth;
  [EnforceRange] unsigned long displayHeight;
  VideoFrameMetadata metadata;

  // VideoFrameInit
  AlphaOption alpha = "keep";

  // VideoFrameBufferInit
  VideoPixelFormat format;
  [EnforceRange] unsigned long codedWidth;
  [EnforceRange] unsigned long codedHeight;
  sequence<PlaneLayout> layout;
  VideoColorSpaceInit colorSpace;
};

dictionary VideoFrameMetadata {
  // Possible members are recorded in the VideoFrame Metadata Registry.
};

dictionary VideoFrameCopyToOptions {
  DOMRectInit rect;
  sequence<PlaneLayout> layout;
  VideoPixelFormat format;
  PredefinedColorSpace colorSpace;
};

dictionary PlaneLayout {
  required [EnforceRange] unsigned long offset;
  required [EnforceRange] unsigned long stride;
};

enum AlphaOption {
  "keep",
  "discard",
};

enum VideoPixelFormat {
  // 4:2:0 Y, U, V
  "I420",
  // 4:2:0 Y, U, V, A
  "I420A",
  // 4:2:2 Y, U, V
  "I422",
  // 4:4:4 Y, U, V
  "I444",
  // 4:2:0 Y, UV
  "NV12",
  // 4:4:4 RGBA
  "RGBA",
  // 4:4:4 RGBX (opaque)
  "RGBX",
  // 4:4:4 BGRA
  "BGRA",
  // 4:4:4 BGRX (opaque)
  "BGRX",
};
