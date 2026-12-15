/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::CString;
use std::ops::ControlFlow;
use std::ptr::NonNull;
use std::sync::LazyLock;

use cssparser::Parser;
use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::{
    ConversionResult, FromJSValConvertible, ToJSValConvertible, jsstr_to_string,
};
use js::gc::{HandleValue, RootedVec};
use js::jsapi::{Heap, JS_GetPropertyById, JSITER_OWNONLY, JSObject};
use js::jsval::{ObjectValue, UndefinedValue};
use js::rust::{
    ForOfIterationFailure, HandleObject, IdVector, IntoHandle, IntoMutableHandle, for_of,
};
use rustc_hash::FxHashMap;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::AnimationEffectBinding::{
    FillMode, OptionalEffectTiming, PlaybackDirection,
};
use script_bindings::codegen::GenericBindings::KeyframeEffectBinding::{
    BaseKeyframe, CompositeOperationOrAuto,
};
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::codegen::GenericUnionTypes::UnrestrictedDoubleOrKeyframeEffectOptions;
use script_bindings::conversions::StringificationBehavior;
use script_bindings::error::{Error, ErrorResult, Fallible};
use script_bindings::inheritance::Castable;
use script_bindings::js::{
    GetPropertyKeys, JS_DefineProperty, JS_GetProperty, JS_IdToValue, JS_NewObject, PropertyFlags,
};
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;
use style::animation::{PendingScriptAnimation, ScriptKeyframe};
use style::parser::{Parse, ParserContext};
use style::properties::generated::PropertyDeclaration;
use style::properties::{
    Importance, LonghandId, NonCustomPropertyId, PropertyDeclarationBlock, PropertyId,
    SourcePropertyDeclaration,
};
use style::stylesheets::CssRuleType;
use style::values::computed::{AnimationComposition, TimingFunction as ComputedTimingFunction};
use style::values::generics::easing::TimingKeyword;
use style::values::specified::TimingFunction;
use style_traits::{CssWriter, ParsingMode, ToCss};

use crate::css::css::parser_context_for_document;
use crate::dom::Document;
use crate::dom::animationeffect::AnimationEffect;
use crate::dom::bindings::codegen::Bindings::KeyframeEffectBinding::{
    BaseComputedKeyframe, KeyframeEffectMethods,
};
use crate::dom::bindings::codegen::UnionTypes::UnrestrictedDoubleOrString;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::element::Element;
use crate::dom::window::Window;

/// <https://drafts.csswg.org/web-animations-1/#keyframeeffect>
#[dom_struct]
pub(crate) struct KeyframeEffect {
    animationeffect: AnimationEffect,

    /// <https://drafts.csswg.org/web-animations-1/#effect-target-target-element>
    // FIXME: Store a target pseudo-selector
    // to fully match the concept of the effect target
    //
    // https://drafts.csswg.org/web-animations-1/#effect-target-target-pseudo-selector
    // https://drafts.csswg.org/web-animations-1/#keyframe-effect-effect-target.
    target_element: MutNullableDom<Element>,

    /// <https://drafts.csswg.org/web-animations-1/#keyframe>
    keyframes: DomRefCell<Vec<Keyframe>>,
}

impl KeyframeEffect {
    pub(crate) fn new_inherited(window: &Window) -> Self {
        Self {
            animationeffect: AnimationEffect::new_inherited(window),
            target_element: Default::default(),
            keyframes: Default::default(),
        }
    }

    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(cx, Box::new(Self::new_inherited(window)), window, proto)
    }

    pub(crate) fn new(cx: &mut JSContext, window: &Window) -> DomRoot<Self> {
        Self::new_with_proto(cx, window, None)
    }
}

impl KeyframeEffect {
    /// <https://drafts.csswg.org/web-animations-1/#effect-target-target-element>
    pub(crate) fn target(&self) -> Option<DomRoot<Element>> {
        self.target_element.get()
    }

