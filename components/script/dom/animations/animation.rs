/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::AnimationBinding::AnimationPlayState;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::codegen::GenericUnionTypes::DoubleOrCSSNumericValue;
use script_bindings::error::ErrorResult;
use script_bindings::inheritance::Castable;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;
use style::animation::{PendingScriptAnimation, ProgressTimelineSample};
use style::values::computed::{AnimationRangeEnd, AnimationRangeStart};

use crate::dom::animationeffect::AnimationEffect;
use crate::dom::animations::progresstimeline::ProgressTimelineMeasurement;
use crate::dom::bindings::codegen::Bindings::AnimationBinding::AnimationMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::cssunitvalue::CSSUnitValue;
use crate::dom::element::Element;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::keyframeeffect::KeyframeEffect;
use crate::dom::node::{Node, NodeDamage, NodeTraits};
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::scrolltimeline::ScrollTimeline;
use crate::dom::types::AnimationTimeline;
use crate::dom::window::Window;

/// <https://drafts.csswg.org/web-animations-1/#animation>
#[dom_struct]
pub(crate) struct Animation {
    event_target: EventTarget,

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    id: DomRefCell<DOMString>,

    /// <https://drafts.csswg.org/web-animations-1/#timeline>
    timeline: MutNullableDom<AnimationTimeline>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-associated-effect>
    associated_effect: MutNullableDom<AnimationEffect>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-start-time>
    start_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-hold-time>
    hold_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-playback-rate>
    playback_rate: Cell<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#play-state>
    play_state: Cell<AnimationPlayState>,

    /// <https://drafts.csswg.org/web-animations-1/#pending-animation-task>
    pending: Cell<bool>,

    /// <https://drafts.csswg.org/web-animations-1/#current-ready-promise>
    ready_promise: DomRefCell<Option<TracedPromise>>,

    /// <https://drafts.csswg.org/web-animations-1/#current-finished-promise>
    finished_promise: DomRefCell<Option<TracedPromise>>,

    /// The identifier under which this animation is registered with the animations of its
    /// document while it is driven by a scroll or view progress timeline, see
    /// `AnimationManager::register_script_progress_animation`.
    progress_animation_id: Cell<Option<u64>>,

    /// The sample of the progress timeline that this animation holds on to while it is
    /// paused, which is its hold time.
    #[no_trace]
    #[ignore_malloc_size_of = "Defined in Stylo"]
    held_progress_sample: Cell<Option<ProgressTimelineSample>>,

    /// The element that owns this animation while it is on a progress timeline, see
    /// [`Self::sync_progress_timeline_registration`].
    progress_timeline_owner: MutNullableDom<Element>,
}

