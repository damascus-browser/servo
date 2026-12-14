/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/mediacapture-record/#mediarecorder-api

[Exposed=Window, Pref="dom_mediarecorder_enabled"]
interface MediaRecorder : EventTarget {
  [Throws] constructor(MediaStream stream, optional MediaRecorderOptions options = {});
  readonly attribute MediaStream stream;
  readonly attribute DOMString mimeType;
  readonly attribute RecordingState state;
  attribute EventHandler onstart;
  attribute EventHandler onstop;
  attribute EventHandler ondataavailable;
  attribute EventHandler onpause;
  attribute EventHandler onresume;
  attribute EventHandler onerror;
  readonly attribute unsigned long videoBitsPerSecond;
  readonly attribute unsigned long audioBitsPerSecond;
  readonly attribute BitrateMode audioBitrateMode;

  [Throws] undefined start(optional unsigned long timeslice);
  undefined stop();
  [Throws] undefined pause();
  [Throws] undefined resume();
  [Throws] undefined requestData();

  static boolean isTypeSupported(DOMString type);
};

// https://w3c.github.io/mediacapture-record/#mediarecorderoptions-section
dictionary MediaRecorderOptions {
  DOMString mimeType = "";
  unsigned long audioBitsPerSecond;
  unsigned long videoBitsPerSecond;
  unsigned long bitsPerSecond;
  BitrateMode audioBitrateMode = "variable";
  DOMHighResTimeStamp videoKeyFrameIntervalDuration;
  unsigned long videoKeyFrameIntervalCount;
};

// https://w3c.github.io/mediacapture-record/#bitratemode
enum BitrateMode {
  "constant",
  "variable"
};

// https://w3c.github.io/mediacapture-record/#recordingstate
enum RecordingState {
  "inactive",
  "recording",
  "paused"
};