    /// Describe this effect to the style system, which computes its keyframes against the
    /// style of the target element and applies them according to the progress of a scroll
    /// or view progress timeline.
    pub(crate) fn pending_script_animation(&self, id: u64) -> PendingScriptAnimation {
        let effect = self.upcast::<AnimationEffect>();
        let document = effect.window().Document();
        let keyframes = self.keyframes.borrow();

        // <https://drafts.csswg.org/web-animations-1/#compute-missing-keyframe-offsets>
        let mut offsets: Vec<Option<f64>> = keyframes
            .iter()
            .map(|keyframe| keyframe.offset.map(|offset| offset.clamp(0., 1.)))
            .collect();
        let keyframe_count = offsets.len();
        // > 2. If keyframes contains more than one keyframe and the computed keyframe
        // > offset of the first keyframe in keyframes is null, set the computed keyframe
        // > offset of the first keyframe to 0.
        if keyframe_count > 1 && offsets[0].is_none() {
            offsets[0] = Some(0.);
        }
        // > 3. If the computed keyframe offset of the last keyframe in keyframes is null,
        // > set its computed keyframe offset to 1.
        if let Some(last) = offsets.last_mut() {
            last.get_or_insert(1.);
        }
        // > 4. For each pair of keyframes A and B where all keyframes between A and B have
        // > a null computed keyframe offset, calculate the computed keyframe offset of
        // > each keyframe between A and B [by spacing them evenly].
        let mut previous_resolved = 0;
        for index in 1..keyframe_count {
            let Some(end_offset) = offsets[index] else {
                continue;
            };
            let start_offset = offsets[previous_resolved].unwrap_or(0.);
            let gap = index - previous_resolved;
            for (step, offset) in offsets[previous_resolved + 1..index].iter_mut().enumerate() {
                *offset = Some(
                    start_offset + (end_offset - start_offset) * (step + 1) as f64 / gap as f64,
                );
            }
            previous_resolved = index;
        }

        let urlextradata = document.url().into_url().into();
        let parser_context = parser_context_for_document(
            &document,
            CssRuleType::Style,
            ParsingMode::DEFAULT,
            &urlextradata,
        );
        let mut script_keyframes: Vec<ScriptKeyframe> = keyframes
            .iter()
            .zip(offsets)
            .map(|(keyframe, offset)| {
                let mut declarations = PropertyDeclarationBlock::new();
                for declaration in keyframe.declarations.iter() {
                    for property_declaration in declaration.block.normal_declaration_iter() {
                        declarations.push(property_declaration.clone(), Importance::Normal);
                    }
                }
                let easing = keyframe.easing_function.str();
                let mut parser = Parser::new(&easing);
                let timing_function = TimingFunction::parse(&parser_context, &mut parser)
                    .map(|timing_function| timing_function.to_computed_value_without_context())
                    .unwrap_or(ComputedTimingFunction::Keyword(TimingKeyword::Linear));
                ScriptKeyframe {
                    offset: offset.unwrap_or(1.),
                    declarations,
                    timing_function,
                    composition: match keyframe.composite {
                        CompositeOperationOrAuto::Replace => Some(AnimationComposition::Replace),
                        CompositeOperationOrAuto::Add => Some(AnimationComposition::Add),
                        CompositeOperationOrAuto::Accumulate => {
                            Some(AnimationComposition::Accumulate)
                        },
                        CompositeOperationOrAuto::Auto => None,
                    },
                }
            })
            .collect();
        script_keyframes.sort_by(|a, b| a.offset.total_cmp(&b.offset));

        let timing = effect.timing_for_progress_timeline();
        PendingScriptAnimation {
            id,
            keyframes: script_keyframes,
            fill_mode: timing.fill_mode,
            direction: timing.direction,
            iteration_count: timing.iteration_count,
            duration: timing.duration,
            delay: timing.delay,
            composition: AnimationComposition::Replace,
        }
    }
}

