/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::time::{Duration, Instant};

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name};
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::ElementBinding::ElementMethods;
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::codegen::GenericBindings::SVGAnimationElementBinding::SVGAnimationElementMethods;
use script_bindings::error::{Error, Fallible};
use script_bindings::inheritance::Castable;
use script_bindings::num::Finite;
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;
use style::attr::AttrValue;
use stylo_dom::ElementState;

use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{BindContext, Node};
use crate::dom::svg::svgelement::SVGElement;

fn parse_smil_clock(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("indefinite") {
        return None;
    }
    if let Some(v) = s.strip_suffix("ms") {
        return v.trim().parse::<f64>().ok().map(|x| x / 1000.0);
    }
    if let Some(v) = s.strip_suffix('s') {
        return v.trim().parse::<f64>().ok();
    }
    if let Some(v) = s.strip_suffix("min") {
        return v.trim().parse::<f64>().ok().map(|x| x * 60.0);
    }
    if let Some(v) = s.strip_suffix('h') {
        return v.trim().parse::<f64>().ok().map(|x| x * 3600.0);
    }
    s.parse::<f64>().ok()
}

fn parse_rgb_color(raw: &str) -> Option<(f64, f64, f64)> {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "red" => return Some((255.0, 0.0, 0.0)),
        "green" => return Some((0.0, 128.0, 0.0)),
        "lime" => return Some((0.0, 255.0, 0.0)),
        "blue" => return Some((0.0, 0.0, 255.0)),
        "white" => return Some((255.0, 255.0, 255.0)),
        "black" => return Some((0.0, 0.0, 0.0)),
        "yellow" => return Some((255.0, 255.0, 0.0)),
        "cyan" => return Some((0.0, 255.0, 255.0)),
        "magenta" => return Some((255.0, 0.0, 255.0)),
        _ => {},
    }
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()? as f64;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()? as f64;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()? as f64;
            return Some((r, g, b));
        }
        if hex.len() == 3 {
            let d = |i: usize| u8::from_str_radix(&hex[i..i + 1], 16).ok().map(|v| (v * 17) as f64);
            return Some((d(0)?, d(1)?, d(2)?));
        }
    }
    if let Some(inner) = s.strip_prefix("rgb(").and_then(|x| x.strip_suffix(')')) {
        let nums: Vec<f64> = inner
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter(|t| !t.is_empty())
            .filter_map(|t| t.parse::<f64>().ok())
            .collect();
        if nums.len() == 3 {
            return Some((nums[0], nums[1], nums[2]));
        }
    }
    None
}

fn interpolate_color(a: &str, b: &str, t: f64) -> Option<String> {
    let (r1, g1, b1) = parse_rgb_color(a)?;
    let (r2, g2, b2) = parse_rgb_color(b)?;
    let r = (r1 + (r2 - r1) * t).round().clamp(0.0, 255.0) as u8;
    let g = (g1 + (g2 - g1) * t).round().clamp(0.0, 255.0) as u8;
    let bl = (b1 + (b2 - b1) * t).round().clamp(0.0, 255.0) as u8;
    Some(format!("rgb({r}, {g}, {bl})"))
}

fn interpolate_number_list(a: &str, b: &str, t: f64) -> Option<String> {
    let parse_nums = |s: &str| -> Option<Vec<f64>> {
        let mut out = Vec::new();
        for tok in s.split(|c: char| c.is_ascii_whitespace() || c == ',') {
            if tok.is_empty() {
                continue;
            }
            out.push(tok.parse::<f64>().ok()?);
        }
        if out.is_empty() { None } else { Some(out) }
    };
    let va = parse_nums(a)?;
    let vb = parse_nums(b)?;
    if va.len() != vb.len() {
        return None;
    }
    let parts: Vec<String> = va
        .iter()
        .zip(vb.iter())
        .map(|(x, y)| {
            let v = x + (y - x) * t;
            format!("{:.4}", v)
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_string()
        })
        .collect();
    Some(parts.join(" "))
}

