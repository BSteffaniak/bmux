//! What form controls show and submit, derived through the [`Dom`] seam so
//! every backend presents and submits controls the same way.
//!
//! Live control state is kept in attributes: a control's current value is its
//! `value` attribute, a checked box has `checked`, and a chosen option has
//! `selected`. Painting the document therefore shows the state scripts and
//! input produced.

#![cfg_attr(not(any(feature = "simulator", feature = "native")), allow(dead_code))]

use crate::models::NodeId;
use crate::seams::Dom;

/// Input types that show text the user can edit.
fn is_text_type(kind: &str) -> bool {
    matches!(
        kind,
        "" | "text"
            | "search"
            | "email"
            | "url"
            | "tel"
            | "password"
            | "number"
            | "date"
            | "time"
            | "datetime-local"
            | "month"
            | "week"
            | "color"
    )
}

/// An `<input>`'s lower-case type (`text` when absent or unknown).
pub fn input_type<D: Dom + ?Sized>(dom: &D, node: NodeId) -> String {
    let kind = dom
        .attribute(node, "type")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if kind.is_empty() {
        "text".to_string()
    } else {
        kind
    }
}

/// Whether `node` is a control whose text the user edits (text-like inputs and
/// textareas).
pub fn is_text_control<D: Dom + ?Sized>(dom: &D, node: NodeId) -> bool {
    match dom.tag_name(node).as_deref() {
        Some("textarea") => true,
        Some("input") => is_text_type(&input_type(dom, node)),
        _ => false,
    }
}

/// Whether `node` is a checkbox or radio button.
pub fn is_checkable<D: Dom + ?Sized>(dom: &D, node: NodeId) -> bool {
    dom.tag_name(node).as_deref() == Some("input")
        && matches!(input_type(dom, node).as_str(), "checkbox" | "radio")
}

/// A control's current value.
pub fn value<D: Dom + ?Sized>(dom: &D, node: NodeId) -> String {
    match dom.tag_name(node).as_deref() {
        Some("textarea") => dom
            .attribute(node, "value")
            .unwrap_or_else(|| dom.text_content(node)),
        Some("select") => {
            selected_option(dom, node).map_or_default(|option| option_value(dom, option))
        }
        Some("input") if is_checkable(dom, node) => {
            dom.attribute(node, "value").unwrap_or_else(|| "on".into())
        }
        _ => dom.attribute(node, "value").unwrap_or_default(),
    }
}

/// The `<option>` elements of a `<select>` (including those in groups).
pub fn options<D: Dom + ?Sized>(dom: &D, select: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut stack: Vec<NodeId> = dom.children(select).into_iter().rev().collect();
    while let Some(node) = stack.pop() {
        match dom.tag_name(node).as_deref() {
            Some("option") => out.push(node),
            Some("optgroup") => stack.extend(dom.children(node).into_iter().rev()),
            _ => {}
        }
    }
    out
}

/// The chosen option of a `<select>`: the last with `selected`, else the first.
pub fn selected_option<D: Dom + ?Sized>(dom: &D, select: NodeId) -> Option<NodeId> {
    let options = options(dom, select);
    options
        .iter()
        .rev()
        .find(|&&option| dom.attribute(option, "selected").is_some())
        .or_else(|| options.first())
        .copied()
}

/// An option's value (its `value`, else its text).
pub fn option_value<D: Dom + ?Sized>(dom: &D, option: NodeId) -> String {
    dom.attribute(option, "value")
        .unwrap_or_else(|| collapse(&dom.text_content(option)))
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `node` is an `<input type=range>`.
pub fn is_range<D: Dom + ?Sized>(dom: &D, node: NodeId) -> bool {
    dom.tag_name(node).as_deref() == Some("input") && input_type(dom, node) == "range"
}

/// The bounds and step of a range input, with its current value sanitized to them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Range {
    /// Smallest value (`min`, default 0).
    pub min: f64,
    /// Largest value (`max`, default 100; never below `min`).
    pub max: f64,
    /// Step between allowed values (`step`, default 1; `any` allows every value).
    pub step: Option<f64>,
    /// The current value, clamped and snapped to the step.
    pub value: f64,
}

