/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Same-document view transitions, from
//! <https://drafts.csswg.org/css-view-transitions-1/>.
//!
//! The pseudo-element tree of a transition is made of real elements, in a user agent shadow
//! tree attached to the document element. Each of these elements implements one of the
//! `::view-transition*` pseudo-elements, which is how the selectors of the page and of the
//! user agent stylesheet reach them, and they are laid out and animated like any other
//! element. The images of the captured elements are WebRender snapshots of the stacking
//! contexts of those elements, see `DisplayListBuilder` in the layout crate.

use std::cell::{Cell, RefCell};
use std::fmt::Write;

use cssparser::serialize_identifier;
use dom_struct::dom_struct;
use euclid::default::Transform3D;
use html5ever::{LocalName, QualName, local_name, ns};
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use layout_api::{
    QueryMsg, ReflowPhasesRun, ViewTransitionCaptures, ViewTransitionCoverImage,
    ViewTransitionElement, ViewTransitionImage,
};
use paint_api::ImageUpdate;
use rustc_hash::{FxHashMap, FxHashSet};
use script_bindings::callback::{ExceptionHandling, RootedCallback, TracedCallback};
use script_bindings::cell::DomRefCell;
use script_bindings::error::Error;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::{Dom, DomRoot};
use script_bindings::str::DOMString;
use servo_base::Epoch;
use style::Atom;
use style::dom::OpaqueNode;
use style::properties::{ComputedValues, LonghandId, PropertyDeclarationId};
use style::selector_parser::{PseudoElement, PtName};
use webrender_api::ImageKey;

use crate::dom::bindings::codegen::Bindings::DocumentBinding::{
    DocumentMethods, DocumentVisibilityState,
};
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::ShadowRootBinding::{
    ShadowRootMode, SlotAssignmentMode,
};
use crate::dom::bindings::codegen::Bindings::ViewTransitionBinding::{
    ViewTransitionMethods, ViewTransitionUpdateCallback,
};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::document::{Document, RenderingUpdateReason};
use crate::dom::element::element::Element;
use crate::dom::element::{CustomElementCreationMode, ElementCreator};
use crate::dom::html::document_metadata::htmlstyleelement::HTMLStyleElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeDamage, from_untrusted_node_address};
use crate::dom::promise::Promise;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::dom::shadowroot::shadowroot::{IsUserAgentWidget, ShadowRoot};
use crate::dom::{RootedPromise, TracedPromise};
use crate::realms::enter_auto_realm;

/// How long to wait for the renderer to say that it has rendered the frame which captures
/// the old state of a transition, before giving up on the transition. Nothing is rendered
/// at all when the window of a document is occluded, for instance.
const CAPTURE_TIMEOUT_MS: i64 = 2000;

/// How long to wait for the promise of an update callback to settle before skipping the
/// transition, as the rendering of the document is suppressed during that time. See
/// <https://drafts.csswg.org/css-view-transitions-1/#skip-a-transition-after-a-timeout>.
const UPDATE_CALLBACK_TIMEOUT_MS: i64 = 4000;

/// The longest side of a captured image in device pixels, which is the largest surface that
/// WebRender renders (its `MAX_SURFACE_SIZE`). It scales a larger element down to that.
const MAX_IMAGE_SIDE: f32 = 4096.;

/// How many times the area of the snapshot containing block the images of one state of a
/// transition can cover together. The images are textures of four bytes for each device
/// pixel that the renderer keeps for as long as the transition lasts, and a page decides how
/// many elements it names and how large they are. The budget is never less than one image
/// of [`MAX_IMAGE_SIDE`] squared, which is 64 MB.
const IMAGE_AREA_BUDGET_IN_VIEWPORTS: f64 = 8.;

/// <https://drafts.csswg.org/css-view-transitions-1/#viewtransition-phase>
#[derive(Clone, Copy, Debug, Eq, MallocSizeOf, Ord, PartialEq, PartialOrd)]
enum Phase {
    PendingCapture,
    UpdateCallbackCalled,
    Animating,
    Done,
}

/// Where a transition is in capturing the images of one of its two states.
#[derive(Clone, Copy, Debug, MallocSizeOf, PartialEq)]
enum CaptureState {
    /// Nothing was done to capture the images.
    NotStarted,
    /// The elements to capture are known to layout, which captures them in the display list
    /// of the rendering update that is in progress.
    WaitingForDisplayList,
    /// Waiting for the renderer to render the display list of this epoch, which is when the
    /// images exist.
    WaitingForEpoch(Epoch),
    /// The images exist, or are no longer waited for.
    Captured,
}

/// Why a transition is skipped: the reason that its ready promise is rejected with.
enum SkipReason<'a> {
    Error(Error),
    Value(HandleValue<'a>),
}

/// The computed values of an element that its `::view-transition-group()` takes on, as CSS
/// text. See <https://drafts.csswg.org/css-view-transitions-1/#captured-element>.
#[derive(Clone, Default, MallocSizeOf, PartialEq)]
struct CapturedStyle {
    writing_mode: String,
    direction: String,
    text_orientation: String,
    mix_blend_mode: String,
    backdrop_filter: String,
    color_scheme: String,
}

impl CapturedStyle {
    fn new(style: &ComputedValues) -> Self {
        let value =
            |longhand| style.computed_value_to_string(PropertyDeclarationId::Longhand(longhand));
        Self {
            writing_mode: value(LonghandId::WritingMode),
            direction: value(LonghandId::Direction),
            text_orientation: value(LonghandId::TextOrientation),
            mix_blend_mode: value(LonghandId::MixBlendMode),
            backdrop_filter: value(LonghandId::BackdropFilter),
            color_scheme: value(LonghandId::ColorScheme),
        }
    }
}

/// The size and position of a captured element, and the styles that go with them.
#[derive(Clone, MallocSizeOf, PartialEq)]
struct CapturedGeometry {
    width: f32,
    height: f32,
    /// A transform that maps the border box of the element from the origin of the snapshot
    /// containing block to where it is seen, as the arguments of `matrix3d()`.
    transform: [f32; 16],
    style: CapturedStyle,
}

impl CapturedGeometry {
    fn new(element: &ViewTransitionElement) -> Self {
        Self {
            width: element.width,
            height: element.height,
            transform: element.transform,
            style: CapturedStyle::new(&element.style),
        }
    }

    /// The value of the `transform` property that has the effect of [`Self::transform`]
    /// on a box of this size. The transform of the property is relative to the middle of
    /// the box (the user agent stylesheet does not set `transform-origin`), while
    /// [`Self::transform`] is relative to its top left corner.
    fn transform_property_value(&self) -> String {
        let (x, y) = (self.width / 2., self.height / 2.);
        let transform = Transform3D::translation(x, y, 0.)
            .then(&Transform3D::from_array(self.transform))
            .then(&Transform3D::translation(-x, -y, 0.));
        let mut value = String::from("matrix3d(");
        for (index, component) in transform.to_array().iter().enumerate() {
            if index != 0 {
                value.push_str(", ");
            }
            let _ = write!(value, "{component}");
        }
        value.push(')');
        value
    }
}

/// A rendered element with a view transition name: what layout knows about it, and its node.
struct NamedElement {
    layout: ViewTransitionElement,
    node: DomRoot<Node>,
}

/// The rendered elements of a document that have a view transition name, in the order that
/// their `::view-transition-group()` pseudo-elements go in.
struct NamedElements {
    /// <https://drafts.csswg.org/css-view-transitions-1/#snapshot-containing-block>
    snapshot_containing_block_size: (f32, f32),
    elements: Vec<NamedElement>,
}

/// <https://drafts.csswg.org/css-view-transitions-1/#captured-element>
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct CapturedElement {
    /// The view transition name of this element.
    #[no_trace]
    name: Atom,
    /// The "old image", along with the "old width" and the "old height".
    #[no_trace]
    old_image: Option<ViewTransitionImage>,
    /// The "old transform", the "old writing-mode" and the like.
    #[no_trace]
    old_geometry: Option<CapturedGeometry>,
    /// The "new element".
    new_element: Option<Dom<Element>>,
    /// The image that the renderer keeps up to date with what the "new element" looks like.
    #[no_trace]
    new_image_key: Option<ImageKey>,
    /// The element that is the `::view-transition-new()` of this captured element.
    new_pseudo_element: Option<Dom<Element>>,
}