fn interpolate_smil_value(a: &str, b: &str, t: f64) -> String {
    if let Some(s) = interpolate_number_list(a, b, t) {
        return s;
    }
    if let Some(c) = interpolate_color(a, b, t) {
        return c;
    }
    if t >= 0.5 {
        b.to_string()
    } else {
        a.to_string()
    }
}

#[dom_struct]
pub(crate) struct SVGAnimationElement {
    svgelement: SVGElement,
    #[ignore_malloc_size_of = "Instant"]
    created_at: Instant,
    #[ignore_malloc_size_of = "Instant"]
    start_instant: Cell<Option<Instant>>,
    start_time_sec: Cell<f64>,
    active: Cell<bool>,
    generation: Cell<u64>,
    /// Snapshot of the target's base attribute (`Some(Some(val))` if present, `Some(None)` if
    /// absent) captured once before the first animated frame so `from` never reads an already-
    /// mutated value and `fill="remove"` restores the original base value cleanly (Fable P1-12).
    base_snapshot: DomRefCell<Option<(String, Option<String>)>>,
}

impl SVGAnimationElement {
    pub(crate) fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGAnimationElement {
        SVGAnimationElement {
            svgelement: SVGElement::new_inherited_with_state(
                ElementState::empty(),
                local_name,
                prefix,
                document,
            ),
            created_at: Instant::now(),
            start_instant: Cell::new(None),
            start_time_sec: Cell::new(0.0),
            active: Cell::new(false),
            generation: Cell::new(0),
            base_snapshot: DomRefCell::new(None),
        }
    }

    fn attr_str(&self, name: &str) -> Option<String> {
        let el = self.upcast::<Element>();
        el.GetAttribute(DOMString::from(name))
            .map(|a| a.to_string())
    }

    fn target_attr_name(&self) -> Option<String> {
        let local = self.upcast::<Element>().local_name();
        match self.attr_str("attributeName") {
            Some(n) if !n.is_empty() => Some(n),
            _ if *local == local_name!("animateTransform") => Some("transform".to_string()),
            _ => None,
        }
    }

    fn resolve_target(&self, cx: &JSContext) -> Option<DomRoot<SVGElement>> {
        let href = self
            .attr_str("href")
            .or_else(|| self.attr_str("xlink:href"));
        if let Some(href) = href {
            if let Some(id) = href.trim().strip_prefix('#') {
                let doc = self.upcast::<Node>().owner_doc();
                if let Some(el) = doc.get_element_by_id(cx.no_gc(), &stylo_atoms::Atom::from(id)) {
                    if let Some(svg_el) = el.downcast::<SVGElement>() {
                        return Some(DomRoot::from_ref(svg_el));
                    }
                }
            }
        }
        let parent = self.upcast::<Node>().GetParentElement()?;
        parent.downcast::<SVGElement>().map(DomRoot::from_ref)
    }

    fn simple_duration_sec(&self) -> Option<f64> {
        self.attr_str("dur")
            .and_then(|s| parse_smil_clock(&s))
            .filter(|&d| d > 0.0)
    }

    fn is_freeze(&self) -> bool {
        self.attr_str("fill")
            .as_deref()
            .is_some_and(|f| f.trim().eq_ignore_ascii_case("freeze"))
    }

    fn ensure_base_snapshot(&self, target_el: &Element, attr_name: &str) {
        let mut snap = self.base_snapshot.borrow_mut();
        if snap.is_none() {
            let orig = target_el
                .GetAttribute(DOMString::from(attr_name))
                .map(|a| a.to_string());
            *snap = Some((attr_name.to_owned(), orig));
        }
    }

