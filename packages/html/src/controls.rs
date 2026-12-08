//! What form controls show and submit, derived through the [`Dom`] seam so
//! every backend presents and submits controls the same way.
//!
//! Live control state is kept in attributes: a control's current value is its
//! `value` attribute, a checked box has `checked`, and a chosen option has
//! `selected`. Painting the document therefore shows the state scripts and
//! input produced.

#![cfg_attr(not(any(feature = "simulator", feature = "blitz")), allow(dead_code))]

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
        Some("select") => selected_option(dom, node)
            .map(|option| option_value(dom, option))
            .unwrap_or_default(),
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

/// What a control paints in place of content, and whether it is a
/// placeholder (painted dimmed). `None` for elements that paint their own
/// content (buttons, hidden inputs, non-controls).
pub fn display_text<D: Dom + ?Sized>(dom: &D, node: NodeId) -> Option<(String, bool)> {
    match dom.tag_name(node).as_deref()? {
        "select" => {
            let label = selected_option(dom, node)
                .map(|option| collapse(&dom.text_content(option)))
                .unwrap_or_default();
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

/// The activation submitting `form` (with `submitter`) produces.
#[must_use]
pub fn submission<D: Dom + ?Sized>(
    dom: &D,
    assets: &crate::assets::AssetLoader,
    form: NodeId,
    submitter: Option<NodeId>,
) -> crate::models::Activation {
    let attribute = |name: &str| {
        submitter
            .and_then(|button| dom.attribute(button, &format!("form{name}")))
            .or_else(|| dom.attribute(form, name))
    };
    let method = attribute("method")
        .map(|method| method.trim().to_ascii_lowercase())
        .filter(|method| matches!(method.as_str(), "get" | "post" | "dialog"))
        .unwrap_or_else(|| "get".to_string());
    crate::models::Activation::Submit {
        form,
        action: attribute("action")
            .filter(|action| !action.trim().is_empty())
            .map(|action| assets.resolve_href(action.trim())),
        method,
        fields: form_fields(dom, form, submitter),
    }
}
