/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/web-animations-1/#animationtimeline
[Exposed=Window]
interface AnimationTimeline {
  // <https://drafts.csswg.org/web-animations-2/#the-animationtimeline-interface>
  // The current time of a progress-based timeline is a percentage.
  readonly attribute CSSNumberish? currentTime;
  [Pref="dom_scroll_driven_animations_enabled"]
  readonly attribute CSSNumberish? duration;
};