    fn restore_base_if_not_frozen(&self, cx: &mut JSContext) {
        if self.is_freeze() {
            return;
        }
        let Some((attr_name, orig)) = self.base_snapshot.borrow_mut().take() else {
            return;
        };
        let Some(target) = self.resolve_target(cx) else {
            return;
        };
        let target_el = target.upcast::<Element>();
        match orig {
            Some(val) => {
                target_el.set_attribute(cx, &LocalName::from(attr_name), AttrValue::String(val));
            },
            None => {
                target_el.RemoveAttribute(cx, DOMString::from(attr_name));
            },
        }
    }

    fn start_animation(&self, cx: &mut JSContext, offset_sec: f64) {
        // Restore any previous un-frozen run before re-snapshotting base value.
        self.restore_base_if_not_frozen(cx);
        if let (Some(target), Some(attr_name)) = (self.resolve_target(cx), self.target_attr_name()) {
            self.ensure_base_snapshot(target.upcast::<Element>(), &attr_name);
        }

        let gen_id = self.generation.get().wrapping_add(1);
        self.generation.set(gen_id);
        let now = Instant::now();
        let delay = offset_sec.max(0.0);
        let start_inst = now + Duration::from_secs_f64(delay);
        self.start_instant.set(Some(start_inst));
        self.start_time_sec
            .set(start_inst.saturating_duration_since(self.created_at).as_secs_f64());
        self.active.set(true);

        if delay == 0.0 {
            self.apply_sample(cx, 0.0);
        }
        self.schedule_tick(gen_id, if delay > 0.0 { delay } else { 0.016 });
    }

    fn finish_animation(&self, cx: &mut JSContext) {
        self.active.set(false);
        if self.is_freeze() {
            self.apply_sample(cx, 1.0);
        } else {
            self.restore_base_if_not_frozen(cx);
        }
    }

    fn stop_animation(&self, cx: &mut JSContext, offset_sec: f64) {
        if offset_sec <= 0.0 {
            self.generation.set(self.generation.get().wrapping_add(1));
            self.finish_animation(cx);
        } else {
            let gen_id = self.generation.get();
            let trusted = Trusted::new(self);
            let ms = (offset_sec * 1000.0).round().max(1.0) as i64;
            self.global().run_steps_after_a_timeout(
                DOMString::from_static("svg-smil"),
                ms,
                move |cx, _global| {
                    let this = trusted.root();
                    if this.generation.get() == gen_id {
                        this.stop_animation(cx, 0.0);
                    }
                },
            );
        }
    }

    fn schedule_tick(&self, gen_id: u64, delay_sec: f64) {
        let trusted = Trusted::new(self);
        let ms = (delay_sec.max(0.016) * 1000.0).round() as i64;
        self.global().run_steps_after_a_timeout(
            DOMString::from_static("svg-smil"),
            ms,
            move |cx, _global| {
                let this = trusted.root();
                if this.generation.get() != gen_id || !this.active.get() {
                    return;
                }
                this.tick(cx, gen_id);
            },
        );
    }

    fn tick(&self, cx: &mut JSContext, gen_id: u64) {
        let Some(start) = self.start_instant.get() else {
            return;
        };
        let now = Instant::now();
        if now < start {
            self.schedule_tick(gen_id, (start - now).as_secs_f64().min(0.033));
            return;
        }
        let elapsed = (now - start).as_secs_f64();
        let dur = self.simple_duration_sec().unwrap_or(0.0);
        if dur <= 0.0 {
            self.finish_animation(cx);
            return;
        }

        let repeat = self.attr_str("repeatCount");
        let is_indefinite = repeat
            .as_deref()
            .is_some_and(|r| r.trim().eq_ignore_ascii_case("indefinite"));
        let repeat_count = repeat
            .as_deref()
            .and_then(|r| r.trim().parse::<f64>().ok())
            .unwrap_or(1.0);
        let total_dur = if is_indefinite {
            f64::INFINITY
        } else {
            dur * repeat_count
        };

        if elapsed >= total_dur {
            self.finish_animation(cx);
            return;
        }

        let progress = ((elapsed % dur) / dur).clamp(0.0, 1.0);
        self.apply_sample(cx, progress);
        self.schedule_tick(gen_id, 0.033);
    }

