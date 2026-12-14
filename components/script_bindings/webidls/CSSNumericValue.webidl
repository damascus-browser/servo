/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.css-houdini.org/css-typed-om-1/#numeric-value
//
// Only the part of the interface that scroll-driven animations need is implemented:
// numeric values can be created, read and serialized, but the arithmetic and conversion
// methods of CSS Typed OM are not available. `CSSStyleValue` is not exposed to `Window`
// yet, so it is not part of the inheritance chain here.
[Exposed=Window, Pref="dom_scroll_driven_animations_enabled"]
interface CSSNumericValue {
  stringifier;
};

typedef (double or CSSNumericValue) CSSNumberish;