impl KeyframeEffectMethods<crate::DomTypeHolder> for KeyframeEffect {
    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-keyframeeffect>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        _: Option<HandleObject>,
        target: Option<&Element>,
        keyframes: HandleValue,
        options: UnrestrictedDoubleOrKeyframeEffectOptions,
    ) -> Fallible<DomRoot<KeyframeEffect>> {
        KeyframeEffect::construct(cx, window, target, keyframes, options)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-getkeyframes>
    fn GetKeyframes(
        &self,
        cx: &mut JSContext,
        result: &mut RootedVec<'_, Box<Heap<*mut JSObject>>>,
    ) -> Fallible<()> {
        let window = self.upcast::<AnimationEffect>().window();

        // Step 1. Let result be an empty sequence of objects.
        debug_assert!(result.is_empty());

        // Step 2. Let keyframes be one of the following:
        // If this keyframe effect is associated with a CSSAnimation, and its keyframes have not been replaced
        // by a successful call to setKeyframes(),
        // the computed keyframes for this keyframe effect.
        // Otherwise,
        // the result of applying the procedure compute missing keyframe offsets to the keyframes for this keyframe effect.
        // TODO: We don't compute missing keyframe offsets yet. But that will likely happen in stylo, not here.
        let keyframes = self.keyframes.borrow();

        // Step 3. For each keyframe in keyframes perform the following steps:
        for keyframe in keyframes.iter() {
            // Step 3.1 Initialize a dictionary object, output keyframe, using the following definition:
            // TODO Step 3.2 Set the offset, computedOffset, easing, and composite members of output keyframe
            // to the respective keyframe offset, computed keyframe offset, keyframe-specific easing function,
            // and keyframe-specific composite operation values of keyframe.
            let base_keyframe = BaseComputedKeyframe {
                composite: keyframe.composite,
                offset: keyframe.offset,
                // FIXME: We don't post-process the offset of keyframes to find suitable offset values for null
                // keyframe offsets yet, so we just use the offset as-is.
                computedOffset: keyframe.offset,
                easing: keyframe.easing_function.clone(),
            };
            rooted!(&in(cx) let mut output_keyframe = JS_NewObject(cx, None));
            base_keyframe.to_jsobject(cx, output_keyframe.handle_mut());

            // Step 3.3 For each animation property-value pair declaration in keyframe, perform the following steps:
            for property_value_pair in &keyframe.declarations {
                debug_assert!(property_value_pair.property_id.is_animatable());

                // Step 3.3.1 Let property name be the result of applying the animation property name to IDL attribute
                // name algorithm to the property name of declaration.
                let mut property_name = String::new();
                let mut writer = CssWriter::new(&mut property_name);
                if property_value_pair.property_id.to_css(&mut writer).is_err() {
                    continue;
                }
                let property_name = animation_property_name_to_idl_attribute_name(&property_name);

                // Step 3.3.2 Let IDL value be the result of serializing the property value of declaration
                // by passing declaration to the algorithm to serialize a CSS value [CSSOM].
                let mut value_string = String::new();
                let is_single_value_value_to_css = {
                    let mut layout = window.layout_mut();
                    property_value_pair.block.single_value_to_css(
                        &property_value_pair.property_id,
                        &mut value_string,
                        None,
                        layout.stylist_mut(),
                    )
                };
                if is_single_value_value_to_css.is_err() {
                    continue;
                }

                // Step 3.3.3 Let value be the result of converting IDL value to an ECMAScript String value.
                rooted!(&in(cx) let mut value = UndefinedValue());
                value_string.to_jsval(cx, value.handle_mut());

                // Step 3.3.4 Call the [[DefineOwnProperty]] internal method on output keyframe with property
                // name property name, Property Descriptor { [[Writable]]: true, [[Enumerable]]: true, [[Configurable]]:
                // true, [[Value]]: value } and Boolean flag false.
                let Ok(property_name) = CString::new(property_name) else {
                    continue;
                };

                let success = JS_DefineProperty(
                    cx,
                    output_keyframe.handle(),
                    &property_name,
                    value.handle(),
                    PropertyFlags::ENUMERABLE |
                        PropertyFlags::WRITABLE |
                        PropertyFlags::CONFIGURABLE,
                );
                if !success {
                    if cfg!(debug_assertions) {
                        unreachable!("Setting a property on output_keyframe should never fail");
                    }
                    return Err(Error::Operation(None));
                }
            }

            // Step 3.4 Append output keyframe to result.
            result.push(Heap::boxed(output_keyframe.get()))
        }

        // Step 4. Return result.
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-setkeyframes>
    fn SetKeyframes(&self, cx: &mut JSContext, keyframes: HandleValue) -> ErrorResult {
        self.set_keyframes(cx, keyframes)
    }
}

impl KeyframeEffect {
    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-keyframeeffect>
    ///
    /// `keyframes` is a handle to a rooted value, never a copy of the object pointer: the
    /// steps before the keyframes are processed can trigger a GC, which can move the object.
    pub(crate) fn construct(
        cx: &mut JSContext,
        window: &Window,
        target: Option<&Element>,
        keyframes: HandleValue,
        options: UnrestrictedDoubleOrKeyframeEffectOptions,
    ) -> Fallible<DomRoot<KeyframeEffect>> {
        // Step 1. Create a new KeyframeEffect object, effect.
        let effect = KeyframeEffect::new(cx, window);

        // Step 2. Set the target element of effect to target.
        effect.target_element.set(target);

        // TODO: Step 3. Set the target pseudo-selector to the result corresponding to
        // the first matching condition below:

        // Step 4. Let timing input be the result corresponding to the first matching
        // condition below:
        // > If options is a KeyframeEffectOptions object, let timing input be options.
        // > Otherwise (if options is a double), let timing input be a new EffectTiming
        // > object with all members set to their default values and duration set to options.
        let timing_input = match &options {
            UnrestrictedDoubleOrKeyframeEffectOptions::UnrestrictedDouble(duration) => {
                OptionalEffectTiming {
                    delay: Some(Finite::wrap(0.)),
                    direction: Some(PlaybackDirection::Normal),
                    duration: Some(UnrestrictedDoubleOrString::UnrestrictedDouble(*duration)),
                    easing: None,
                    endDelay: Some(Finite::wrap(0.)),
                    fill: Some(FillMode::Auto),
                    iterationStart: Some(Finite::wrap(0.)),
                    iterations: Some(1.),
                }
            },
            UnrestrictedDoubleOrKeyframeEffectOptions::KeyframeEffectOptions(options) => {
                let timing = &options.parent;
                OptionalEffectTiming {
                    delay: Some(timing.delay),
                    direction: Some(timing.direction),
                    duration: Some(match &timing.duration {
                        UnrestrictedDoubleOrString::UnrestrictedDouble(duration) => {
                            UnrestrictedDoubleOrString::UnrestrictedDouble(*duration)
                        },
                        UnrestrictedDoubleOrString::String(string) => {
                            UnrestrictedDoubleOrString::String(string.clone())
                        },
                    }),
                    easing: Some(timing.easing.clone()),
                    endDelay: Some(timing.endDelay),
                    fill: Some(timing.fill),
                    iterationStart: Some(timing.iterationStart),
                    iterations: Some(timing.iterations),
                }
            },
        };

        // Step 5. Call the procedure to update the timing properties of an animation effect of
        // effect from timing input.
        // If that procedure causes an exception to be thrown, propagate the exception and abort this procedure.
        //
        // TODO: The exception is not propagated yet, which leaves the timing of the effect
        // at its default values when the input is invalid.
        let _ = effect
            .upcast::<AnimationEffect>()
            .update_the_timing_properties(&timing_input);

        // TODO: Step 6. If options is a KeyframeEffectOptions object, assign the composite property of effect
        // to the corresponding value from options.
        //
        // When assigning this property, the error-handling defined for the corresponding setter on the
        //  KeyframeEffect interface is applied. If the setter requires an exception to be thrown for the value
        //  specified by options, this procedure must throw the same exception and abort all further steps.

        // Step 7. Initialize the set of keyframes by performing the procedure defined for setKeyframes()
        // passing keyframes as the input.
        effect.set_keyframes(cx, keyframes)?;

        Ok(effect)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-setkeyframes>
    fn set_keyframes(&self, cx: &mut JSContext, keyframes: HandleValue) -> ErrorResult {
        // The argument is an `object?`: anything else is not a set of keyframes.
        if !keyframes.is_null_or_undefined() && !keyframes.is_object() {
            return Err(Error::Type(
                c"Keyframes must be an object or null".to_owned(),
            ));
        }
        rooted!(&in(cx) let keyframes_object = if keyframes.is_object() {
            keyframes.to_object()
        } else {
            std::ptr::null_mut()
        });

        // > This effect’s set of keyframes is replaced with the result of performing the procedure to
        // > process a keyframes argument. If that procedure throws an exception, this effect’s
        // > keyframes are not modified.
        let document = self.upcast::<AnimationEffect>().window().Document();
        let keyframes = process_a_keyframes_argument(cx, &document, keyframes_object.handle())?;
        *self.keyframes.safe_borrow_mut(cx.no_gc()) = keyframes;
        Ok(())
    }
}

/// <https://drafts.csswg.org/web-animations-1/#process-a-keyframes-argument>
fn process_a_keyframes_argument(
    cx: &mut JSContext,
    document: &Document,
    keyframes_object: HandleObject,
) -> Fallible<Vec<Keyframe>> {
    // Step 1. If object is null, return an empty sequence of keyframes.
    if keyframes_object.is_null() {
        return Ok(Vec::new());
    }

    // Step 2. Let processed keyframes be an empty sequence of keyframes.

    // Step 3. Let method be the result of GetMethod(object, @@iterator).
    // Step 4. Check the completion record of method.
    // Step 5. Perform the steps corresponding to the first matching condition below:
    //
    // Iterating can run script and trigger a GC that moves the object, so from here on
    // it is only ever reached through a root.
    rooted!(&in(cx) let iterable = ObjectValue(keyframes_object.get()));
    let mut keyframes = Vec::new();
    let result = for_of(cx, iterable.handle(), |cx, iterator_element| {
        // Step 5.3.4 Let nextItem be IteratorValue(next).
        // Step 5.3.5 Check the completion record of nextItem.
        // Note: This happens inside the "for_of" call.

        // Step 5.3.6 If Type(nextItem) is not Undefined, Null or Object, then throw a TypeError
        // and abort these steps.
        if !iterator_element.is_null_or_undefined() && !iterator_element.is_object() {
            return Err(ForOfIterationFailure::Other(Error::Type(
                c"Keyframe must be an object, null or undefined".to_owned(),
            )));
        }

        // Step 5.3.7 Append to processed keyframes the result of running the procedure to process a
        // keyframe-like object passing nextItem as the keyframe input with the allow lists flag set to false.
        keyframes.push(process_a_keyframe_like_object(
            cx,
            document,
            iterator_element,
        )?);

        Ok(ControlFlow::Continue(()))
    });
    match result {
        Ok(()) => Ok(keyframes),
        Err(ForOfIterationFailure::ValueIsNotIterable) => {
            // Step 5, Otherwise:
            process_a_property_indexed_keyframe(cx, document, keyframes_object)
        },
        Err(ForOfIterationFailure::JSFailed) => Err(Error::JSFailed),
        Err(ForOfIterationFailure::Other(error)) => Err(error),
    }
}

/// The steps of <https://drafts.csswg.org/web-animations-1/#process-a-keyframes-argument>
/// for an object that is not iterable, which is a "property-indexed keyframe": each of its
/// properties holds the list of the values that the property takes over the keyframes,
/// as in `{ opacity: [0, 1], transform: ["none", "scale(2)"] }`.
///
/// The `composite` member is not supported: all keyframes use the composite operation of
/// the effect.
#[expect(unsafe_code)]
fn process_a_property_indexed_keyframe(
    cx: &mut JSContext,
    document: &Document,
    object: HandleObject,
) -> Fallible<Vec<Keyframe>> {
    fn conversion_result<T>(
        result: Result<ConversionResult<T>, ()>,
        what: &'static std::ffi::CStr,
    ) -> Fallible<T> {
        match result {
            Ok(ConversionResult::Success(value)) => Ok(value),
            Ok(ConversionResult::Failure(_)) => Err(Error::Type(what.to_owned())),
            Err(()) => Err(Error::JSFailed),
        }
    }

    let urlextradata = document.url().into_url().into();
    let mut parser_context = parser_context_for_document(
        document,
        CssRuleType::Style,
        ParsingMode::DEFAULT,
        &urlextradata,
    );

    // > 1. Let property-indexed keyframe be the result of running the procedure to
    // > process a keyframe-like object passing object as the keyframe input and with the
    // > allow lists flag set to true.
    let mut ids = IdVector::new(cx);
    if !GetPropertyKeys(cx, object, JSITER_OWNONLY, ids.handle_mut()) {
        return Err(Error::JSFailed);
    }

    // > 2. For each member, m, in property-indexed keyframe, perform the following steps:
    // >   1. Let property name be the key for m.
    // >   2. If property name is "composite", or "easing", or "offset", skip the
    // >      remaining steps in this loop and continue from the next member.
    // >   3. Let property values be the value for m.
    // >   4. Let property keyframes be an empty sequence of keyframes.
    // >   5. For each value, v, in property values: let k be a new keyframe with a null
    // >      keyframe offset; add the property-value pair, property name → v, to k;
    // >      append k to property keyframes.
    // >   6. Apply the procedure to compute missing keyframe offsets to property keyframes.
    // >   7. Add keyframes in property keyframes to processed keyframes.
    // > 3. Sort processed keyframes by the computed keyframe offset of each keyframe in
    // >    increasing order.
    // > 4. Merge adjacent keyframes in processed keyframes when they have equal computed
    // >    keyframe offsets.
    //
    // This keeps the merged keyframes sorted by their computed offset as it goes.
    let mut processed_keyframes: Vec<(f64, Keyframe)> = Vec::new();
    for id in ids.iter() {
        rooted!(&in(cx) let id = *id);
        if !id.is_string() {
            continue;
        }
        rooted!(&in(cx) let mut key_value = UndefinedValue());
        if !JS_IdToValue(cx, id.handle().get(), key_value.handle_mut()) {
            continue;
        }
        rooted!(&in(cx) let js_string = key_value.to_string());
        let Some(js_string) = NonNull::new(js_string.get()) else {
            continue;
        };
        let property_name = unsafe { jsstr_to_string(cx, js_string) };
        let Some(property_id) = lookup_css_property_by_idl_attribute_name(&property_name) else {
            continue;
        };

        rooted!(&in(cx) let mut raw_value = UndefinedValue());
        if !unsafe {
            JS_GetPropertyById(
                cx.raw_cx(),
                object.into_handle(),
                id.handle().into_handle(),
                raw_value.handle_mut().into_handle_mut(),
            )
        } {
            return Err(Error::JSFailed);
        }
        // > If allow lists is true, let property values be the result of converting raw
        // > value to IDL type (DOMString or sequence<DOMString>).
        let property_values = if raw_value.is_object() {
            conversion_result(
                Vec::<DOMString>::from_jsval(
                    cx,
                    raw_value.handle(),
                    StringificationBehavior::Default,
                ),
                c"The values of a property of a keyframe must be strings",
            )?
        } else {
            vec![conversion_result(
                DOMString::from_jsval(cx, raw_value.handle(), StringificationBehavior::Default),
                c"The value of a property of a keyframe must be a string",
            )?]
        };

        let value_count = property_values.len();
        for (index, property_value) in property_values.iter().enumerate() {
            // <https://drafts.csswg.org/web-animations-1/#compute-missing-keyframe-offsets>
            let computed_offset = if value_count == 1 {
                1.
            } else {
                index as f64 / (value_count - 1) as f64
            };
            let position = match processed_keyframes
                .binary_search_by(|(offset, _)| offset.total_cmp(&computed_offset))
            {
                Ok(position) => position,
                Err(position) => {
                    processed_keyframes.insert(
                        position,
                        (
                            computed_offset,
                            Keyframe {
                                offset: None,
                                easing_function: DOMString::from_static("linear"),
                                composite: CompositeOperationOrAuto::Auto,
                                declarations: Vec::new(),
                            },
                        ),
                    );
                    position
                },
            };
            if let Some(declaration) = parse_single_property_declaration(
                property_id,
                &property_value.str(),
                &mut parser_context,
            ) {
                processed_keyframes[position]
                    .1
                    .declarations
                    .push(declaration);
            }
        }
    }
    let mut processed_keyframes: Vec<Keyframe> = processed_keyframes
        .into_iter()
        .map(|(_, keyframe)| keyframe)
        .collect();

    // > 5. Let offsets be a sequence of nullable double values assigned based on the type
    // >    of the "offset" member of the property-indexed keyframe.
    // > 6. Assign each value in offsets to the keyframe offset of the keyframe with
    // >    corresponding position in processed keyframes until the end of either sequence
    // >    is reached.
    rooted!(&in(cx) let mut member = UndefinedValue());
    if !JS_GetProperty(cx, object, c"offset", member.handle_mut()) {
        return Err(Error::JSFailed);
    }
    let offsets = if member.is_undefined() {
        Vec::new()
    } else if member.is_object() {
        conversion_result(
            Vec::<Option<Finite<f64>>>::from_jsval(cx, member.handle(), ()),
            c"The offsets of keyframes must be finite numbers or null",
        )?
    } else {
        vec![conversion_result(
            Option::<Finite<f64>>::from_jsval(cx, member.handle(), ()),
            c"The offset of a keyframe must be a finite number or null",
        )?]
    };
    for (keyframe, offset) in processed_keyframes.iter_mut().zip(offsets) {
        keyframe.offset = offset;
    }

    // > 7. Let easings be a sequence of DOMString values assigned based on the type of
    // >    the "easing" member of the property-indexed keyframe.
    // > 8. If easings is an empty sequence, let it be a sequence of length one containing
    // >    the single value "linear".
    // > 9. If easings has fewer items than processed keyframes, repeat the elements in
    // >    easings successively starting from the beginning of the list until easings
    // >    has as many items as processed keyframes.
    // > 10. If easings has more items than processed keyframes, store the excess items as
    // >     unused easings.
    // > 11. Assign each value in easings to a property named "easing" on the keyframe
    // >     with the corresponding position in processed keyframes.
    if !JS_GetProperty(cx, object, c"easing", member.handle_mut()) {
        return Err(Error::JSFailed);
    }
    let easings = if member.is_undefined() {
        Vec::new()
    } else if member.is_object() {
        conversion_result(
            Vec::<DOMString>::from_jsval(cx, member.handle(), StringificationBehavior::Default),
            c"The easings of keyframes must be strings",
        )?
    } else {
        vec![conversion_result(
            DOMString::from_jsval(cx, member.handle(), StringificationBehavior::Default),
            c"The easing of a keyframe must be a string",
        )?]
    };
    if !easings.is_empty() {
        for (keyframe, easing) in processed_keyframes.iter_mut().zip(easings.iter().cycle()) {
            keyframe.easing_function = easing.clone();
        }
    }

    Ok(processed_keyframes)
}

/// <https://drafts.csswg.org/web-animations-1/#keyframe>
#[derive(JSTraceable, MallocSizeOf)]
struct Keyframe {
    offset: Option<Finite<f64>>,
    easing_function: DOMString,
    composite: CompositeOperationOrAuto,
    declarations: Vec<KeyframePropertyDeclaration>,
}

#[derive(JSTraceable, MallocSizeOf)]
struct KeyframePropertyDeclaration {
    #[no_trace]
    property_id: PropertyId,
    /// The block is known to only contain declarations for `property_id`. There might
    /// be more than one value if `property_id` is a shorthand.
    #[no_trace]
    block: PropertyDeclarationBlock,
}

/// <https://drafts.csswg.org/web-animations-1/#process-a-keyframe-like-object>
fn process_a_keyframe_like_object(
    cx: &mut JSContext,
    document: &Document,
    keyframe_input: HandleValue,
) -> Fallible<Keyframe> {
    // Step 1. Run the procedure to convert an ECMAScript value to a dictionary type [WEBIDL] with keyframe input
    // as the ECMAScript value, and the dictionary type depending on the value of the allow lists flag as follows:
    // If allow lists is true,
    // Use the following dictionary type:
    //
    // dictionary BasePropertyIndexedKeyframe {
    //   (double? or sequence<double?>)                         offset = [];
    //   (DOMString or sequence<DOMString>)                     easing = [];
    //   (CompositeOperationOrAuto or sequence<CompositeOperationOrAuto>) composite = [];
    // };
    //
    // Otherwise,
    //     Use the following dictionary type:
    //
    //     dictionary BaseKeyframe {
    //       double?                  offset = null;
    //       DOMString                easing = "linear";
    //       CompositeOperationOrAuto composite = "auto";
    //     };
    //
    // Store the result of this procedure as keyframe output.
    //
    // Note: 'allow lists' is currently never true.
    // Use the following dictionary type:
    let Ok(keyframe_output) = BaseKeyframe::from_jsval(cx, keyframe_input, ()) else {
        return Err(Error::JSFailed);
    };
    let ConversionResult::Success(keyframe_output) = keyframe_output else {
        return Err(Error::Operation(None));
    };
    let mut keyframe_output = Keyframe {
        offset: keyframe_output.offset,
        easing_function: keyframe_output.easing,
        composite: keyframe_output.composite,
        declarations: Vec::new(),
    };

    // Step 2. If keyframe input is null or undefined, return keyframe output.
    if keyframe_input.is_null_or_undefined() {
        return Ok(keyframe_output);
    }

    // From Step 3 onwards our implementation diverges from the specification. The spec
    // wants us to build a list of animatable CSS properties and a list of properties on
    // the object, then compute the union between the two.
    //
    // Instead, we iterate over all properties on the object and then check if they correspond
    // to an animatable property.
    let urlextradata = document.url().into_url().into();
    let mut parser_context = parser_context_for_document(
        document,
        CssRuleType::Style,
        ParsingMode::DEFAULT,
        &urlextradata,
    );
    rooted!(&in(cx) let object = keyframe_input.to_object());

    // Steps 2 - 6 are in get_property_declarations
    keyframe_output.declarations =
        get_property_declarations(cx, object.handle(), &mut parser_context)?;

    // Step 7. Return keyframe output.
    Ok(keyframe_output)
}

/// Implements Step 2-6 of  <https://drafts.csswg.org/web-animations-1/#process-a-keyframe-like-object>.
#[expect(unsafe_code)]
fn get_property_declarations(
    cx: &mut JSContext,
    object: HandleObject,
    parser_context: &mut ParserContext<'_>,
) -> Fallible<Vec<KeyframePropertyDeclaration>> {
    // The spec tells us to iterate over all animatable properties and see if they're defined
    // on the object. Instead we can iterate over the own properties of the object and see
    // if they're animated properties, that's easier.
    let mut ids = IdVector::new(cx);
    if !GetPropertyKeys(cx, object, JSITER_OWNONLY, ids.handle_mut()) {
        return Ok(Vec::new());
    }

    let mut declarations = Vec::with_capacity(ids.len());
    for id in ids.iter() {
        rooted!(&in(cx) let id = *id);

        // See if the id for the current property on the object represents a animatable CSS property.
        if !id.is_string() {
            continue;
        }
        rooted!(&in(cx) let mut key_value = UndefinedValue());
        if !JS_IdToValue(cx, id.handle().get(), key_value.handle_mut()) {
            continue;
        }
        rooted!(&in(cx) let js_string = key_value.to_string());
        let Some(js_string) = NonNull::new(js_string.get()) else {
            continue;
        };
        let property_name = unsafe { jsstr_to_string(cx, js_string) };

        let Some(property_id) = lookup_css_property_by_idl_attribute_name(&property_name) else {
            continue;
        };
        debug_assert!(property_id.is_animatable());

        // Step 6.1 Let raw value be the result of calling the [[Get]] internal method on keyframe input,
        // with property name as the property key and keyframe input as the receiver.
        // Step 6.2 Check the completion record of raw value.
        rooted!(&in(cx) let mut property_value = UndefinedValue());
        if !unsafe {
            JS_GetPropertyById(
                cx.raw_cx(),
                object.into_handle(),
                id.handle().into_handle(),
                property_value.handle_mut().into_handle_mut(),
            )
        } {
            continue;
        }

        // Step 6.3 Convert raw value to a DOMString or to a sequence of DOMStrings property values as follows:
        // If allow lists is true, [..] (Note: We don't implement "allow lists")
        // Otherwise,
        // Let property values be the result of converting raw value to a DOMString using the procedure
        // for converting an ECMAScript value to a DOMString [WEBIDL].
        let property_value = match DOMString::from_jsval(
            cx,
            property_value.handle(),
            StringificationBehavior::Default,
        ) {
            Ok(ConversionResult::Success(property_value)) => property_value,
            Ok(ConversionResult::Failure(error_message)) => {
                return Err(Error::Operation(
                    error_message
                        .to_str()
                        .ok()
                        .map(|message| message.to_owned()),
                ));
            },
            Err(_) => return Err(Error::JSFailed),
        };

        // Step 6.4 Calculate the normalized property name as the result of applying the IDL attribute name
        // to animation property name algorithm to property name.
        // Note: Due to the way our implementation differs from the spec (refer to the comment at
        // the top of this function), we already have the normalized property name.

        // Parse the property value as a value for the given animatable CSS property.
        // The specification continues to treat the value as a plain string, but there's not much point.
        let Some(declaration) =
            parse_single_property_declaration(property_id, &property_value.str(), parser_context)
        else {
            continue;
        };

        // Step 6.5 Add a property to keyframe output with normalized property name as the property name,
        // and property values as the property value.
        declarations.push(declaration);
    }

    Ok(declarations)
}

/// Parses `input` as a value for `property`, returning `None` on failure.
fn parse_single_property_declaration(
    property: NonCustomPropertyId,
    input: &str,
    parser_context: &mut ParserContext<'_>,
) -> Option<KeyframePropertyDeclaration> {
    let mut declaration = SourcePropertyDeclaration::default();
    let mut parser = Parser::new(input);

    // TODO: Consider reporting parse errors somewhere useful, like the devtools console.
    parser
        .parse_entirely(|parser| {
            PropertyDeclaration::parse_into(
                &mut declaration,
                PropertyId::NonCustom(property),
                parser_context,
                parser,
            )
        })
        .ok()?;

    let mut block = PropertyDeclarationBlock::new();
    block.extend(declaration.drain(), Importance::Normal);

    Some(KeyframePropertyDeclaration {
        property_id: PropertyId::NonCustom(property),
        block,
    })
}

/// This is the inverse of <https://drafts.csswg.org/web-animations-1/#animation-property-name-to-idl-attribute-name>.
fn lookup_css_property_by_idl_attribute_name(attribute_name: &str) -> Option<NonCustomPropertyId> {
    // TODO: Step 1. If property follows the <custom-property-name> production, return property.

    // Step 2. If property refers to the CSS float property, return the string "cssFloat".
    if attribute_name == "cssFloat" {
        return Some(LonghandId::Float.into());
    }

    // Step 3. If property refers to the CSS offset property, return the string "cssOffset".
    // NOTE: "offset" is not supported yet.

    // Step 4. Otherwise, return the result of applying the CSS property to IDL attribute algorithm
    // [CSSOM] to property.
    static IDL_ATTRIBUTE_TO_ANIMATED_PROPERTY_LOOKUP_TABLE: LazyLock<
        FxHashMap<String, NonCustomPropertyId>,
    > = LazyLock::new(|| {
        log::debug!("Initializing map from IDL attribute names to CSS properties");

        NonCustomPropertyId::iter()
            .filter(|non_custom_property| non_custom_property.is_animatable())
            .filter(|non_custom_property| {
                non_custom_property
                    .to_property_id()
                    .enabled_for_all_content()
            })
            .map(|non_custom_property| {
                let idl_attribute_name =
                    animation_property_name_to_idl_attribute_name(non_custom_property.name());
                (idl_attribute_name, non_custom_property)
            })
            .collect()
    });
    IDL_ATTRIBUTE_TO_ANIMATED_PROPERTY_LOOKUP_TABLE
        .get(attribute_name)
        .copied()
}

/// <https://drafts.csswg.org/web-animations-1/#animation-property-name-to-idl-attribute-name>
///
/// # Panics
/// Panics when the property name is empty or consists only of `-` characters.
/// In general it is assumed that `property_name` is a CSS property.
fn animation_property_name_to_idl_attribute_name(property_name: &str) -> String {
    let mut idl_attribute_name = String::with_capacity(property_name.len());

    let mut chunks = property_name.split('-');
    let Some(first_chunk) = chunks.next() else {
        unreachable!("CSS property name should not consist only of dashes");
    };
    idl_attribute_name.push_str(first_chunk);
    for chunk in chunks {
        let mut characters = chunk.chars();
        let Some(to_capitalize) = characters.next() else {
            continue;
        };
        idl_attribute_name.push(to_capitalize.to_ascii_uppercase());
        idl_attribute_name.push_str(characters.as_str());
    }

    idl_attribute_name
}
