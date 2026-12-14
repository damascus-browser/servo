/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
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
use crate::dom::bindings::codegen::Bindings::AnimationBinding::AnimationMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::cssunitvalue::CSSUnitValue;
use crate::dom::element::Element;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::keyframeeffect::KeyframeEffect;
use crate::dom::node::NodeTraits;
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

    /// The effect of this animation and its target, if the effect is one that the style
    /// system can apply: a keyframe effect with a target in the document of this animation.
    fn keyframe_effect_and_target(&self) -> Option<(DomRoot<KeyframeEffect>, DomRoot<Element>)> {
        let effect = self
            .associated_effect
            .get()
            .and_then(DomRoot::downcast::<KeyframeEffect>)?;
        let target = effect.target()?;
        if target.owner_document() != self.global().as_window().Document() {
            return None;
        }
        Some((effect, target))
    }

    /// The description of the effect of this animation for the style system, used when it
    /// is driven by a progress timeline.
    pub(crate) fn pending_script_animation(&self, id: u64) -> Option<PendingScriptAnimation> {
        let (effect, _) = self.keyframe_effect_and_target()?;
        Some(effect.pending_script_animation(id))
    }

    /// Sample the progress timeline of this animation against the most recent layout.
    /// The attachment range of an animation created by script is the whole timeline.
    pub(crate) fn sample_progress_timeline(&self) -> ProgressTimelineSample {
        if let Some(held_sample) = self.held_progress_sample.get() {
            return held_sample;
        }
        self.progress_timeline()
            .and_then(|timeline| timeline.measure())
            .map_or(ProgressTimelineSample::Inactive, |measurement| {
                measurement.sample(&AnimationRangeStart::normal(), &AnimationRangeEnd::normal())
            })
    }

    /// If this animation is playing on a scroll or view progress timeline, hand its effect
    /// to the animations of its document, which sample the timeline once per rendering
    /// update and apply the effect to the computed style of the target. Otherwise make
    /// sure that this animation is not registered there.
    ///
    /// An animation that is already registered stays as it is unless `effect_changed` is
    /// set, which is for changes that need its keyframes to be computed again.
    fn update_progress_timeline_registration(&self, cx: &mut JSContext, effect_changed: bool) {
        let target = if self.play_state.get() != AnimationPlayState::Idle &&
            self.progress_timeline().is_some()
        {
            self.keyframe_effect_and_target().map(|(_, target)| target)
        } else {
            None
        };
        if target.is_some() && self.progress_animation_id.get().is_some() && !effect_changed {
            return;
        }

        let document = self.global().as_window().Document();
        if let Some(id) = self.progress_animation_id.take() {
            document
                .animation_manager()
                .unregister_script_progress_animation(cx.no_gc(), id);
        }
        let Some(target) = target else {
            return;
        };
        let id = document
            .animation_manager()
            .register_script_progress_animation(cx.no_gc(), self, &target);
        self.progress_animation_id.set(Some(id));
    }

    /// Called when the animations of the document stop tracking this animation because
    /// its target left the document.
    pub(crate) fn clear_progress_timeline_registration(&self) {
        self.progress_animation_id.set(None);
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
        self.start_time.get().and_then(Finite::new)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-starttime>
    fn SetStartTime(&self, value: Option<Finite<f64>>) {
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
            // A paused animation holds the new time. A running animation is aligned with
            // its timeline again when the timeline is next sampled, so nothing is kept.
            if let Some(progress) = progress &&
                self.play_state.get() == AnimationPlayState::Paused
            {
                self.held_progress_sample
                    .set(Some(ProgressTimelineSample::Active {
                        progress,
                        at_boundary: false,
                    }));
                self.update_progress_timeline_registration(cx, false);
            }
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
    fn SetPlaybackRate(&self, value: Finite<f64>) {
        self.playback_rate.set(*value);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playstate>
    fn PlayState(&self) -> AnimationPlayState {
        // An animation on a progress timeline is finished whenever its timeline is at or
        // past the end of the animation, and running again when the timeline moves back.
        if self.play_state.get() == AnimationPlayState::Running &&
            self.progress_timeline().is_some() &&
            let ProgressTimelineSample::Active { progress, .. } = self.sample_progress_timeline() &&
            progress >= 1.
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
        if was_active &&
            let Some(finished) = self.finished_promise.borrow_mut().take() &&
            !finished.is_fulfilled()
        {
            finished.reject_error(cx, Error::Abort(None));
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-finish>
    fn Finish(&self, cx: &mut JSContext) {
        self.pending.set(false);
        self.play_state.set(AnimationPlayState::Finished);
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
    fn UpdatePlaybackRate(&self, playback_rate: Finite<f64>) {
        self.playback_rate.set(*playback_rate);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-reverse>
    fn Reverse(&self, cx: &mut JSContext) {
        let rate = self.playback_rate.get();
        self.playback_rate.set(-rate);
        self.Play(cx);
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