impl Animation {
    pub(crate) fn new_inherited() -> Self {
        Self {
            event_target: EventTarget::new_inherited(),
            id: DomRefCell::new(DOMString::new()),
            timeline: Default::default(),
            associated_effect: Default::default(),
            start_time: Cell::new(None),
            hold_time: Cell::new(None),
            playback_rate: Cell::new(1.0),
            play_state: Cell::new(AnimationPlayState::Idle),
            pending: Cell::new(false),
            ready_promise: DomRefCell::new(None),
            finished_promise: DomRefCell::new(None),
            progress_animation_id: Cell::new(None),
            held_progress_sample: Cell::new(None),
            progress_timeline_owner: Default::default(),
        }
    }

    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(cx, Box::new(Self::new_inherited()), global, proto)
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Self> {
        Self::new_with_proto(cx, global, None)
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-timeline-of-an-animation>
    fn set_the_timeline(&self, timeline: Option<&AnimationTimeline>) {
        self.timeline.set(timeline);
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-associated-effect-of-an-animation>
    fn set_the_associated_effect(&self, effect: Option<&AnimationEffect>) {
        self.associated_effect.set(effect);
    }

    pub(crate) fn play_auto_rewind(&self, cx: &mut JSContext) {
        self.Play(cx);
    }

    /// The timeline of this animation, if it is a scroll or view progress timeline.
    fn progress_timeline(&self) -> Option<DomRoot<ScrollTimeline>> {
        self.timeline.get().and_then(DomRoot::downcast)
    }

    /// The description of the effect of this animation for the style system, used when it
    /// is driven by a progress timeline.
    pub(crate) fn pending_script_animation(&self, id: u64) -> Option<PendingScriptAnimation> {
        let effect = self
            .associated_effect
            .get()
            .and_then(DomRoot::downcast::<KeyframeEffect>)?;
        Some(effect.pending_script_animation(id))
    }

    /// Sample the progress timeline of this animation against the most recent layout.
    /// The attachment range of an animation created by script is the whole timeline.
    pub(crate) fn sample_progress_timeline(&self) -> ProgressTimelineSample {
        self.sample_progress_timeline_using(&mut |timeline| timeline.measure())
    }

    /// Like [`Self::sample_progress_timeline`], with the measurement of the timeline
    /// supplied by the caller, which can share one measurement between all of the
    /// animations on a timeline.
    pub(crate) fn sample_progress_timeline_using(
        &self,
        measure: &mut dyn FnMut(&ScrollTimeline) -> Option<ProgressTimelineMeasurement>,
    ) -> ProgressTimelineSample {
        if let Some(held_sample) = self.held_progress_sample.get() {
            return held_sample;
        }
        let sample = self
            .progress_timeline()
            .and_then(|timeline| measure(&timeline))
            .map_or(ProgressTimelineSample::Inactive, |measurement| {
                measurement.sample(&AnimationRangeStart::normal(), &AnimationRangeEnd::normal())
            });

        // <https://drafts.csswg.org/web-animations-2/#setting-the-start-time-of-an-animation>
        // A running animation on a progress timeline has an automatically aligned start
        // time: the start of its attachment range if its playback rate is positive or
        // zero and the end of it otherwise. Its current time is
        // (timeline time - start time) × playback rate.
        let playback_rate = self.playback_rate.get();
        match sample {
            ProgressTimelineSample::Active {
                progress,
                at_boundary,
            } if playback_rate != 1. => ProgressTimelineSample::Active {
                progress: if playback_rate < 0. {
                    (progress - 1.) * playback_rate
                } else {
                    progress * playback_rate
                },
                // The ends of the animation only coincide with the limits of the timeline
                // when the animation covers it exactly once, in either direction.
                at_boundary: at_boundary && playback_rate == -1.,
            },
            sample => sample,
        }
    }

    /// The element that owns this animation: the target of its effect, while it is not
    /// idle and is on a scroll or view progress timeline.
    fn progress_timeline_owner_element(&self) -> Option<DomRoot<Element>> {
        if self.play_state.get() == AnimationPlayState::Idle || self.progress_timeline().is_none() {
            return None;
        }
        self.associated_effect
            .get()
            .and_then(DomRoot::downcast::<KeyframeEffect>)?
            .target()
    }

    /// If this animation is playing on a scroll or view progress timeline, hand its effect
    /// to the animations of its document, which sample the timeline once per rendering
    /// update and apply the effect to the computed style of the target. Otherwise make
    /// sure that this animation is not registered there.
    ///
    /// An animation that is already registered stays as it is unless `effect_changed` is
    /// set, which is for changes that need its keyframes to be computed again.
    fn update_progress_timeline_registration(&self, cx: &mut JSContext, effect_changed: bool) {
        self.sync_progress_timeline_registration(cx.no_gc(), effect_changed, None);
    }

    /// See [`Self::update_progress_timeline_registration`]. This maintains two things:
    ///
    /// - The target owns the animation for as long as the animation is not idle and is on
    ///   a progress timeline, whether or not the target is in a document. That keeps an
    ///   animation that script holds no reference to alive exactly as long as its target.
    /// - The animations of the document apply the effect only while the target is
    ///   connected, and in the document of this animation. There is at most one
    ///   registration, identified by `progress_animation_id`.
    ///
    /// `target_is_connected` is supplied by the target while it is being inserted or
    /// removed, when its own flags are not settled.
    pub(crate) fn sync_progress_timeline_registration(
        &self,
        no_gc: &NoGC,
        effect_changed: bool,
        target_is_connected: Option<bool>,
    ) {
        let owner = self.progress_timeline_owner_element();
        let previous_owner = self.progress_timeline_owner.get();
        if owner != previous_owner {
            if let Some(previous_owner) = previous_owner {
                previous_owner.remove_progress_timeline_animation(no_gc, self);
            }
            if let Some(owner) = &owner {
                owner.add_progress_timeline_animation(no_gc, self);
            }
            self.progress_timeline_owner.set(owner.as_deref());
        }

        let document = self.global().as_window().Document();
        let target = owner.filter(|target| {
            target_is_connected.unwrap_or_else(|| target.is_connected()) &&
                target.owner_document() == document
        });
        if target.is_some() && self.progress_animation_id.get().is_some() && !effect_changed {
            return;
        }

        if let Some(id) = self.progress_animation_id.take() {
            document
                .animation_manager()
                .unregister_script_progress_animation(no_gc, id);
        }
        let Some(target) = target else {
            return;
        };
        let id = document
            .animation_manager()
            .register_script_progress_animation(no_gc, self, &target);
        self.progress_animation_id.set(Some(id));
    }

    /// Called when the animations of the document stop applying the effect of this
    /// animation by themselves, because the document stopped animating.
    pub(crate) fn clear_progress_timeline_registration(&self) {
        self.progress_animation_id.set(None);
    }

    /// Mark the target of this animation as needing a restyle, which also requests the
    /// rendering update in which the timeline of this animation is sampled again.
    fn request_progress_timeline_sample(&self, no_gc: &NoGC) {
        if self.progress_animation_id.get().is_some() &&
            let Some(target) = self.progress_timeline_owner.get()
        {
            target.upcast::<Node>().dirty(no_gc, NodeDamage::Style);
        }
    }
}

impl AnimationMethods<crate::DomTypeHolder> for Animation {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        _object: Option<HandleObject>,
        effect: Option<&AnimationEffect>,
        timeline: Option<Option<&AnimationTimeline>>,
    ) -> DomRoot<Self> {
        let animation = Animation::new(cx, window.upcast());

        if let Some(timeline) = timeline.flatten() {
            animation.set_the_timeline(Some(timeline));
        } else {
            let document = window.document_unrooted(cx.no_gc());
            let timeline = document.Timeline();
            animation.set_the_timeline(Some(timeline.upcast()));
        }

        animation.set_the_associated_effect(effect);

        animation
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn Id(&self) -> DOMString {
        self.id.borrow().clone()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn SetId(&self, value: DOMString) {
        *self.id.borrow_mut() = value;
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn GetEffect(&self) -> Option<DomRoot<AnimationEffect>> {
        self.associated_effect.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn SetEffect(&self, cx: &mut JSContext, effect: Option<&AnimationEffect>) {
        self.set_the_associated_effect(effect);
        self.update_progress_timeline_registration(cx, true);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation-effect-timeline-timeline>
    fn GetTimeline(&self) -> Option<DomRoot<AnimationTimeline>> {
        self.timeline.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation-effect-timeline-timeline>
    fn SetTimeline(&self, cx: &mut JSContext, timeline: Option<&AnimationTimeline>) {
        self.set_the_timeline(timeline);
        self.held_progress_sample.set(None);
        self.update_progress_timeline_registration(cx, true);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-starttime>
    fn GetStartTime(&self) -> Option<Finite<f64>> {
        // The start time of an animation on a progress timeline is a percentage that is
        // aligned with the attachment range automatically. It is not exposed, rather
        // than exposed as a number that would be wrong.
        if self.progress_timeline().is_some() {
            return None;
        }
        self.start_time.get().and_then(Finite::new)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-starttime>
    fn SetStartTime(&self, value: Option<Finite<f64>>) {
        // Not supported for an animation on a progress timeline, whose start time stays
        // aligned with its attachment range.
        if self.progress_timeline().is_some() {
            return;
        }
        self.start_time.set(value.map(|v| *v));
        if value.is_some() && self.play_state.get() == AnimationPlayState::Idle {
            self.play_state.set(AnimationPlayState::Running);
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-currenttime>
    fn GetCurrentTime(
        &self,
        cx: &mut JSContext,
    ) -> Option<DoubleOrCSSNumericValue<crate::DomTypeHolder>> {
        // <https://drafts.csswg.org/web-animations-2/#the-current-time-of-an-animation>
        // The current time of an animation on a progress-based timeline is a percentage
        // of the animation's attachment range, which is unresolved while the timeline is
        // inactive.
        if self.progress_timeline().is_some() {
            if self.play_state.get() == AnimationPlayState::Idle {
                return None;
            }
            let ProgressTimelineSample::Active { progress, .. } = self.sample_progress_timeline()
            else {
                return None;
            };
            let percentage = CSSUnitValue::new(cx, &self.global(), progress * 100., "percent");
            return Some(DoubleOrCSSNumericValue::CSSNumericValue(DomRoot::upcast(
                percentage,
            )));
        }

        self.hold_time
            .get()
            .or_else(|| self.start_time.get().map(|_| 0.0))
            .and_then(Finite::new)
            .map(DoubleOrCSSNumericValue::Double)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-currenttime>
    fn SetCurrentTime(
        &self,
        cx: &mut JSContext,
        value: Option<DoubleOrCSSNumericValue<crate::DomTypeHolder>>,
    ) -> ErrorResult {
        // <https://drafts.csswg.org/web-animations-2/#validating-a-css-numberish-time>
        // > If all of the following conditions are true: the animation is associated with
        // > a progress-based timeline, and time is not a CSSNumeric value with percent
        // > units, throw a TypeError.
        // > If all of the following conditions are true: the animation is not associated
        // > with a progress-based timeline, and time is a CSSNumericValue, and the units
        // > of time are not duration units, throw a TypeError.
        if self.progress_timeline().is_some() {
            let progress = match &value {
                None => None,
                Some(DoubleOrCSSNumericValue::CSSNumericValue(numeric_value)) => {
                    match numeric_value.downcast::<CSSUnitValue>() {
                        Some(unit_value) if unit_value.unit() == "percent" => {
                            Some(unit_value.value() / 100.)
                        },
                        _ => {
                            return Err(Error::Type(
                                c"The current time of an animation on a progress-based timeline must be a percentage".to_owned(),
                            ));
                        },
                    }
                },
                Some(DoubleOrCSSNumericValue::Double(_)) => {
                    return Err(Error::Type(
                        c"The current time of an animation on a progress-based timeline must be a percentage".to_owned(),
                    ));
                },
            };
            let Some(progress) = progress else {
                // <https://drafts.csswg.org/web-animations-1/#setting-the-current-time-of-an-animation>
                // > If seek time is an unresolved time value, then: if the current time
                // > is resolved, then throw a TypeError.
                if self.play_state.get() != AnimationPlayState::Idle &&
                    matches!(
                        self.sample_progress_timeline(),
                        ProgressTimelineSample::Active { .. }
                    )
                {
                    return Err(Error::Type(
                        c"The current time of an animation cannot be made unresolved".to_owned(),
                    ));
                }
                return Ok(());
            };
            // A paused or finished animation holds the new time. Seeking an animation
            // that is following its timeline would need a start time that is not
            // aligned with the attachment range, which is not supported: that is
            // reported instead of accepting a time that would not be kept.
            if self.held_progress_sample.get().is_none() {
                return Err(Error::NotSupported(Some(
                    "Seeking a running animation on a progress-based timeline is not supported"
                        .to_owned(),
                )));
            }
            self.held_progress_sample
                .set(Some(ProgressTimelineSample::Active {
                    progress,
                    at_boundary: false,
                }));
            self.update_progress_timeline_registration(cx, false);
            return Ok(());
        }

        let time = match value {
            None => None,
            Some(DoubleOrCSSNumericValue::Double(time)) => Some(*time),
            Some(DoubleOrCSSNumericValue::CSSNumericValue(numeric_value)) => {
                match numeric_value.downcast::<CSSUnitValue>() {
                    Some(unit_value) if unit_value.unit() == "ms" => Some(unit_value.value()),
                    Some(unit_value) if unit_value.unit() == "s" => {
                        Some(unit_value.value() * 1000.)
                    },
                    _ => {
                        return Err(Error::Type(
                            c"The current time of an animation must be a time".to_owned(),
                        ));
                    },
                }
            },
        };
        self.hold_time.set(time);
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playbackrate>
    fn PlaybackRate(&self) -> Finite<f64> {
        Finite::wrap(self.playback_rate.get())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playbackrate>
    fn SetPlaybackRate(&self, cx: &mut JSContext, value: Finite<f64>) {
        self.playback_rate.set(*value);
        self.request_progress_timeline_sample(cx.no_gc());
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playstate>
    fn PlayState(&self) -> AnimationPlayState {
        // An animation on a progress timeline is finished whenever its timeline is at or
        // past the end of the animation, and running again when the timeline moves back.
        if self.play_state.get() == AnimationPlayState::Running &&
            self.progress_timeline().is_some() &&
            let ProgressTimelineSample::Active { progress, .. } = self.sample_progress_timeline() &&
            ((self.playback_rate.get() > 0. && progress >= 1.) ||
                (self.playback_rate.get() < 0. && progress <= 0.))
        {
            return AnimationPlayState::Finished;
        }
        self.play_state.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-pending>
    fn Pending(&self) -> bool {
        self.pending.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-ready>
    fn Ready(&self, cx: &mut JSContext) -> RootedPromise {
        if let Some(existing) = self.ready_promise.borrow().as_ref() {
            return existing.root(cx);
        }
        let promise = Promise::new(cx, &self.global());
        promise.resolve_native(cx, self);
        *self.ready_promise.borrow_mut() = Some(promise.to_traced());
        promise
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-finished>
    fn Finished(&self, cx: &mut JSContext) -> RootedPromise {
        if let Some(existing) = self.finished_promise.borrow().as_ref() {
            return existing.root(cx);
        }
        let promise = Promise::new(cx, &self.global());
        if self.play_state.get() == AnimationPlayState::Finished {
            promise.resolve_native(cx, self);
        }
        *self.finished_promise.borrow_mut() = Some(promise.to_traced());
        promise
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-cancel>
    fn Cancel(&self, cx: &mut JSContext) {
        let was_active = self.play_state.get() != AnimationPlayState::Idle;
        self.start_time.set(None);
        self.hold_time.set(None);
        self.pending.set(false);
        self.play_state.set(AnimationPlayState::Idle);
        self.held_progress_sample.set(None);
        self.update_progress_timeline_registration(cx, false);
        if was_active {
            // Root the promise before it leaves the traced field: creating the error to
            // reject it with can trigger a collection, and nothing else may refer to it.
            let finished = self
                .finished_promise
                .borrow()
                .as_ref()
                .map(|finished| finished.root(cx));
            *self.finished_promise.borrow_mut() = None;
            if let Some(finished) = finished &&
                !finished.is_fulfilled()
            {
                finished.reject_error(cx, Error::Abort(None));
            }
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-finish>
    fn Finish(&self, cx: &mut JSContext) {
        // <https://drafts.csswg.org/web-animations-1/#finish-an-animation>
        // > Set limit as follows: if playback rate > 0, let limit be associated effect
        // > end. Otherwise, let limit be zero. Silently set the current time to limit.
        //
        // An animation on a progress timeline then holds that time instead of following
        // its timeline, until it is played again.
        if self.progress_timeline().is_some() {
            self.held_progress_sample
                .set(Some(ProgressTimelineSample::Active {
                    progress: if self.playback_rate.get() < 0. {
                        0.
                    } else {
                        1.
                    },
                    at_boundary: true,
                }));
        }
        self.pending.set(false);
        self.play_state.set(AnimationPlayState::Finished);
        self.update_progress_timeline_registration(cx, false);
        if let Some(finished) = self.finished_promise.borrow().as_ref() &&
            !finished.is_fulfilled()
        {
            finished.resolve_native(cx, self);
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-play>
    fn Play(&self, cx: &mut JSContext) {
        if self.start_time.get().is_none() {
            self.start_time.set(Some(0.0));
        }
        self.hold_time.set(None);
        self.pending.set(false);
        self.play_state.set(AnimationPlayState::Running);
        self.held_progress_sample.set(None);
        self.update_progress_timeline_registration(cx, false);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-pause>
    fn Pause(&self, cx: &mut JSContext) {
        // An animation on a progress timeline holds the progress that it had when it was
        // paused, whatever its timeline does afterwards.
        if self.progress_timeline().is_some() && self.held_progress_sample.get().is_none() {
            self.held_progress_sample
                .set(Some(self.sample_progress_timeline()));
        }
        self.pause_time_based_state();
        self.update_progress_timeline_registration(cx, false);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-updateplaybackrate>
    fn UpdatePlaybackRate(&self, cx: &mut JSContext, playback_rate: Finite<f64>) {
        self.playback_rate.set(*playback_rate);
        self.request_progress_timeline_sample(cx.no_gc());
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-reverse>
    fn Reverse(&self, cx: &mut JSContext) {
        let rate = self.playback_rate.get();
        self.playback_rate.set(-rate);
        self.Play(cx);
        self.request_progress_timeline_sample(cx.no_gc());
    }
}

impl Animation {
    fn pause_time_based_state(&self) {
        if self.hold_time.get().is_none() {
            self.hold_time
                .set(Some(self.start_time.get().unwrap_or(0.0)));
        }
        self.start_time.set(None);
        self.pending.set(false);
        self.play_state.set(AnimationPlayState::Paused);
    }
}
