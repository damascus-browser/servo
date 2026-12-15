/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/css-view-transitions-1/#api

callback ViewTransitionUpdateCallback = Promise<any> ();

// https://drafts.csswg.org/css-view-transitions-1/#viewtransition
[Exposed=Window, Pref="dom_view_transitions_enabled"]
interface ViewTransition {
  readonly attribute Promise<undefined> updateCallbackDone;
  readonly attribute Promise<undefined> ready;
  readonly attribute Promise<undefined> finished;
  undefined skipTransition();
};

// https://drafts.csswg.org/css-view-transitions-1/#additions-to-document-api
partial interface Document {
  [Pref="dom_view_transitions_enabled"]
  ViewTransition startViewTransition(optional ViewTransitionUpdateCallback updateCallback);
};