fn number(text: Option<String>) -> Option<f64> {
    text.and_then(|text| text.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
}

impl Range {
    /// A value clamped to the bounds and snapped to the step (counted from `min`).
    #[must_use]
    pub fn sanitize(&self, value: f64) -> f64 {
        let mut value = value.clamp(self.min, self.max);
        if let Some(step) = self.step {
            let steps = ((value - self.min) / step).round();
            value = steps.mul_add(step, self.min).min(self.max);
            if value > self.max {
                value -= step;
            }
        }
        value
    }

    /// Where the value sits between `min` and `max`, from 0 to 1.
    #[must_use]
    pub fn fraction(&self) -> f64 {
        if self.max > self.min {
            (self.value - self.min) / (self.max - self.min)
        } else {
            0.0
        }
    }

    /// The step keyboard arrows move by.
    #[must_use]
    pub fn arrow_step(&self) -> f64 {
        self.step.unwrap_or((self.max - self.min) / 100.0)
    }
}

/// A range input's bounds and current value.
pub fn range<D: Dom + ?Sized>(dom: &D, node: NodeId) -> Range {
    let min = number(dom.attribute(node, "min")).unwrap_or(0.0);
    let max = number(dom.attribute(node, "max")).unwrap_or(100.0).max(min);
    let step = match dom.attribute(node, "step") {
        Some(step) if step.trim().eq_ignore_ascii_case("any") => None,
        step => Some(number(step).filter(|step| *step > 0.0).unwrap_or(1.0)),
    };
    let mut range = Range {
        min,
        max,
        step,
        value: 0.0,
    };
    let default = if max < min {
        min
    } else {
        min + (max - min) / 2.0
    };
    range.value = range.sanitize(number(dom.attribute(node, "value")).unwrap_or(default));
    range
}

/// A range value as the DOM writes it (`35`, `0.5`).
#[must_use]
pub fn format_number(value: f64) -> String {
    let text = format!("{value}");
    text.strip_suffix(".0")
        .map_or_else(|| text.clone(), ToString::to_string)
}

/// What a range input paints `width` cells wide: the track filled up to a thumb at the
/// current value.
#[must_use]
#[cfg(feature = "simulator")]
pub fn range_text(range: &Range, width: u32) -> String {
    if width == 0 {
        return String::new();
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    // The fraction is within 0..=1, so the column is within the track.
    let thumb = (range.fraction() * f64::from(width - 1)).round() as u32;
    (0..width)
        .map(|col| match col.cmp(&thumb) {
            std::cmp::Ordering::Less => '━',
            std::cmp::Ordering::Equal => '●',
            std::cmp::Ordering::Greater => '─',
        })
        .collect()
}

/// The value a pointer at column `col` of a range track `width` cells wide sets.
#[must_use]
pub fn range_value_at(range: &Range, col: u32, width: u32) -> f64 {
    let fraction = if width > 1 {
        f64::from(col.min(width - 1)) / f64::from(width - 1)
    } else {
        0.0
    };
    range.sanitize(fraction.mul_add(range.max - range.min, range.min))
}

/// What a control paints in place of content, and whether it is a
/// placeholder (painted dimmed). `None` for elements that paint their own
/// content (buttons, hidden inputs, non-controls).
pub fn display_text<D: Dom + ?Sized>(dom: &D, node: NodeId) -> Option<(String, bool)> {
    match dom.tag_name(node).as_deref()? {
        "select" => {
            let label = selected_option(dom, node)
                .map_or_default(|option| collapse(&dom.text_content(option)));
            Some((format!("{label} ▾"), false))
        }
        "textarea" => Some(text_or_placeholder(dom, node, &value(dom, node))),
        "input" => {
            let kind = input_type(dom, node);
            let checked = dom.attribute(node, "checked").is_some();
            match kind.as_str() {
                "hidden" | "image" | "file" | "range" => None,
                "checkbox" => Some((if checked { "[x]" } else { "[ ]" }.into(), false)),
                "radio" => Some((if checked { "(•)" } else { "( )" }.into(), false)),
                "submit" | "button" | "reset" => {
                    let label = dom.attribute(node, "value").unwrap_or_else(|| {
                        match kind.as_str() {
                            "submit" => "Submit",
                            "reset" => "Reset",
                            _ => "",
                        }
                        .to_string()
                    });
                    Some((label, false))
                }
                _ => {
                    let mut text = value(dom, node);
                    if kind == "password" {
                        text = "•".repeat(bmux_cell_geometry::graphemes(&text).count());
                    }
                    Some(text_or_placeholder(dom, node, &text))
                }
            }
        }
        _ => None,
    }
}

fn text_or_placeholder<D: Dom + ?Sized>(dom: &D, node: NodeId, text: &str) -> (String, bool) {
    if text.is_empty() {
        let placeholder = dom.attribute(node, "placeholder").unwrap_or_default();
        (collapse(&placeholder), true)
    } else {
        // One painted line: line breaks show as spaces.
        (text.replace(['\n', '\r', '\t'], " "), false)
    }
}

/// The form that owns a control: its `form` attribute's target, else its
/// nearest `<form>` ancestor.
pub fn owner_form<D: Dom + ?Sized>(dom: &D, node: NodeId) -> Option<NodeId> {
    if let Some(id) = dom.attribute(node, "form") {
        return dom
            .element_by_id(&id)
            .filter(|&form| dom.tag_name(form).as_deref() == Some("form"));
    }
    let mut current = dom.parent(node);
    while let Some(at) = current {
        if dom.tag_name(at).as_deref() == Some("form") {
            return Some(at);
        }
        current = dom.parent(at);
    }
    None
}

/// Whether a control is disabled (itself or through a disabled fieldset).
pub fn is_disabled<D: Dom + ?Sized>(dom: &D, node: NodeId) -> bool {
    let mut current = Some(node);
    while let Some(at) = current {
        if dom.attribute(at, "disabled").is_some()
            && matches!(
                dom.tag_name(at).as_deref(),
                Some(
                    "input" | "button" | "select" | "textarea" | "fieldset" | "optgroup" | "option"
                )
            )
        {
            return true;
        }
        current = dom.parent(at);
    }
    false
}

/// Whether activating `node` submits its form (a submit button or input).
pub fn is_submitter<D: Dom + ?Sized>(dom: &D, node: NodeId) -> bool {
    match dom.tag_name(node).as_deref() {
        Some("button") => matches!(
            dom.attribute(node, "type")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "" | "submit"
        ),
        Some("input") => matches!(input_type(dom, node).as_str(), "submit" | "image"),
        _ => false,
    }
}

/// The successful controls of a form as name/value pairs in document order;
/// `submitter` contributes its own name and value when it has a name.
pub fn form_fields<D: Dom + ?Sized>(
    dom: &D,
    form: NodeId,
    submitter: Option<NodeId>,
) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    let mut stack = vec![dom.document()];
    while let Some(node) = stack.pop() {
        stack.extend(dom.children(node).into_iter().rev());
        let Some(tag) = dom.tag_name(node) else {
            continue;
        };
        if !matches!(tag.as_str(), "input" | "select" | "textarea" | "button")
            || owner_form(dom, node) != Some(form)
            || is_disabled(dom, node)
        {
            continue;
        }
        let Some(name) = dom.attribute(node, "name").filter(|name| !name.is_empty()) else {
            continue;
        };
        let button = tag == "button"
            || matches!(
                input_type(dom, node).as_str(),
                "submit" | "image" | "reset" | "button"
            );
        if button {
            // Only the button that submitted contributes.
            if Some(node) == submitter {
                fields.push((name, value(dom, node)));
            }
            continue;
        }
        if is_checkable(dom, node) && dom.attribute(node, "checked").is_none() {
            continue;
        }
        if tag == "input" && matches!(input_type(dom, node).as_str(), "file") {
            continue;
        }
        fields.push((name, value(dom, node)));
    }
    fields
}

/// Whether submitting `form` with `submitter` closes the dialog it is in (`method=dialog`).
pub fn submits_to_dialog<D: Dom + ?Sized>(
    dom: &D,
    form: NodeId,
    submitter: Option<NodeId>,
) -> bool {
    submitter
        .and_then(|button| dom.attribute(button, "formmethod"))
        .or_else(|| dom.attribute(form, "method"))
        .is_some_and(|method| method.trim().eq_ignore_ascii_case("dialog"))
}

/// The activation submitting `form` (with `submitter`) produces; `None` when the document's
/// CSP `form-action` refuses the action URL (the document URL when there is none).
pub fn submission<D: Dom + ?Sized>(
    dom: &D,
    assets: &crate::assets::AssetLoader,
    form: NodeId,
    submitter: Option<NodeId>,
) -> Option<crate::models::Activation> {
    let attribute = |name: &str| {
        submitter
            .and_then(|button| dom.attribute(button, &format!("form{name}")))
            .or_else(|| dom.attribute(form, name))
    };
    let method = attribute("method")
        .map(|method| method.trim().to_ascii_lowercase())
        .filter(|method| matches!(method.as_str(), "get" | "post" | "dialog"))
        .unwrap_or_else(|| "get".to_string());
    let action = attribute("action")
        .filter(|action| !action.trim().is_empty())
        .map(|action| assets.resolve_href(action.trim()));
    if method != "dialog"
        && !assets.allows_form_action_of(
            Some(form.0),
            action.as_deref().unwrap_or_else(|| assets.base()),
        )
    {
        return None;
    }
    Some(crate::models::Activation::Submit {
        form,
        action,
        method,
        fields: form_fields(dom, form, submitter),
    })
}