    fn apply_sample(&self, cx: &mut JSContext, progress: f64) {
        let Some(target) = self.resolve_target(cx) else {
            return;
        };
        let target_el = target.upcast::<Element>();
        let local = self.upcast::<Element>().local_name();

        let Some(attr_name) = self.target_attr_name() else {
            return;
        };
        self.ensure_base_snapshot(target_el, &attr_name);

        if *local == local_name!("set") {
            if let Some(to) = self.attr_str("to") {
                target_el.set_attribute(cx, &LocalName::from(attr_name), AttrValue::String(to));
            }
            return;
        }

        let val_str = if let Some(values_raw) = self.attr_str("values") {
            let segs: Vec<&str> = values_raw
                .split(';')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            if segs.is_empty() {
                return;
            } else if segs.len() == 1 {
                segs[0].to_string()
            } else {
                let scaled = progress * (segs.len() - 1) as f64;
                let idx = (scaled.floor() as usize).min(segs.len() - 2);
                let frac = scaled - idx as f64;
                interpolate_smil_value(segs[idx], segs[idx + 1], frac)
            }
        } else if let Some(to) = self.attr_str("to") {
            let from = self
                .attr_str("from")
                .or_else(|| {
                    self.base_snapshot
                        .borrow()
                        .as_ref()
                        .and_then(|(_, orig)| orig.clone())
                })
                .unwrap_or_else(|| "0".to_string());
            interpolate_smil_value(&from, &to, progress)
        } else {
            return;
        };

        let final_val = if *local == local_name!("animateTransform") {
            let kind = self.attr_str("type").unwrap_or_else(|| "translate".to_string());
            format!("{kind}({val_str})")
        } else {
            val_str
        };

        target_el.set_attribute(cx, &LocalName::from(attr_name), AttrValue::String(final_val));
    }
}

impl SVGAnimationElementMethods<crate::DomTypeHolder> for SVGAnimationElement {
    fn GetTargetElement(&self, cx: &mut JSContext) -> Option<DomRoot<SVGElement>> {
        self.resolve_target(cx)
    }

    fn GetStartTime(&self) -> Fallible<Finite<f32>> {
        if self.start_instant.get().is_none() {
            return Err(Error::InvalidState(None));
        }
        Ok(Finite::wrap(self.start_time_sec.get() as f32))
    }

    fn GetCurrentTime(&self) -> Finite<f32> {
        Finite::wrap(self.created_at.elapsed().as_secs_f32())
    }

    fn GetSimpleDuration(&self) -> Fallible<Finite<f32>> {
        self.simple_duration_sec()
            .map(|d| Finite::wrap(d as f32))
            .ok_or(Error::NotSupported(None))
    }

    fn BeginElement(&self, cx: &mut JSContext) {
        self.start_animation(cx, 0.0);
    }

    fn BeginElementAt(&self, cx: &mut JSContext, offset: Finite<f32>) {
        self.start_animation(cx, (*offset) as f64);
    }

    fn EndElement(&self, cx: &mut JSContext) {
        self.stop_animation(cx, 0.0);
    }

    fn EndElementAt(&self, cx: &mut JSContext, offset: Finite<f32>) {
        self.stop_animation(cx, (*offset) as f64);
    }
}

impl VirtualMethods for SVGAnimationElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGElement>() as &dyn VirtualMethods)
    }

    fn bind_to_tree(&self, cx: &mut JSContext, context: &BindContext) {
        self.super_type().unwrap().bind_to_tree(cx, context);
        if context.tree_connected {
            let begin = self.attr_str("begin");
            match begin.as_deref().map(str::trim) {
                Some(b) if b.eq_ignore_ascii_case("indefinite") => {},
                Some(b) => {
                    if let Some(off) = parse_smil_clock(b) {
                        self.start_animation(cx, off);
                    }
                },
                None => {
                    self.start_animation(cx, 0.0);
                },
            }
        }
    }
}
