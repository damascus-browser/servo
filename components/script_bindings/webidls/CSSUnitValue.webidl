/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.css-houdini.org/css-typed-om-1/#simple-numeric
[Exposed=Window, Pref="dom_scroll_driven_animations_enabled"]
interface CSSUnitValue : CSSNumericValue {
  [Throws] constructor(double value, USVString unit);
  attribute double value;
  readonly attribute USVString unit;
};
