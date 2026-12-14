/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/webcodecs/#video-color-space-interface

[Exposed=(Window,DedicatedWorker), Pref="dom_webcodecs_enabled"]
interface VideoColorSpace {
  [Throws] constructor(optional VideoColorSpaceInit init = {});

  readonly attribute VideoColorPrimaries? primaries;
  readonly attribute VideoTransferCharacteristics? transfer;
  readonly attribute VideoMatrixCoefficients? matrix;
  readonly attribute boolean? fullRange;

  [Default] object toJSON();
};

// The enumeration members are declared as strings, because the bindings generator does not
// support nullable enumerations in dictionaries. The implementation converts them to
// VideoColorPrimaries, VideoTransferCharacteristics and VideoMatrixCoefficients, throwing a
// TypeError for any other value, as the conversion to the enumeration type would.
dictionary VideoColorSpaceInit {
  DOMString? primaries = null;
  DOMString? transfer = null;
  DOMString? matrix = null;
  boolean? fullRange = null;
};

enum VideoColorPrimaries {
  "bt709",
  "bt470bg",
  "smpte170m",
  "bt2020",
  "smpte432",
};

enum VideoTransferCharacteristics {
  "bt709",
  "smpte170m",
  "iec61966-2-1",
  "linear",
  "pq",
  "hlg",
};

enum VideoMatrixCoefficients {
  "rgb",
  "bt709",
  "bt470bg",
  "smpte170m",
  "bt2020-ncl",
};