/// The state that a [`Document`] has for its view transitions. See
/// <https://drafts.csswg.org/css-view-transitions-1/#additions-to-document>.
#[derive(Default, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct DocumentViewTransitions {
    /// <https://drafts.csswg.org/css-view-transitions-1/#document-active-view-transition>
    active: MutNullableDom<ViewTransition>,
    /// <https://drafts.csswg.org/css-view-transitions-1/#document-rendering-suppression-for-view-transitions>
    rendering_suppressed: Cell<bool>,
    /// <https://drafts.csswg.org/css-view-transitions-1/#document-update-callback-queue>
    update_callback_queue: DomRefCell<Vec<Dom<ViewTransition>>>,
    /// The user agent shadow tree of the document element which holds the pseudo-element
    /// tree of the active view transition. It is made for the first transition of the
    /// document and is kept, without the pseudo-element tree, after that.
    shadow_root: MutNullableDom<ShadowRoot>,
    /// The images of finished transitions, which are deleted once the renderer no longer
    /// has a display list which uses them. Each is here with the epoch of the first
    /// display list made without it, once there is one.
    #[no_trace]
    images_to_delete: RefCell<Vec<(Option<Epoch>, ImageKey)>>,
    /// Whether the rendering updates of the document are something to hear about: either
    /// a transition is waiting for its old state to be captured in a display list, or
    /// there are images to delete. This is false for a document without view transitions.
    watching_rendering_updates: Cell<bool>,
    /// The epoch of the latest display list made while a transition animates, until the
    /// renderer has rendered it.
    ///
    /// An image item inside of an offscreen surface, which is what the pseudo-elements of a
    /// transition are, shows what its WebRender snapshot was in the frame before: nothing
    /// makes the renderer draw the snapshot before the surface which reads it. And the
    /// renderer only makes a frame for a change. So the last display list of a series would
    /// leave the images of the new state one frame behind the document, forever if nothing
    /// else changes. Such a display list is sent once more when it has been rendered.
    #[no_trace]
    live_images_epoch: Cell<Option<Epoch>>,
    /// Whether the display list being made is the one sent once more for
    /// [`Self::live_images_epoch`], which is not itself sent again.
    refreshing_live_images: Cell<bool>,
}

impl DocumentViewTransitions {
    #[inline]
    pub(crate) fn needs_notification_of_rendering_updates(&self) -> bool {
        self.watching_rendering_updates.get()
    }
}

/// <https://drafts.csswg.org/css-view-transitions-1/#viewtransition>
#[dom_struct]
pub(crate) struct ViewTransition {
    reflector_: Reflector,
    document: Dom<Document>,
    /// <https://drafts.csswg.org/css-view-transitions-1/#viewtransition-update-callback>
    update_callback: Option<TracedCallback<ViewTransitionUpdateCallback>>,
    /// <https://drafts.csswg.org/css-view-transitions-1/#viewtransition-update-callback-done-promise>
    update_callback_done: TracedPromise,
    /// <https://drafts.csswg.org/css-view-transitions-1/#viewtransition-ready-promise>
    ready: TracedPromise,
    /// <https://drafts.csswg.org/css-view-transitions-1/#viewtransition-finished-promise>
    finished: TracedPromise,
    /// <https://drafts.csswg.org/css-view-transitions-1/#viewtransition-phase>
    #[no_trace]
    phase: Cell<Phase>,
    /// Where this transition is in capturing the images of its old state.
    #[no_trace]
    capture_state: Cell<CaptureState>,
    /// Where this transition is in capturing the images of its new state for the first
    /// time, which starts when its update callback is done. The pseudo-element tree is
    /// only shown once these images exist, see [`Self::activate`].
    #[no_trace]
    new_capture_state: Cell<CaptureState>,
    /// <https://drafts.csswg.org/css-view-transitions-1/#viewtransition-initial-snapshot-containing-block-size>
    initial_snapshot_containing_block_size: Cell<(f32, f32)>,
    /// <https://drafts.csswg.org/css-view-transitions-1/#viewtransition-named-elements>,
    /// in the order of the `::view-transition-group()` pseudo-elements.
    named_elements: DomRefCell<Vec<CapturedElement>>,
    /// <https://drafts.csswg.org/css-view-transitions-1/#viewtransition-transition-root-pseudo-element>
    transition_root: MutNullableDom<Element>,
    /// The `<style>` element which stands for the rules that this transition has in the
    /// <https://drafts.csswg.org/css-view-transitions-1/#document-dynamic-view-transition-style-sheet>.
    style_element: MutNullableDom<Element>,
    /// The text of [`Self::style_element`].
    dynamic_style: RefCell<String>,
    /// The nodes of the pseudo-element tree, which are the ones whose animations keep this
    /// transition going.
    #[no_trace]
    pseudo_element_nodes: RefCell<FxHashSet<OpaqueNode>>,
}

/// Reacts to the promise that the update callback of a transition returns. See
/// <https://drafts.csswg.org/css-view-transitions-1/#call-the-update-callback>.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct UpdateCallbackHandler {
    transition: Dom<ViewTransition>,
    is_rejection: bool,
}

impl Callback for UpdateCallbackHandler {
    fn callback(&self, cx: &mut CurrentRealm, reason: HandleValue) {
        if !self.is_rejection {
            // > Let fulfillSteps be to following steps:
            // > 1. Resolve transition’s update callback done promise with undefined.
            self.transition.update_callback_done.resolve_native(cx, &());
            // > 2. Activate transition.
            self.transition.activate(cx);
            return;
        }

        // > Let rejectSteps be the following steps given reason:
        // > 1. Reject transition’s update callback done promise with reason.
        self.transition.update_callback_done.reject(cx, reason);
        // > 2. If transition’s phase is "done", then return.
        if self.transition.phase.get() == Phase::Done {
            return;
        }
        // > 3. Mark as handled transition’s ready promise.
        self.transition.ready.set_promise_is_handled(cx);
        // > 4. Skip the view transition transition with reason.
        self.transition.skip(cx, SkipReason::Value(reason));
    }
}

/// Settles the finished promise of a skipped transition like its update callback done
/// promise. See <https://drafts.csswg.org/css-view-transitions-1/#skip-the-view-transition>.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct FinishedHandler {
    transition: Dom<ViewTransition>,
    is_rejection: bool,
}

impl Callback for FinishedHandler {
    fn callback(&self, cx: &mut CurrentRealm, reason: HandleValue) {
        if self.is_rejection {
            self.transition.finished.reject(cx, reason);
        } else {
            self.transition.finished.resolve_native(cx, &());
        }
    }
}

