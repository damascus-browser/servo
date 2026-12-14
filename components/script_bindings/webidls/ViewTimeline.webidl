/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/scroll-animations-1/#viewtimeline-interface

dictionary ViewTimelineOptions {
  Element subject;
  ScrollAxis axis = "block";
  // The specification also allows `CSSKeywordValue` in the sequence, which is not
  // implemented. The keyword `auto` can be given with the string form.
  (DOMString or sequence<CSSNumericValue>) inset = "auto";
};

[Exposed=Window, Pref="dom_scroll_driven_animations_enabled"]
interface ViewTimeline : ScrollTimeline {
  [Throws] constructor(optional ViewTimelineOptions options = {});
  readonly attribute Element? subject;
  readonly attribute CSSNumericValue? startOffset;
  readonly attribute CSSNumericValue? endOffset;
};