impl ViewTransition {
    fn new(
        cx: &mut JSContext,
        document: &Document,
        update_callback: Option<RootedCallback<ViewTransitionUpdateCallback>>,
    ) -> DomRoot<Self> {
        let global = document.global();
        let update_callback_done = Promise::new(cx, &global);
        let ready = Promise::new(cx, &global);
        let finished = Promise::new(cx, &global);
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                document: Dom::from_ref(document),
                update_callback: update_callback.map(|callback| callback.to_traced()),
                update_callback_done: update_callback_done.to_traced(),
                ready: ready.to_traced(),
                finished: finished.to_traced(),
                phase: Cell::new(Phase::PendingCapture),
                capture_state: Cell::new(CaptureState::NotStarted),
                new_capture_state: Cell::new(CaptureState::NotStarted),
                initial_snapshot_containing_block_size: Cell::new((0., 0.)),
                named_elements: Default::default(),
                transition_root: Default::default(),
                style_element: Default::default(),
                dynamic_style: Default::default(),
                pseudo_element_nodes: Default::default(),
            }),
            &*global,
        )
    }

    fn state(&self) -> &DocumentViewTransitions {
        self.document.view_transitions()
    }

    /// Bring style and layout up to date, and find the elements that have a view transition
    /// name, in the order that their `::view-transition-group()` pseudo-elements go in.
    ///
    /// This is `None` for a document that is not fully active, which has no layout to bring
    /// up to date. The elements of the pseudo-element tree itself never take part in a
    /// transition.
    #[expect(unsafe_code)]
    fn query_elements(&self, cx: &mut JSContext) -> Option<NamedElements> {
        // `Window::reflow` does nothing for a document that is not fully active, and layout
        // would then answer from the fragment tree of an earlier reflow, whose nodes may be
        // gone.
        if !self.document.is_fully_active() {
            return None;
        }
        let window = self.document.window();
        window.layout_reflow(cx, QueryMsg::BoxArea);
        let queried = window.layout().query_view_transition_elements();
        let elements = queried
            .elements
            .into_iter()
            .filter_map(|layout| {
                // SAFETY: The reflow right above ran, as the document is fully active, so
                // the fragment tree that these addresses are from is the one of the DOM as
                // it is now. Its nodes are all in the document, and nothing has run since
                // that could have removed one of them. The nodes are rooted from here on.
                let node = unsafe { from_untrusted_node_address(layout.node) };
                (!node.is_in_ua_widget()).then_some(NamedElement { layout, node })
            })
            .collect();
        Some(NamedElements {
            snapshot_containing_block_size: queried.snapshot_containing_block_size,
            elements,
        })
    }

    /// Whether images of the given sizes in CSS pixels, for one state of this transition, are
    /// more than a transition gets to keep in the renderer. See
    /// [`IMAGE_AREA_BUDGET_IN_VIEWPORTS`].
    fn exceeds_image_budget(
        &self,
        sizes: impl Iterator<Item = (f32, f32)>,
        snapshot_containing_block_size: (f32, f32),
    ) -> bool {
        let scale = self.document.window().device_pixel_ratio().get();
        let area = |(width, height): (f32, f32)| {
            let side = |length: f32| f64::from((length * scale).clamp(0., MAX_IMAGE_SIDE));
            side(width) * side(height)
        };
        let budget = (IMAGE_AREA_BUDGET_IN_VIEWPORTS * area(snapshot_containing_block_size))
            .max(f64::from(MAX_IMAGE_SIDE * MAX_IMAGE_SIDE));
        sizes.map(area).sum::<f64>() > budget
    }

    /// Ask the renderer for the images that the given keys are for.
    fn add_snapshot_images(&self, image_keys: impl Iterator<Item = ImageKey>) {
        let window = self.document.window();
        let pipeline_id = window.pipeline_id();
        let image_updates: Vec<_> = image_keys
            .map(|image_key| ImageUpdate::AddSnapshotImage(image_key, pipeline_id))
            .collect();
        if !image_updates.is_empty() {
            window
                .paint_api()
                .update_images(window.webview_id().into(), image_updates.into());
        }
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#setup-view-transition>
    fn setup(&self, cx: &mut JSContext) {
        // Step 2. Flush the update callback queue.
        self.document
            .flush_view_transition_update_callback_queue(cx);
        if self.phase.get() == Phase::Done {
            return;
        }

        // Step 3. Capture the old state for transition. If failure is returned, then skip
        // the view transition for transition with an "InvalidStateError" DOMException in
        // transition’s relevant Realm, and return.
        if self.capture_the_old_state(cx).is_err() {
            return self.skip(
                cx,
                SkipReason::Error(Error::InvalidState(Some(
                    "Could not capture the old state of the view transition".into(),
                ))),
            );
        }

        // Step 4. Set document’s rendering suppression for view transitions to true.
        //
        // This takes effect after the rendering update that is in progress, which is the
        // one whose display list captures the images.
        self.state().rendering_suppressed.set(true);
        self.state().watching_rendering_updates.set(true);

        // Step 5. Queue a global task on the DOM manipulation task source, given
        // transition’s relevant global object, to perform the following steps:
        //
        // > Note: A task is queued here because the texture read back in capturing the
        // > image may be async, although the render steps in the HTML spec act as if it’s
        // > synchronous.
        //
        // The images are made by the renderer, so those steps wait for it to say that it has
        // rendered them. They are in `Self::old_state_was_captured`.
        let transition = Trusted::new(self);
        self.global().run_steps_after_a_timeout(
            DOMString::from_static("view-transition-capture"),
            CAPTURE_TIMEOUT_MS,
            move |cx, _| {
                let transition = transition.root();
                if transition.phase.get() != Phase::PendingCapture
                    || transition.capture_state.get() == CaptureState::Captured
                {
                    return;
                }
                transition.skip(
                    cx,
                    SkipReason::Error(Error::Timeout(Some(
                        "The old state of the view transition was not rendered in time".into(),
                    ))),
                );
            },
        );
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#capture-the-old-state>
    fn capture_the_old_state(&self, cx: &mut JSContext) -> Result<(), ()> {
        let window = self.document.window();
        let elements = self.query_elements(cx).ok_or(())?;

        // Step 5. If the snapshot containing block size exceeds an implementation-defined
        // maximum, then return failure.
        //
        // There is nothing to capture in a viewport without an area either.
        let (width, height) = elements.snapshot_containing_block_size;
        if width <= 0. || height <= 0. {
            return Err(());
        }

        // Step 6. Set transition’s initial snapshot containing block size to the snapshot
        // containing block size.
        self.initial_snapshot_containing_block_size
            .set(elements.snapshot_containing_block_size);

        // Step 7. For each element of every element that is connected, and has a node
        // document equal to document, in paint order:
        let mut used_transition_names = FxHashSet::default();
        let mut capture_elements = Vec::new();
        for element in elements.elements.iter() {
            // Step 7.2. If element has more than one box fragment, then continue.
            if element.layout.fragment_count > 1 {
                continue;
            }
            // Step 7.5. If usedTransitionNames contains transitionName, then: [..] return
            // failure.
            if !used_transition_names.insert(element.layout.name.clone()) {
                return Err(());
            }
            capture_elements.push(element);
        }

        // <https://drafts.csswg.org/css-view-transitions-1/#capture-the-image> may fail,
        // > for example if it would require a significant amount of memory.
        let sizes = capture_elements
            .iter()
            .map(|element| (element.layout.width, element.layout.height));
        if self.exceeds_image_budget(sizes, elements.snapshot_containing_block_size) {
            return Err(());
        }

        // Step 8. For each element in captureElements:
        let mut captures = ViewTransitionCaptures {
            paint_snapshots_in_place: true,
            ..Default::default()
        };
        let image_cache = window.image_cache();
        let mut image_keys = Vec::new();
        let mut named_elements = self.named_elements.borrow_mut();
        named_elements.clear();
        for element in capture_elements {
            // Step 8.2. Set capture’s old image to the result of capturing the image of
            // element.
            //
            // Nothing was asked of the renderer for the keys so far, so there is nothing to
            // undo if there is no key for this one.
            let Some(image_key) = image_cache.get_image_key() else {
                named_elements.clear();
                return Err(());
            };
            image_keys.push(image_key);
            if element.layout.is_root {
                captures.root = Some(image_key);
            } else {
                captures
                    .elements
                    .insert(element.node.to_opaque(), image_key);
            }

            named_elements.push(CapturedElement {
                name: element.layout.name.clone(),
                // Step 8.4. Set capture’s old width to originalRect’s width.
                // Step 8.5. Set capture’s old height to originalRect’s height.
                old_image: Some(ViewTransitionImage {
                    image_key,
                    width: element.layout.width,
                    height: element.layout.height,
                }),
                // Step 8.6. Set capture’s old transform to a <transform-function> that
                // would map element’s border box from the snapshot containing block origin
                // to its current visual position.
                // Steps 8.7 to 8.12. Set capture's old writing-mode [..]
                old_geometry: Some(CapturedGeometry::new(&element.layout)),
                new_element: None,
                new_image_key: None,
                new_pseudo_element: None,
            });
        }

        drop(named_elements);
        self.add_snapshot_images(image_keys.into_iter());
        window.layout().set_view_transition_captures(Some(captures));
        self.capture_state.set(CaptureState::WaitingForDisplayList);
        Ok(())
    }

    /// The rest of <https://drafts.csswg.org/css-view-transitions-1/#setup-view-transition>,
    /// once the images of the old state exist.
    fn old_state_was_captured(&self, cx: &mut JSContext) {
        self.capture_state.set(CaptureState::Captured);

        // The images are complete. Stop the renderer from making them again from whatever
        // it renders next, by giving it a display list that does not capture them.
        self.document
            .window()
            .layout()
            .set_view_transition_captures(None);
        self.document
            .update_the_rendering_outside_of_a_rendering_update(cx);

        // > 1. If transition’s phase is "done", then abort these steps.
        if self.phase.get() == Phase::Done {
            return;
        }
        // > 2. schedule the update callback for transition.
        self.schedule_the_update_callback();
        // > 3. Flush the update callback queue.
        self.document
            .flush_view_transition_update_callback_queue(cx);
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#schedule-the-update-callback>
    fn schedule_the_update_callback(&self) {
        // Step 1. Append transition to transition’s relevant settings object’s update
        // callback queue.
        self.state()
            .update_callback_queue
            .borrow_mut()
            .push(Dom::from_ref(self));

        // Step 2. Queue a global task on the DOM manipulation task source, given
        // transition’s relevant global object, to flush the update callback queue.
        let document = Trusted::new(&*self.document);
        self.global()
            .task_manager()
            .dom_manipulation_task_source()
            .queue(
                task!(flush_view_transition_update_callback_queue: move |cx| {
                    document.root().flush_view_transition_update_callback_queue(cx);
                }),
            );
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#call-the-update-callback>
    fn call_the_update_callback(&self, cx: &mut JSContext) {
        // Step 1. Assert: transition’s phase is "done", or before "update-callback-called".
        debug_assert!(matches!(
            self.phase.get(),
            Phase::Done | Phase::PendingCapture
        ));

        // Step 2. If transition’s phase is not "done", then set transition’s phase to
        // "update-callback-called".
        if self.phase.get() != Phase::Done {
            self.phase.set(Phase::UpdateCallbackCalled);
        }

        let global = self.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();

        // Step 3. Let callbackPromise be null.
        // Step 4. If transition’s update callback is null, then set callbackPromise to a
        // promise resolved with undefined, in transition’s relevant Realm.
        // Step 5. Otherwise, set callbackPromise to the result of invoking transition’s
        // update callback.
        let callback_promise = match &self.update_callback {
            None => {
                let promise = Promise::new_in_realm(cx);
                promise.resolve_native(cx, &());
                promise
            },
            Some(callback) => match callback.Call__(cx, ExceptionHandling::Rethrow) {
                Ok(promise) => promise,
                Err(error) => {
                    // An exception that the callback throws is a rejection of its promise.
                    let promise = Promise::new_in_realm(cx);
                    promise.reject_error(cx, error);
                    promise
                },
            },
        };

        // Steps 6 to 8. React to callbackPromise with fulfillSteps and rejectSteps.
        let handler = PromiseNativeHandler::new(
            cx,
            &global,
            Some(Box::new(UpdateCallbackHandler {
                transition: Dom::from_ref(self),
                is_rejection: false,
            })),
            Some(Box::new(UpdateCallbackHandler {
                transition: Dom::from_ref(self),
                is_rejection: true,
            })),
        );
        callback_promise.append_native_handler(cx, &handler);

        // <https://drafts.csswg.org/css-view-transitions-1/#skip-a-transition-after-a-timeout>
        if self.phase.get() == Phase::UpdateCallbackCalled {
            let transition = Trusted::new(self);
            global.run_steps_after_a_timeout(
                DOMString::from_static("view-transition-update-callback"),
                UPDATE_CALLBACK_TIMEOUT_MS,
                move |cx, _| {
                    let transition = transition.root();
                    // > 1. If transition’s phase is "done", then return.
                    //
                    // A transition that is animating is not waiting for its callback.
                    // Neither is one whose callback is done, and which is about to animate.
                    if transition.phase.get() != Phase::UpdateCallbackCalled
                        || transition.new_capture_state.get() != CaptureState::NotStarted
                    {
                        return;
                    }
                    // > 2. Skip transition with a "TimeoutError" DOMException.
                    transition.skip(
                        cx,
                        SkipReason::Error(Error::Timeout(Some(
                            "The update callback of the view transition took too long".into(),
                        ))),
                    );
                },
            );
        }
    }

    /// Skip this transition because of what its document or its elements have become.
    fn skip_with_invalid_state(&self, cx: &mut JSContext, message: &str) {
        self.skip(
            cx,
            SkipReason::Error(Error::InvalidState(Some(message.into()))),
        );
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#activate-view-transition>
    ///
    /// This is in two parts, with one frame in between. The image of a new element is a
    /// snapshot that the renderer makes of the element as part of a frame, and an image item
    /// that shows it gets what the snapshot was one frame earlier (see
    /// [`DocumentViewTransitions::live_images_epoch`]). A pseudo-element tree shown in the
    /// same frame as the first snapshots would be one without new images: the old images
    /// would fade out over nothing. So this part has the renderer make the new images in a
    /// frame that looks like the old state, which is what is on screen: the old images are
    /// painted over the document, where they were captured. The pseudo-element tree and its
    /// animations start with the frame after that, in [`Self::finish_activating`].
    fn activate(&self, cx: &mut JSContext) {
        // Step 1. If transition’s phase is "done", then return.
        if self.phase.get() == Phase::Done {
            return;
        }
        debug_assert_eq!(self.new_capture_state.get(), CaptureState::NotStarted);

        // A document that is no longer fully active is not rendered, and its transition
        // should be gone already.
        let Some(elements) = self.query_elements(cx) else {
            return self.skip_with_invalid_state(cx, "The document is not fully active");
        };

        // Step 3. If transition’s initial snapshot containing block size is not equal to
        // the snapshot containing block size, then skip transition with an
        // "InvalidStateError" DOMException in transition’s relevant Realm, and return.
        if elements.snapshot_containing_block_size
            != self.initial_snapshot_containing_block_size.get()
        {
            return self.skip_with_invalid_state(
                cx,
                "The viewport was resized during the view transition",
            );
        }

        // Step 4. Capture the new state for transition. If failure is returned, then skip
        // transition with an "InvalidStateError" DOMException in transition’s relevant
        // Realm, and return.
        let Ok(captures) = self.capture_the_new_state(&elements) else {
            return self.skip_with_invalid_state(
                cx,
                "Could not capture the new state of the view transition",
            );
        };

        // The rendering of the document stays suppressed for this one frame, which is given
        // to the renderer here.
        let state = self.state();
        let document = &*self.document;
        document
            .window()
            .layout()
            .set_view_transition_captures(Some(captures));
        self.new_capture_state
            .set(CaptureState::WaitingForDisplayList);
        state.watching_rendering_updates.set(true);
        document.update_the_rendering_outside_of_a_rendering_update(cx);
        if self.phase.get() == Phase::Done {
            return;
        }
        // Without a display list there is no frame to wait for.
        if self.new_capture_state.get() == CaptureState::WaitingForDisplayList {
            return self.finish_activating(cx);
        }

        // Nothing is rendered at all when the window of the document is occluded, for
        // instance. The transition goes on without that frame then.
        let transition = Trusted::new(self);
        self.global().run_steps_after_a_timeout(
            DOMString::from_static("view-transition-new-capture"),
            CAPTURE_TIMEOUT_MS,
            move |cx, _| transition.root().finish_activating(cx),
        );
    }

    /// The rest of <https://drafts.csswg.org/css-view-transitions-1/#activate-view-transition>,
    /// once the images of the new state exist. See [`Self::activate`].
    fn finish_activating(&self, cx: &mut JSContext) {
        if self.phase.get() != Phase::UpdateCallbackCalled
            || matches!(
                self.new_capture_state.get(),
                CaptureState::NotStarted | CaptureState::Captured
            )
        {
            return;
        }
        self.new_capture_state.set(CaptureState::Captured);

        // Step 2. Set transition’s relevant global object’s associated document’s rendering
        // suppression for view transitions to false.
        self.state().rendering_suppressed.set(false);

        let Some(elements) = self.query_elements(cx) else {
            return self.skip_with_invalid_state(cx, "The document is not fully active");
        };
        if elements.snapshot_containing_block_size
            != self.initial_snapshot_containing_block_size.get()
        {
            return self.skip_with_invalid_state(
                cx,
                "The viewport was resized during the view transition",
            );
        }

        // Step 5. For each capturedElement of transition’s named elements' values: If
        // capturedElement’s new element is not null, then set capturedElement’s new
        // element’s captured in a view transition to true.
        //
        // Step 6. Setup transition pseudo-elements for transition.
        //
        // Step 7. Update pseudo-element styles for transition. If failure is returned, then
        // skip the view transition for transition with an "InvalidStateError" DOMException
        // in transition’s relevant Realm, and return.
        let result = self
            .setup_transition_pseudo_elements(cx)
            .and_then(|_| self.update_pseudo_element_styles(cx, &elements));
        if result.is_err() {
            return self.skip_with_invalid_state(
                cx,
                "Could not capture the new state of the view transition",
            );
        }

        // Step 8. Set transition’s phase to "animating".
        self.phase.set(Phase::Animating);
        self.state().watching_rendering_updates.set(true);

        // This is not part of a rendering update, but follows the frame which first made the
        // images of the new state: the time of the document timeline is the time of the
        // last rendering update, which the animations of the pseudo-elements would start
        // at, and so end that much too early.
        self.document
            .update_animation_timeline_outside_of_a_rendering_update();

        // The animations of the pseudo-elements only exist once their styles are computed,
        // and a transition without animations is finished. Compute them now, so that they
        // are there for the first transition frame.
        self.document.window().layout_reflow(cx, QueryMsg::BoxArea);
        self.document
            .add_rendering_update_reason(RenderingUpdateReason::ViewTransitionOperationPending);

        // Step 9. Resolve transition’s ready promise.
        self.ready.resolve_native(cx, &());
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#capture-the-new-state>
    ///
    /// Returns what layout is to capture for the frame in which the renderer first makes the
    /// images of the new elements: these elements, under the images of the old state. See
    /// [`Self::activate`].
    fn capture_the_new_state(
        &self,
        elements: &NamedElements,
    ) -> Result<ViewTransitionCaptures, ()> {
        let mut named_elements = self.named_elements.borrow_mut();
        let mut used_transition_names = FxHashSet::default();
        let mut captures = ViewTransitionCaptures::default();
        let image_cache = self.document.window().image_cache();
        let mut image_keys = Vec::new();
        let mut sizes = Vec::new();

        // Step 4. For each element of every element that is connected, and has a node
        // document equal to document, in paint order:
        for element in elements.elements.iter() {
            // Step 4.4. If element has more than one box fragment, then continue.
            if element.layout.fragment_count > 1 {
                continue;
            }
            // Step 4.5. If usedTransitionNames contains transitionName, then return failure.
            if !used_transition_names.insert(element.layout.name.clone()) {
                return Err(());
            }

            // Step 4.7. If namedElements[transitionName] does not exist, then set
            // namedElements[transitionName] to a new captured element struct.
            let index = named_elements
                .iter()
                .position(|captured_element| captured_element.name == element.layout.name)
                .unwrap_or_else(|| {
                    named_elements.push(CapturedElement {
                        name: element.layout.name.clone(),
                        old_image: None,
                        old_geometry: None,
                        new_element: None,
                        new_image_key: None,
                        new_pseudo_element: None,
                    });
                    named_elements.len() - 1
                });

            // Step 4.8. Set namedElements[transitionName]'s new element to element.
            let Some(new_element) = element.node.downcast::<Element>() else {
                return Err(());
            };
            let captured_element = &mut named_elements[index];
            captured_element.new_element = Some(Dom::from_ref(new_element));

            // The image of the new element is one that the renderer makes again in each
            // frame, see `Self::update_pseudo_element_styles`.
            let image_key = image_cache.get_image_key().ok_or(())?;
            captured_element.new_image_key = Some(image_key);
            image_keys.push(image_key);
            sizes.push((element.layout.width, element.layout.height));
            if element.layout.is_root {
                captures.root = Some(image_key);
            } else {
                captures
                    .elements
                    .insert(element.node.to_opaque(), image_key);
            }
        }

        // The keys that the renderer was not asked anything for are forgotten here: `clear`
        // would have it delete images that it does not have otherwise, which does no harm.
        if self.exceeds_image_budget(sizes.into_iter(), elements.snapshot_containing_block_size) {
            return Err(());
        }
        self.add_snapshot_images(image_keys.into_iter());

        captures.cover = named_elements
            .iter()
            .filter_map(|captured_element| {
                Some(ViewTransitionCoverImage {
                    image: captured_element.old_image?,
                    transform: captured_element.old_geometry.as_ref()?.transform,
                })
            })
            .collect();
        Ok(captures)
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#setup-transition-pseudo-elements>
    fn setup_transition_pseudo_elements(&self, cx: &mut JSContext) -> Result<(), ()> {
        let document = &*self.document;
        let shadow_root = document.ensure_view_transition_shadow_root(cx).ok_or(())?;
        let shadow_root = shadow_root.upcast::<Node>();

        // The tree is put together before it goes in the shadow tree, one group at a time:
        // the work of an insertion grows with the size of the tree that it is in.
        let mut pseudo_elements = Vec::new();
        let mut create = |cx: &mut JSContext,
                          parent: Option<&Node>,
                          local_name: LocalName,
                          id: Option<String>,
                          pseudo_element: Option<PseudoElement>|
         -> Result<DomRoot<Element>, ()> {
            let element = Element::create(
                cx,
                QualName::new(None, ns!(html), local_name),
                None,
                document,
                ElementCreator::ScriptCreated,
                CustomElementCreationMode::Asynchronous,
                None,
            );
            if let Some(id) = id {
                element.set_atomic_attribute(cx, &local_name!("id"), id.into());
            }
            if let Some(parent) = parent {
                parent
                    .AppendChild(cx, element.upcast::<Node>())
                    .map_err(|_| ())?;
            }
            if let Some(pseudo_element) = pseudo_element {
                pseudo_elements.push((element.clone(), pseudo_element));
            }
            Ok(element)
        };

        // The rules of this transition in the dynamic view transition style sheet. They go
        // before the pseudo-element tree, so that it is never styled without them.
        //
        // The page has no way to this element, and its policy for its own style elements
        // does not apply to it. That has to be known before the element is in the tree.
        let style_element = create(cx, None, local_name!("style"), None, None)?;
        style_element
            .downcast::<HTMLStyleElement>()
            .ok_or(())?
            .set_is_user_agent_style();
        shadow_root
            .AppendChild(cx, style_element.upcast::<Node>())
            .map_err(|_| ())?;
        self.style_element.set(Some(&style_element));

        // Step 2. Set document’s show view transition tree to true.
        let transition_root = create(
            cx,
            None,
            local_name!("div"),
            None,
            Some(PseudoElement::ViewTransition),
        )?;

        // Step 3. For each transitionName → capturedElement of transition’s named elements:
        for (index, captured_element) in self.named_elements.borrow_mut().iter_mut().enumerate() {
            let name = PtName::from_atom(&captured_element.name);

            // Step 3.1. Let group be a new ::view-transition-group(), with its view
            // transition name set to transitionName.
            let group = create(
                cx,
                None,
                local_name!("div"),
                Some(format!("g{index}")),
                Some(PseudoElement::ViewTransitionGroup(name)),
            )?;

            // Step 3.3. Let imagePair be a new ::view-transition-image-pair(), with its view
            // transition name set to transitionName.
            // Step 3.4. Append imagePair to group.
            let image_pair = create(
                cx,
                Some(group.upcast()),
                local_name!("div"),
                Some(format!("p{index}")),
                Some(PseudoElement::ViewTransitionImagePair(name)),
            )?;

            // Step 3.5. If capturedElement’s old image is not null, then:
            if let Some(old_image) = captured_element.old_image {
                // Step 3.5.1. Let old be a new ::view-transition-old(), with its view
                // transition name set to transitionName, displaying capturedElement’s old
                // image as its replaced content.
                // Step 3.5.2. Append old to imagePair.
                let old = create(
                    cx,
                    Some(image_pair.upcast()),
                    local_name!("div"),
                    Some(format!("o{index}")),
                    Some(PseudoElement::ViewTransitionOld(name)),
                )?;
                old.upcast::<Node>()
                    .set_view_transition_image(Some(old_image));
            }

            // Step 3.6. If capturedElement’s new element is not null, then:
            if captured_element.new_element.is_some() {
                // Step 3.6.1. Let new be a new ::view-transition-new(), with its view
                // transition name set to transitionName.
                // Step 3.6.2. Append new to imagePair.
                let new = create(
                    cx,
                    Some(image_pair.upcast()),
                    local_name!("div"),
                    Some(format!("n{index}")),
                    Some(PseudoElement::ViewTransitionNew(name)),
                )?;
                captured_element.new_pseudo_element = Some(Dom::from_ref(&*new));
            }

            // Step 3.2. Append group to transition’s transition root pseudo-element.
            transition_root
                .upcast::<Node>()
                .AppendChild(cx, group.upcast::<Node>())
                .map_err(|_| ())?;
        }

        shadow_root
            .AppendChild(cx, transition_root.upcast::<Node>())
            .map_err(|_| ())?;
        self.transition_root.set(Some(&transition_root));

        // An element is only a pseudo-element inside of the shadow tree of a user agent
        // widget, which these elements are in now.
        let mut pseudo_element_nodes = FxHashSet::default();
        for (element, pseudo_element) in pseudo_elements {
            let node = element.upcast::<Node>();
            node.set_implemented_pseudo_element(pseudo_element);
            pseudo_element_nodes.insert(node.to_opaque());
        }
        *self.pseudo_element_nodes.borrow_mut() = pseudo_element_nodes;
        Ok(())
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#update-pseudo-element-styles>
    ///
    /// The rules that
    /// <https://drafts.csswg.org/css-view-transitions-1/#setup-transition-pseudo-elements>
    /// adds to the dynamic view transition style sheet are made here as well, as they are
    /// all in one `<style>` element.
    fn update_pseudo_element_styles(
        &self,
        cx: &mut JSContext,
        elements: &NamedElements,
    ) -> Result<(), ()> {
        let elements_by_node: FxHashMap<OpaqueNode, &ViewTransitionElement> = elements
            .elements
            .iter()
            .map(|element| (element.node.to_opaque(), &element.layout))
            .collect();

        // The images of the new elements are made again in every frame, at the size that
        // the elements have by then: what was true of their sizes when the new state was
        // captured need not be true any more.
        let sizes = self
            .named_elements
            .borrow()
            .iter()
            .filter_map(|captured_element| {
                let new_node = captured_element.new_element.as_ref()?.upcast::<Node>();
                let element = elements_by_node.get(&new_node.to_opaque())?;
                Some((element.width, element.height))
            })
            .collect::<Vec<_>>();
        if self.exceeds_image_budget(sizes.into_iter(), elements.snapshot_containing_block_size) {
            return Err(());
        }

        let mut captures = ViewTransitionCaptures::default();
        let mut css = String::new();

        // Step 1. For each transitionName → capturedElement of transition’s named elements:
        for (index, captured_element) in self.named_elements.borrow().iter().enumerate() {
            // Step 1.2. If capturedElement’s new element is null, then: Set width to
            // capturedElement’s old width. [..]
            let geometry = match &captured_element.new_element {
                None => captured_element.old_geometry.clone().ok_or(())?,
                // Step 1.3. Otherwise:
                Some(new_element) => {
                    // Step 1.3.1. Return failure if any of the following conditions are
                    // true:
                    //  - capturedElement’s new element has a flat tree ancestor that skips
                    //    its contents.
                    //  - capturedElement’s new element is not rendered.
                    //  - capturedElement has more than one box fragment.
                    //
                    // An element which changed its view transition name since the new
                    // state was captured is not in `elements` either, like one which is not
                    // rendered. That is not a failure in the specification, where the
                    // element is captured regardless of its name from then on.
                    let new_node = new_element.upcast::<Node>();
                    let element = elements_by_node.get(&new_node.to_opaque()).ok_or(())?;
                    if element.fragment_count > 1 {
                        return Err(());
                    }

                    // Step 1.6. If capturedElement’s new element is not null, then: Let new
                    // be the ::view-transition-new() with the view transition name
                    // transitionName. Set new’s replaced element content to the result of
                    // capturing the image of capturedElement’s new element.
                    let image_key = captured_element.new_image_key.ok_or(())?;
                    if element.is_root {
                        captures.root = Some(image_key);
                    } else {
                        captures.elements.insert(new_node.to_opaque(), image_key);
                    }
                    if let Some(new_pseudo_element) = &captured_element.new_pseudo_element {
                        let node = new_pseudo_element.upcast::<Node>();
                        let image = Some(ViewTransitionImage {
                            image_key,
                            width: element.width,
                            height: element.height,
                        });
                        if node.set_view_transition_image(image) {
                            node.dirty(cx.no_gc(), NodeDamage::Other);
                        }
                    }

                    // Steps 1.3.2 to 1.3.11. Let newRect be the snapshot containing block if
                    // capturedElement’s new element is the document element, otherwise,
                    // capturedElement’s border box. Set width to the current width of
                    // newRect. [..]
                    CapturedGeometry::new(element)
                },
            };

            // Step 1.4. If capturedElement’s group styles rule is null, then set
            // capturedElement’s group styles rule to a new CSSStyleRule representing the
            // following CSS, and append it to transition’s relevant global object’s
            // associated document’s dynamic view transition style sheet. Otherwise, update
            // capturedElement’s group styles rule to match the following CSS:
            let style = &geometry.style;
            let _ = writeln!(
                css,
                "#g{index} {{ width: {}px; height: {}px; transform: {}; writing-mode: {}; \
                 direction: {}; text-orientation: {}; mix-blend-mode: {}; \
                 backdrop-filter: {}; color-scheme: {}; }}",
                geometry.width,
                geometry.height,
                geometry.transform_property_value(),
                style.writing_mode,
                style.direction,
                style.text_orientation,
                style.mix_blend_mode,
                style.backdrop_filter,
                style.color_scheme,
            );

            // The rest are the rules of "setup transition pseudo-elements", which do not
            // change during the transition.
            let has_new = captured_element.new_element.is_some();
            match (&captured_element.old_geometry, has_new) {
                // > If capturedElement’s old image is null, then: [..] Set capturedElement’s
                // > image animation name rule to a new CSSStyleRule representing the
                // > following CSS [..]
                (None, _) => {
                    let _ = writeln!(
                        css,
                        "#n{index} {{ animation-name: -ua-view-transition-fade-in; }}"
                    );
                },
                // > If capturedElement’s new element is null, then: [..]
                (Some(_), false) => {
                    let _ = writeln!(
                        css,
                        "#o{index} {{ animation-name: -ua-view-transition-fade-out; }}"
                    );
                },
                // > If both of capturedElement’s old image and new element are not null,
                // > then:
                (Some(old_geometry), true) => {
                    let mut animation_name = String::new();
                    let _ = serialize_identifier(
                        &format!("-ua-view-transition-group-anim-{}", captured_element.name),
                        &mut animation_name,
                    );
                    let _ = writeln!(
                        css,
                        "@keyframes {animation_name} {{ from {{ transform: {}; width: {}px; \
                         height: {}px; backdrop-filter: {}; }} }}\n\
                         #g{index} {{ animation-name: {animation_name}; }}\n\
                         #p{index} {{ isolation: isolate; }}\n\
                         #o{index} {{ animation-name: -ua-view-transition-fade-out, \
                         -ua-mix-blend-mode-plus-lighter; }}\n\
                         #n{index} {{ animation-name: -ua-view-transition-fade-in, \
                         -ua-mix-blend-mode-plus-lighter; }}",
                        old_geometry.transform_property_value(),
                        old_geometry.width,
                        old_geometry.height,
                        old_geometry.style.backdrop_filter,
                    );
                },
            }
        }

        if *self.dynamic_style.borrow() != css {
            if let Some(style_element) = self.style_element.get() {
                style_element
                    .upcast::<Node>()
                    .set_text_content_for_element(cx, Some(DOMString::from(css.as_str())));
            }
            *self.dynamic_style.borrow_mut() = css;
        }

        self.document
            .window()
            .layout()
            .set_view_transition_captures(Some(captures));
        Ok(())
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#handle-transition-frame>
    fn handle_transition_frame(&self, cx: &mut JSContext) {
        // Step 2. Let hasActiveAnimations be a boolean, initially false.
        // Step 3. For each element of transition’s transition root pseudo-element’s
        // inclusive descendants: For each animation whose timeline is a document timeline
        // associated with document, and contains at least one associated effect whose
        // effect target is element, set hasActiveAnimations to true if any of the following
        // conditions are true:
        //  - animation’s play state is paused or running.
        //  - document’s pending animation event queue has any events associated with
        //    animation.
        let has_active_animations = self
            .document
            .animation_manager()
            .has_active_animations_for_nodes(&self.pseudo_element_nodes.borrow());

        // Step 4. If hasActiveAnimations is false:
        if !has_active_animations {
            // Step 4.1. Set transition’s phase to "done".
            self.phase.set(Phase::Done);
            // Step 4.2. Clear view transition transition.
            self.clear(cx);
            // Step 4.3. Resolve transition’s finished promise.
            self.finished.resolve_native(cx, &());
            // Step 4.4. Return.
            return;
        }

        // Step 5. If transition’s initial snapshot containing block size is not equal to
        // the snapshot containing block size, then skip the view transition for transition
        // with an "InvalidStateError" DOMException in transition’s relevant Realm, and
        // return.
        let Some(elements) = self.query_elements(cx) else {
            return self.skip_with_invalid_state(cx, "The document is not fully active");
        };
        if elements.snapshot_containing_block_size
            != self.initial_snapshot_containing_block_size.get()
        {
            return self.skip_with_invalid_state(
                cx,
                "The viewport was resized during the view transition",
            );
        }

        // Step 6. Update pseudo-element styles for transition. If failure is returned, then
        // skip the view transition for transition with an "InvalidStateError" DOMException
        // in transition’s relevant Realm, and return.
        if self.update_pseudo_element_styles(cx, &elements).is_err() {
            self.skip(
                cx,
                SkipReason::Error(Error::InvalidState(Some(
                    "An element of the view transition is no longer rendered, or the \
                     images of the view transition would need too much memory"
                        .into(),
                ))),
            );
        }
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#skip-the-view-transition>
    fn skip(&self, cx: &mut JSContext, reason: SkipReason) {
        // Step 2. Assert: transition’s phase is not "done".
        debug_assert_ne!(self.phase.get(), Phase::Done);
        if self.phase.get() == Phase::Done {
            return;
        }

        // Step 3. If transition’s phase is before "update-callback-called", then schedule
        // the update callback for transition.
        if self.phase.get() < Phase::UpdateCallbackCalled {
            self.schedule_the_update_callback();
        }

        // Step 4. Set rendering suppression for view transitions to false.
        //
        // The suppression is the one of the active view transition of the document, which a
        // transition that is skipped before it becomes that one has nothing to do with.
        let is_active = self
            .state()
            .active
            .get()
            .is_some_and(|active| &*active == self);
        if is_active {
            self.state().rendering_suppressed.set(false);
            // Step 5. If document’s active view transition is transition, Clear view
            // transition transition.
            self.clear(cx);
        }

        // Step 6. Set transition’s phase to "done".
        self.phase.set(Phase::Done);

        // Step 7. Reject transition’s ready promise with reason.
        match reason {
            SkipReason::Error(error) => self.ready.reject_error(cx, error),
            SkipReason::Value(value) => self.ready.reject(cx, value),
        }

        // Step 8. Resolve transition’s finished promise with the result of reacting to
        // transition’s update callback done promise: If the promise was fulfilled, then
        // return undefined.
        let global = self.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();
        let handler = PromiseNativeHandler::new(
            cx,
            &global,
            Some(Box::new(FinishedHandler {
                transition: Dom::from_ref(self),
                is_rejection: false,
            })),
            Some(Box::new(FinishedHandler {
                transition: Dom::from_ref(self),
                is_rejection: true,
            })),
        );
        self.update_callback_done
            .append_native_handler(cx, &handler);
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#clear-view-transition>
    fn clear(&self, cx: &mut JSContext) {
        let state = self.state();
        let window = self.document.window();

        // Step 3. For each capturedElement of transition’s named elements' values: If
        // capturedElement’s new element is not null, then set capturedElement’s new
        // element’s captured in a view transition to false.
        window.layout().set_view_transition_captures(None);

        // Step 3.2. For each style of capturedElement’s style definitions: If style is not
        // null, and style is in document’s dynamic view transition style sheet, then remove
        // style from document’s dynamic view transition style sheet.
        if let Some(style_element) = self.style_element.take() {
            style_element.upcast::<Node>().remove_self(cx);
        }

        // Step 4. Set document’s show view transition tree to false.
        if let Some(transition_root) = self.transition_root.take() {
            transition_root.upcast::<Node>().remove_self(cx);
        }
        self.pseudo_element_nodes.borrow_mut().clear();
        self.dynamic_style.borrow_mut().clear();

        // The images are no longer needed, once the renderer has a display list without
        // them.
        state.delete_images(
            self.named_elements
                .borrow()
                .iter()
                .flat_map(|captured_element| {
                    captured_element
                        .old_image
                        .iter()
                        .map(|image| &image.image_key)
                        .chain(captured_element.new_image_key.iter())
                }),
        );
        self.named_elements.borrow_mut().clear();
        self.capture_state.set(CaptureState::Captured);
        self.new_capture_state.set(CaptureState::Captured);

        // Step 5. Set document’s active view transition to null.
        state.active.set(None);
        self.document
            .add_rendering_update_reason(RenderingUpdateReason::ViewTransitionOperationPending);
    }
}

impl DocumentViewTransitions {
    /// Delete the given images of a transition once nothing shows them anymore.
    fn delete_images<'a>(&self, image_keys: impl Iterator<Item = &'a ImageKey>) {
        self.images_to_delete
            .borrow_mut()
            .extend(image_keys.map(|image_key| (None, *image_key)));
        if !self.images_to_delete.borrow().is_empty() {
            self.watching_rendering_updates.set(true);
        }
    }
}

impl Document {
    /// <https://drafts.csswg.org/css-view-transitions-1/#dom-document-startviewtransition>
    pub(crate) fn start_view_transition(
        &self,
        cx: &mut JSContext,
        update_callback: Option<RootedCallback<ViewTransitionUpdateCallback>>,
    ) -> DomRoot<ViewTransition> {
        // Step 1. Let transition be a new ViewTransition object in this’s relevant Realm.
        // Step 2. If updateCallback is provided, set transition’s update callback to
        // updateCallback.
        let transition = ViewTransition::new(cx, self, update_callback);
        let state = self.view_transitions();

        // Step 4. If document’s visibility state is "hidden", then skip transition with an
        // "InvalidStateError" DOMException, and return transition.
        //
        // The same goes for a document that is not fully active, which is never rendered.
        if self.VisibilityState() == DocumentVisibilityState::Hidden || !self.is_fully_active() {
            transition.skip(
                cx,
                SkipReason::Error(Error::InvalidState(Some(
                    "The document is not visible".into(),
                ))),
            );
            return transition;
        }

        // Step 5. If document’s active view transition is not null, then skip that view
        // transition with an "AbortError" DOMException in this’s relevant Realm.
        if let Some(active) = state.active.get() {
            active.skip(
                cx,
                SkipReason::Error(Error::Abort(Some(
                    "Another view transition was started".into(),
                ))),
            );
        }

        // Step 6. Set document’s active view transition to transition.
        //
        // > Note: The view transition process continues in setup view transition, via
        // > perform pending transition operations.
        state.active.set(Some(&transition));
        self.add_rendering_update_reason(RenderingUpdateReason::ViewTransitionOperationPending);

        // Step 7. Return transition.
        transition
    }

    /// The element that is the given view transition pseudo-element of the given element,
    /// which the document element has while its document has a view transition that is
    /// animating.
    pub(crate) fn view_transition_pseudo_element(
        &self,
        originating_element: &Element,
        pseudo_element: PseudoElement,
    ) -> Option<DomRoot<Element>> {
        let transition = self.view_transitions().active.get()?;
        let transition_root = transition.transition_root.get()?;
        if self.GetDocumentElement().as_deref() != Some(originating_element) {
            return None;
        }
        transition_root
            .upcast::<Node>()
            .traverse_preorder(ShadowIncluding::No)
            .filter_map(DomRoot::downcast::<Element>)
            .find(|element| {
                element.upcast::<Node>().implemented_pseudo_element() == Some(pseudo_element)
            })
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#document-rendering-suppression-for-view-transitions>
    #[inline]
    pub(crate) fn rendering_suppressed_for_view_transitions(&self) -> bool {
        self.view_transitions().rendering_suppressed.get()
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#perform-pending-transition-operations>
    pub(crate) fn perform_pending_view_transition_operations(&self, cx: &mut JSContext) {
        // Step 1. If document’s active view transition is not null, then:
        let Some(transition) = self.view_transitions().active.get() else {
            return;
        };
        match transition.phase.get() {
            // Step 1.1. If document’s active view transition’s phase is "pending-capture",
            // then setup view transition for document’s active view transition.
            Phase::PendingCapture => {
                if transition.capture_state.get() == CaptureState::NotStarted {
                    transition.setup(cx);
                }
            },
            // Step 1.2. Otherwise, if document’s active view transition’s phase is
            // "animating", then handle transition frame for document’s active view
            // transition.
            Phase::Animating => transition.handle_transition_frame(cx),
            Phase::UpdateCallbackCalled | Phase::Done => {},
        }
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#flush-the-update-callback-queue>
    fn flush_view_transition_update_callback_queue(&self, cx: &mut JSContext) {
        // Step 2. Set document’s update callback queue to an empty list.
        let queue: Vec<_> = self
            .view_transitions()
            .update_callback_queue
            .borrow_mut()
            .drain(..)
            .map(|transition| DomRoot::from_ref(&*transition))
            .collect();
        // Step 1. For each transition in document’s update callback queue, call the update
        // callback given transition.
        for transition in queue {
            transition.call_the_update_callback(cx);
        }
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#view-transition-page-visibility-change-steps>
    pub(crate) fn run_view_transition_page_visibility_change_steps(&self) {
        if self.view_transitions().active.get().is_none() {
            return;
        }
        // Step 1. Queue a global task on the DOM manipulation task source, given document’s
        // relevant global object, to perform the following steps:
        let document = Trusted::new(self);
        self.global()
            .task_manager()
            .dom_manipulation_task_source()
            .queue(
                task!(view_transition_page_visibility_change_steps: move |cx| {
                    let document = document.root();
                    // Step 1.1. If document’s visibility state is "hidden", then: If document’s
                    // active view transition is not null, then skip document’s active view
                    // transition with an "InvalidStateError" DOMException.
                    if document.VisibilityState() != DocumentVisibilityState::Hidden {
                        return;
                    }
                    if let Some(transition) = document.view_transitions().active.get() {
                        transition.skip(
                            cx,
                            SkipReason::Error(Error::InvalidState(Some(
                                "The document is no longer visible".into(),
                            ))),
                        );
                    }
                }),
            );
    }

    /// The document went through "update the rendering" while its view transitions had
    /// something to wait for: either the display list that captures the old state of a
    /// transition, or one that no longer uses the images of a finished transition.
    pub(crate) fn note_rendering_update_for_view_transitions(
        &self,
        cx: &mut JSContext,
        phases: ReflowPhasesRun,
        epoch: Epoch,
    ) {
        let state = self.view_transitions();
        let window = self.window();
        let built_display_list = phases.contains(ReflowPhasesRun::BuiltDisplayList);
        let mut ask_for_epoch = false;

        let transition = state.active.get().filter(|transition| {
            transition.capture_state.get() == CaptureState::WaitingForDisplayList
        });
        if let Some(transition) = &transition {
            if built_display_list {
                transition
                    .capture_state
                    .set(CaptureState::WaitingForEpoch(epoch));
                ask_for_epoch = true;
            }
        }

        // The same goes for the display list that first captures the new state.
        if let Some(transition) = state.active.get() {
            if built_display_list
                && transition.new_capture_state.get() == CaptureState::WaitingForDisplayList
            {
                transition
                    .new_capture_state
                    .set(CaptureState::WaitingForEpoch(epoch));
                ask_for_epoch = true;
            }
        }

        let animating = state
            .active
            .get()
            .is_some_and(|transition| transition.phase.get() == Phase::Animating);
        if animating && built_display_list && !state.refreshing_live_images.get() {
            state.live_images_epoch.set(Some(epoch));
            ask_for_epoch = true;
        }

        // A display list made after a transition is cleared does not use its images.
        if built_display_list {
            for (deletion_epoch, _) in state.images_to_delete.borrow_mut().iter_mut() {
                if deletion_epoch.is_none() {
                    *deletion_epoch = Some(epoch);
                    ask_for_epoch = true;
                }
            }
        }

        if ask_for_epoch {
            window.paint_api().notify_when_epoch_is_rendered(
                self.webview_id(),
                window.pipeline_id(),
                epoch,
            );
        }

        let waiting_for_capture = state.active.get().is_some_and(|transition| {
            let is_waiting = |capture_state| {
                matches!(
                    capture_state,
                    CaptureState::WaitingForDisplayList | CaptureState::WaitingForEpoch(_)
                )
            };
            is_waiting(transition.capture_state.get())
                || is_waiting(transition.new_capture_state.get())
        });
        state
            .watching_rendering_updates
            .set(waiting_for_capture || animating || !state.images_to_delete.borrow().is_empty());

        // No display list captures the old state of the transition, when layout is not
        // allowed to make one for instance. The transition cannot go on without it.
        if let Some(transition) = transition {
            if !built_display_list {
                transition.skip(
                    cx,
                    SkipReason::Error(Error::InvalidState(Some(
                        "The document is not being rendered".into(),
                    ))),
                );
            }
        }
    }

    /// The renderer rendered a frame with the display list of the given epoch, which
    /// [`Self::note_rendering_update_for_view_transitions`] asked to hear about.
    pub(crate) fn handle_view_transition_epoch_rendered(&self, cx: &mut JSContext, epoch: Epoch) {
        let state = self.view_transitions();

        // The renderer no longer shows the images of the finished transitions that the
        // display list of this epoch was the first one without.
        let mut image_updates = Vec::new();
        state
            .images_to_delete
            .borrow_mut()
            .retain(|(deletion_epoch, image_key)| {
                let delete = deletion_epoch.is_some_and(|deletion_epoch| deletion_epoch <= epoch);
                if delete {
                    image_updates.push(ImageUpdate::DeleteSnapshotImage(*image_key));
                }
                !delete
            });
        if !image_updates.is_empty() {
            let window = self.window();
            window
                .paint_api()
                .update_images(window.webview_id().into(), image_updates.into());
        }

        // The renderer made the images of the new state of the active transition for the
        // latest display list, and no newer display list is there to show them.
        if state
            .live_images_epoch
            .get()
            .is_some_and(|live_images_epoch| live_images_epoch <= epoch)
        {
            state.live_images_epoch.set(None);
            let animating = state
                .active
                .get()
                .is_some_and(|transition| transition.phase.get() == Phase::Animating);
            if animating {
                self.window().layout().set_needs_new_display_list();
                state.refreshing_live_images.set(true);
                self.update_the_rendering_outside_of_a_rendering_update(cx);
                state.refreshing_live_images.set(false);
            }
        }

        // The frame which captures the images of the old state of the active transition was
        // rendered.
        let Some(transition) = state.active.get() else {
            return;
        };
        if let CaptureState::WaitingForEpoch(capture_epoch) = transition.capture_state.get() {
            if capture_epoch <= epoch {
                transition.old_state_was_captured(cx);
            }
        }
        // The frame which first makes the images of its new state was rendered.
        if let CaptureState::WaitingForEpoch(capture_epoch) = transition.new_capture_state.get() {
            if capture_epoch <= epoch {
                transition.finish_activating(cx);
            }
        }
    }

    /// This document is about to no longer be fully active, or to go away. It is not
    /// rendered from then on, so its active view transition has nothing to animate and
    /// nothing would end it. See
    /// <https://drafts.csswg.org/css-view-transitions-1/#view-transition-page-visibility-change-steps>
    /// for the like of this.
    ///
    /// While this document can still give the renderer a display list, one without the
    /// images of the transition is what lets them be deleted, as for any other transition.
    /// The renderer deletes whatever images are left when the pipeline of this document
    /// goes away.
    pub(crate) fn abandon_view_transitions(&self, cx: &mut JSContext) {
        let state = self.view_transitions();
        if let Some(transition) = state.active.get() {
            transition.skip_with_invalid_state(cx, "The document is no longer fully active");
        }
        if !state.images_to_delete.borrow().is_empty() {
            self.update_the_rendering_outside_of_a_rendering_update(cx);
        }
    }

    /// Give the renderer a new display list now, rather than in the next rendering update.
    /// This is for the changes that a view transition makes to what is captured, while the
    /// rendering of the document is suppressed.
    fn update_the_rendering_outside_of_a_rendering_update(&self, cx: &mut JSContext) {
        if self.is_render_blocked() || !self.is_fully_active() {
            return;
        }
        if self.update_the_rendering(cx).0.needs_frame() {
            self.window()
                .paint_api()
                .generate_frame(vec![self.webview_id().into()]);
        }
    }

    /// The user agent shadow tree of the document element that the pseudo-element tree of a
    /// view transition goes in, made if it does not exist. The children of the document
    /// element are all in its one slot, so they are rendered as they are without it.
    fn ensure_view_transition_shadow_root(
        &self,
        cx: &mut JSContext,
    ) -> Option<DomRoot<ShadowRoot>> {
        let document_element = self.GetDocumentElement()?;
        if let Some(shadow_root) = self.view_transitions().shadow_root.get() {
            if document_element
                .shadow_root()
                .is_some_and(|current| current == shadow_root)
            {
                return Some(shadow_root);
            }
        }
        // A shadow tree that is not this one is not a place for the pseudo-elements.
        if document_element.shadow_root().is_some() {
            return None;
        }

        let shadow_root = document_element
            .attach_shadow(
                cx,
                IsUserAgentWidget::Yes,
                ShadowRootMode::Closed,
                false,
                false,
                false,
                SlotAssignmentMode::Named,
            )
            .ok()?;
        shadow_root.upcast::<Node>().mark_in_ua_widget();

        let slot = Element::create(
            cx,
            QualName::new(None, ns!(html), local_name!("slot")),
            None,
            self,
            ElementCreator::ScriptCreated,
            CustomElementCreationMode::Asynchronous,
            None,
        );
        shadow_root
            .upcast::<Node>()
            .AppendChild(cx, slot.upcast::<Node>())
            .ok()?;
        document_element
            .upcast::<Node>()
            .dirty(cx.no_gc(), NodeDamage::Other);

        self.view_transitions().shadow_root.set(Some(&shadow_root));
        Some(shadow_root)
    }
}

impl ViewTransitionMethods<crate::DomTypeHolder> for ViewTransition {
    /// <https://drafts.csswg.org/css-view-transitions-1/#dom-viewtransition-updatecallbackdone>
    fn UpdateCallbackDone(&self, cx: &mut JSContext) -> RootedPromise {
        self.update_callback_done.root(cx)
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#dom-viewtransition-ready>
    fn Ready(&self, cx: &mut JSContext) -> RootedPromise {
        self.ready.root(cx)
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#dom-viewtransition-finished>
    fn Finished(&self, cx: &mut JSContext) -> RootedPromise {
        self.finished.root(cx)
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#dom-viewtransition-skiptransition>
    fn SkipTransition(&self, cx: &mut JSContext) {
        // Step 1. If this's phase is not "done", then skip the view transition for this
        // with an "AbortError" DOMException.
        if self.phase.get() != Phase::Done {
            self.skip(
                cx,
                SkipReason::Error(Error::Abort(Some("The view transition was skipped".into()))),
            );
        }
    }
}
