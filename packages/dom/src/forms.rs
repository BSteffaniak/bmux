//! Form-associated state for `input`, `textarea`, `select` and `option`.
//!
//! The HTML Standard's defaults: values and dirty value flags, value sanitization, checkedness and
//! radio groups, selectedness and the selectedness setting algorithm, form owners, reset, and
//! the `selectedcontent` mirror.

use crate::dom::Dom;
use crate::memory::value_bytes;
use crate::names;
use crate::node::{NodeData, NodeId, Ns};
use crate::style::Invalidation;

/// The form state of one form control (or option).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
// The HTML Standard's per-control flags.
pub struct FormState {
    /// The value once the dirty value flag is set (`None`: the default value applies).
    pub value: Option<String>,
    /// Checkedness (checkboxes and radio buttons).
    pub checked: bool,
    /// The dirty checkedness flag.
    pub dirty_checked: bool,
    /// The indeterminate flag.
    pub indeterminate: bool,
    /// Selectedness (options).
    pub selected: bool,
    /// Dirtiness (options).
    pub dirty_selected: bool,
    /// The user interacted (for `:user-valid` / `:user-invalid`).
    pub user_interacted: bool,
}

/// The value mode of an `input` type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueMode {
    /// `value`: the element's value.
    Value,
    /// `default`: the `value` attribute.
    Default,
    /// `default/on`: the `value` attribute, or `"on"`.
    DefaultOn,
    /// `filename`.
    Filename,
}

const INPUT_TYPES: &[&str] = &[
    "hidden",
    "text",
    "search",
    "tel",
    "url",
    "email",
    "password",
    "date",
    "month",
    "week",
    "time",
    "datetime-local",
    "number",
    "range",
    "color",
    "checkbox",
    "radio",
    "file",
    "submit",
    "image",
    "reset",
    "button",
];

impl Dom {
    fn form_state(&self, node: NodeId) -> Option<&FormState> {
        self.element_data(node).and_then(|d| d.form.as_deref())
    }

    fn form_state_mut(&mut self, node: NodeId) -> Option<&mut FormState> {
        self.element_data_mut(node)
            .and_then(|d| d.form.as_deref_mut())
    }

    /// Sets a control's own value (`None`: it follows its attribute or contents).
    fn store_value(&mut self, node: NodeId, value: Option<String>) {
        if let Some(state) = self.form_state_mut(node) {
            let old = value_bytes(Some(state));
            state.value = value;
            let new = value_bytes(Some(state));
            self.note_bytes(old, new);
        }
    }

    /// An `input` element's type state (`"text"` for missing and unknown values).
    #[must_use]
    pub fn input_type(&self, input: NodeId) -> String {
        let value = self
            .attr(input, "type")
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if INPUT_TYPES.contains(&value.as_str()) {
            value
        } else {
            "text".to_string()
        }
    }

    /// The value mode of an `input` element.
    #[must_use]
    pub fn value_mode(&self, input: NodeId) -> ValueMode {
        match self.input_type(input).as_str() {
            "hidden" | "submit" | "image" | "reset" | "button" => ValueMode::Default,
            "checkbox" | "radio" => ValueMode::DefaultOn,
            "file" => ValueMode::Filename,
            _ => ValueMode::Value,
        }
    }

    /// Initialize checkedness and selectedness from the attributes at creation.
    pub(crate) fn init_form_state(&mut self, element: NodeId) {
        if self.form_state(element).is_none() {
            return;
        }
        let checked = self.has_attr(element, "checked");
        let selected = self.has_attr(element, "selected");
        if let Some(state) = self.form_state_mut(element) {
            state.checked = checked;
            state.selected = selected;
        }
    }

    // ----- Value --------------------------------------------------------------------------

    /// The value of an `input` (by value mode), `textarea` (API value) or `select` / `option`.
    #[must_use]
    pub fn control_value(&self, element: NodeId) -> String {
        if self.is_html_element(element, "input") {
            return match self.value_mode(element) {
                ValueMode::Value => self
                    .form_state(element)
                    .and_then(|s| s.value.clone())
                    .unwrap_or_else(|| {
                        self.sanitize_value(element, self.attr(element, "value").unwrap_or(""))
                    }),
                ValueMode::Default => self.attr(element, "value").unwrap_or("").to_string(),
                ValueMode::DefaultOn => self.attr(element, "value").unwrap_or("on").to_string(),
                ValueMode::Filename => String::new(),
            };
        }
        if self.is_html_element(element, "textarea") {
            return self
                .textarea_raw_value(element)
                .replace("\r\n", "\n")
                .replace('\r', "\n");
        }
        if self.is_html_element(element, "select") {
            return self
                .select_options(element)
                .into_iter()
                .find(|&o| self.selectedness(o))
                .map(|o| self.option_value(o))
                .unwrap_or_default();
        }
        if self.is_html_element(element, "option") {
            return self.option_value(element);
        }
        String::new()
    }

    /// Set the value (the `value` IDL setter).
    pub fn set_control_value(&mut self, element: NodeId, value: &str) {
        let before = self.element_state(element);
        if self.is_html_element(element, "input") {
            match self.value_mode(element) {
                ValueMode::Value => {
                    let sanitized = self.sanitize_value(element, value);
                    self.store_value(element, Some(sanitized));
                }
                ValueMode::Default | ValueMode::DefaultOn => self.set_attr(element, "value", value),
                ValueMode::Filename => {}
            }
        } else if self.is_html_element(element, "textarea") {
            let value = value.replace("\r\n", "\n").replace('\r', "\n");
            self.store_value(element, Some(value));
        } else if self.is_html_element(element, "select") {
            let options = self.select_options(element);
            let mut found = false;
            for o in options {
                let pick = !found && self.option_value(o) == value;
                found |= pick;
                if let Some(state) = self.form_state_mut(o) {
                    state.selected = pick;
                    state.dirty_selected = true;
                }
            }
            self.update_selectedcontent(element);
        } else if self.is_html_element(element, "option") {
            self.set_attr(element, "value", value);
        }
        self.control_changed(element, before);
    }

    /// Whether the dirty value flag is set.
    #[must_use]
    pub fn dirty_value(&self, element: NodeId) -> bool {
        self.form_state(element).is_some_and(|s| s.value.is_some())
    }

    /// `defaultValue`: the `value` attribute for inputs, the child text for textareas.
    #[must_use]
    pub fn default_value(&self, element: NodeId) -> String {
        if self.is_html_element(element, "textarea") {
            return self.child_text_content(element);
        }
        self.attr(element, "value").unwrap_or("").to_string()
    }

    fn textarea_raw_value(&self, element: NodeId) -> String {
        self.form_state(element)
            .and_then(|s| s.value.clone())
            .unwrap_or_else(|| self.child_text_content(element))
    }

    /// The *value sanitization algorithm* of an input's type.
    #[must_use]
    pub fn sanitize_value(&self, input: NodeId, value: &str) -> String {
        let strip_newlines = |v: &str| {
            v.chars()
                .filter(|c| !matches!(c, '\n' | '\r'))
                .collect::<String>()
        };
        match self.input_type(input).as_str() {
            "text" | "search" | "tel" | "password" => strip_newlines(value),
            "url" => names::trim_ascii_whitespace(&strip_newlines(value)).to_string(),
            "email" => {
                let v = strip_newlines(value);
                if self.has_attr(input, "multiple") {
                    v.split(',')
                        .map(names::trim_ascii_whitespace)
                        .collect::<Vec<_>>()
                        .join(",")
                } else {
                    names::trim_ascii_whitespace(&v).to_string()
                }
            }
            "number" => {
                if parse_float(value).is_some() {
                    value.to_string()
                } else {
                    String::new()
                }
            }
            "range" => {
                let min = self.attr(input, "min").and_then(parse_float).unwrap_or(0.0);
                let max = self
                    .attr(input, "max")
                    .and_then(parse_float)
                    .unwrap_or(100.0)
                    .max(min);
                let v = parse_float(value).unwrap_or_else(|| min + (max - min) / 2.0);
                format_number(v.clamp(min, max))
            }
            "color" => {
                let v = value.to_ascii_lowercase();
                if v.len() == 7
                    && v.starts_with('#')
                    && v[1..].bytes().all(|b| b.is_ascii_hexdigit())
                {
                    v
                } else {
                    "#000000".to_string()
                }
            }
            "date" => keep_if(value, is_valid_date),
            "month" => keep_if(value, is_valid_month),
            "week" => keep_if(value, is_valid_week),
            "time" => keep_if(value, is_valid_time),
            "datetime-local" => {
                let normalized = value.replacen(' ', "T", 1);
                match normalized.split_once('T') {
                    Some((d, t)) if is_valid_date(d) && is_valid_time(t) => normalized,
                    _ => String::new(),
                }
            }
            _ => value.to_string(),
        }
    }

    // ----- Checkedness --------------------------------------------------------------------

    /// Checkedness of a checkbox or radio button.
    #[must_use]
    pub fn checkedness(&self, input: NodeId) -> bool {
        self.form_state(input).is_some_and(|s| s.checked)
    }

    /// The `checked` IDL setter: set checkedness and the dirty checkedness flag, unchecking
    /// the rest of a radio group.
    pub fn set_checked(&mut self, input: NodeId, checked: bool) {
        let before = self.element_state(input);
        if let Some(state) = self.form_state_mut(input) {
            state.checked = checked;
            state.dirty_checked = true;
        }
        if checked {
            self.uncheck_radio_group(input);
        }
        self.control_changed(input, before);
    }

    fn uncheck_radio_group(&mut self, input: NodeId) {
        if !self.is_html_element(input, "input") || self.input_type(input) != "radio" {
            return;
        }
        for other in self.radio_group(input) {
            if other != input && self.checkedness(other) {
                let before = self.element_state(other);
                if let Some(state) = self.form_state_mut(other) {
                    state.checked = false;
                }
                self.control_changed(other, before);
            }
        }
    }

    /// The radio button group `input` belongs to (including itself): radio inputs with the
    /// same non-empty name, the same form owner and the same tree.
    #[must_use]
    pub fn radio_group(&self, input: NodeId) -> Vec<NodeId> {
        let Some(name) = self.attr(input, "name").filter(|n| !n.is_empty()) else {
            return vec![input];
        };
        let owner = self.form_owner(input);
        let root = self.root(input);
        self.inclusive_descendants(root)
            .filter(|&n| {
                self.is_html_element(n, "input")
                    && self.input_type(n) == "radio"
                    && self.attr(n, "name") == Some(name)
                    && self.form_owner(n) == owner
            })
            .collect()
    }

    /// The indeterminate flag.
    #[must_use]
    pub fn indeterminate(&self, input: NodeId) -> bool {
        self.form_state(input).is_some_and(|s| s.indeterminate)
    }

    /// Set the indeterminate flag.
    pub fn set_indeterminate(&mut self, input: NodeId, value: bool) {
        let before = self.element_state(input);
        if let Some(state) = self.form_state_mut(input) {
            state.indeterminate = value;
        }
        self.control_changed(input, before);
    }

    // ----- Options and select -------------------------------------------------------------

    /// An option's selectedness.
    #[must_use]
    pub fn selectedness(&self, option: NodeId) -> bool {
        self.form_state(option).is_some_and(|s| s.selected)
    }

    /// The `selected` IDL setter on an option.
    pub fn set_option_selected(&mut self, option: NodeId, selected: bool) {
        let before = self.element_state(option);
        if let Some(state) = self.form_state_mut(option) {
            state.selected = selected;
            state.dirty_selected = true;
        }
        if let Some(select) = self.option_select(option) {
            if selected && !self.has_attr(select, "multiple") {
                for other in self.select_options(select) {
                    if other != option
                        && let Some(state) = self.form_state_mut(other)
                    {
                        state.selected = false;
                    }
                }
            }
            self.selectedness_setting(select);
            self.update_selectedcontent(select);
        }
        self.control_changed(option, before);
    }

    /// An option's value: its `value` attribute, or its text with whitespace collapsed.
    #[must_use]
    pub fn option_value(&self, option: NodeId) -> String {
        if let Some(value) = self.attr(option, "value") {
            return value.to_string();
        }
        self.option_text(option)
    }

    /// An option's `text`: descendant text (excluding scripts) with ASCII whitespace stripped
    /// and collapsed.
    #[must_use]
    pub fn option_text(&self, option: NodeId) -> String {
        let mut text = String::new();
        let mut current = self.first_child(option);
        while let Some(n) = current {
            if self.is_html_element(n, "script") || self.is_html_element(n, "svg") {
                current = self.next_skipping_children(n, option);
                continue;
            }
            if let NodeData::Text(t) = &self.node(n).data {
                text.push_str(t);
            }
            current = self.next_in_tree(n, option);
        }
        names::split_ascii_whitespace(&text)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The `select` an option belongs to (*get the nearest ancestor select*).
    #[must_use]
    pub fn option_select(&self, option: NodeId) -> Option<NodeId> {
        let mut optgroup = false;
        for ancestor in self.ancestors(option) {
            if ["datalist", "hr", "option", "selectedcontent"]
                .iter()
                .any(|name| self.is_html_element(ancestor, name))
            {
                return None;
            }
            if self.is_html_element(ancestor, "optgroup") {
                if optgroup {
                    return None;
                }
                optgroup = true;
            }
            if self.is_html_element(ancestor, "select") {
                return Some(ancestor);
            }
        }
        None
    }

    /// A select's *list of options*.
    #[must_use]
    pub fn select_options(&self, select: NodeId) -> Vec<NodeId> {
        self.descendants(select)
            .filter(|&n| self.is_html_element(n, "option") && self.option_select(n) == Some(select))
            .collect()
    }

    /// `selectedIndex` (-1 when nothing is selected).
    #[must_use]
    pub fn selected_index(&self, select: NodeId) -> i64 {
        self.select_options(select)
            .iter()
            .position(|&o| self.selectedness(o))
            .and_then(|i| i64::try_from(i).ok())
            .unwrap_or(-1)
    }

    /// The `selectedIndex` setter.
    pub fn set_selected_index(&mut self, select: NodeId, index: i64) {
        let options = self.select_options(select);
        for (i, o) in options.into_iter().enumerate() {
            let pick = i64::try_from(i).ok() == Some(index);
            let before = self.element_state(o);
            if let Some(state) = self.form_state_mut(o) {
                state.selected = pick;
                state.dirty_selected = pick || state.dirty_selected;
            }
            self.control_changed(o, before);
        }
        self.update_selectedcontent(select);
    }

    fn display_size(&self, select: NodeId) -> u32 {
        let multiple = self.has_attr(select, "multiple");
        self.attr(select, "size")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&s| s > 0)
            .unwrap_or(if multiple { 4 } else { 1 })
    }

    /// The *selectedness setting algorithm*.
    pub(crate) fn selectedness_setting(&mut self, select: NodeId) {
        if self.has_attr(select, "multiple") || self.display_size(select) != 1 {
            return;
        }
        let options = self.select_options(select);
        let selected: Vec<NodeId> = options
            .iter()
            .copied()
            .filter(|&o| self.selectedness(o))
            .collect();
        if selected.is_empty() {
            if let Some(&first) = options.iter().find(|&&o| !self.is_actually_disabled(o))
                && let Some(state) = self.form_state_mut(first)
            {
                state.selected = true;
            }
        } else if selected.len() > 1 {
            let keep = *selected.last().unwrap_or(&selected[0]);
            for o in selected {
                if o != keep
                    && let Some(state) = self.form_state_mut(o)
                {
                    state.selected = false;
                }
            }
        }
    }

    /// Mirror the selected option into the select's `selectedcontent` elements.
    pub(crate) fn update_selectedcontent(&mut self, select: NodeId) {
        let targets: Vec<NodeId> = self
            .descendants(select)
            .filter(|&n| self.is_html_element(n, "selectedcontent"))
            .collect();
        if targets.is_empty() {
            return;
        }
        let selected = self
            .select_options(select)
            .into_iter()
            .find(|&o| self.selectedness(o));
        for target in targets {
            self.replace_all(None, target);
            if let Some(option) = selected {
                let children: Vec<NodeId> = self.children(option).collect();
                for child in children {
                    let copy = self.clone_node_into(child, None, true, None);
                    self.insert_node(copy, target, None, false);
                }
            }
        }
    }

    // ----- Change steps -------------------------------------------------------------------

    /// The form-related attribute change steps.
    pub(crate) fn form_attribute_changed(
        &mut self,
        element: NodeId,
        local: &str,
        _old: Option<&str>,
        new: Option<&str>,
    ) {
        if self.form_state(element).is_none() {
            return;
        }
        let is_input = self.is_html_element(element, "input");
        match local {
            "checked" if is_input => {
                let dirty = self.form_state(element).is_some_and(|s| s.dirty_checked);
                if !dirty {
                    if let Some(state) = self.form_state_mut(element) {
                        state.checked = new.is_some();
                    }
                    if new.is_some() {
                        self.uncheck_radio_group(element);
                    }
                }
            }
            "type" if is_input => {
                // Moving between value modes: a value-mode value survives as the attribute
                // only when the new mode is not "value".
                let mode = self.value_mode(element);
                if mode == ValueMode::Value {
                    let current = self.form_state(element).and_then(|s| s.value.clone());
                    if let Some(current) = current {
                        let sanitized = self.sanitize_value(element, &current);
                        self.store_value(element, Some(sanitized));
                    }
                } else {
                    self.store_value(element, None);
                }
            }
            "selected" if self.is_html_element(element, "option") => {
                let dirty = self.form_state(element).is_some_and(|s| s.dirty_selected);
                if !dirty {
                    if let Some(state) = self.form_state_mut(element) {
                        state.selected = new.is_some();
                    }
                    if let Some(select) = self.option_select(element) {
                        if new.is_some() && !self.has_attr(select, "multiple") {
                            for other in self.select_options(select) {
                                if other != element
                                    && let Some(state) = self.form_state_mut(other)
                                {
                                    state.selected = false;
                                }
                            }
                        }
                        self.selectedness_setting(select);
                    }
                }
            }
            "multiple" | "size" if self.is_html_element(element, "select") => {
                self.selectedness_setting(element);
            }
            _ => {}
        }
    }

    /// The *children changed steps*: options entering or leaving a select re-run the
    /// selectedness setting algorithm.
    pub(crate) fn children_changed_steps(&mut self, parent: NodeId) {
        let known = self.known;
        let select = if self.is_html_atom(parent, known.select) {
            Some(parent)
        } else if self.is_html_atom(parent, known.optgroup)
            || self.is_html_atom(parent, known.option)
        {
            self.ancestors(parent)
                .find(|&a| self.is_html_atom(a, known.select))
        } else {
            None
        };
        if let Some(select) = select {
            self.selectedness_setting(select);
        }
    }

    /// Record a state invalidation when a control's selector-visible state changed.
    fn control_changed(&mut self, element: NodeId, before: bmux_css::selectors::ElementState) {
        self.bump_version();
        if !self.is_connected(element) {
            return;
        }
        let after = self.element_state(element);
        if before != after {
            self.invalidations.push(Invalidation::State {
                node: element,
                changed: bmux_css::selectors::ElementState(before.0 ^ after.0),
            });
        }
        self.mark_layout_dirty(element);
    }

    /// Mark that the user interacted with a control (enables `:user-valid` /
    /// `:user-invalid`).
    pub fn set_user_interacted(&mut self, element: NodeId) {
        let before = self.element_state(element);
        if let Some(state) = self.form_state_mut(element) {
            state.user_interacted = true;
        }
        self.control_changed(element, before);
    }

    // ----- Owners, disabled, reset --------------------------------------------------------

    /// A form-associated element's form owner: the `form` attribute's target, the parser's
    /// association, or the nearest ancestor `form`.
    #[must_use]
    pub fn form_owner(&self, element: NodeId) -> Option<NodeId> {
        if let Some(id) = self.attr(element, "form") {
            let root = self.root(element);
            return self
                .get_element_by_id(root, id)
                .filter(|&f| self.is_html_element(f, "form"));
        }
        if let Some(owner) = self.element_data(element).and_then(|d| d.form_owner)
            && self.is_alive(owner)
        {
            return Some(owner);
        }
        self.ancestors(element)
            .find(|&a| self.is_html_element(a, "form"))
    }

    /// Whether a form control is *actually disabled*: its own `disabled` attribute, or a
    /// disabled `fieldset` ancestor (outside that fieldset's first `legend`), or for options a
    /// disabled `optgroup` parent.
    #[must_use]
    pub fn is_actually_disabled(&self, element: NodeId) -> bool {
        if !self.is_html_namespace(element) {
            return false;
        }
        let local = self.local_name(element).unwrap_or("");
        match local {
            "button" | "input" | "select" | "textarea" | "fieldset" => {}
            "option" => {
                return self.has_attr(element, "disabled")
                    || self.parent(element).is_some_and(|p| {
                        self.is_html_element(p, "optgroup") && self.has_attr(p, "disabled")
                    });
            }
            "optgroup" => return self.has_attr(element, "disabled"),
            _ => return false,
        }
        if self.has_attr(element, "disabled") {
            return true;
        }
        let mut child = element;
        for ancestor in self.ancestors(element) {
            if self.is_html_element(ancestor, "fieldset") && self.has_attr(ancestor, "disabled") {
                let first_legend = self
                    .element_children(ancestor)
                    .find(|&c| self.is_html_element(c, "legend"));
                if first_legend != Some(child) {
                    return true;
                }
            }
            child = ancestor;
        }
        false
    }

    /// The `details` element a `summary` is the summary for.
    #[must_use]
    pub fn summary_details(&self, summary: NodeId) -> Option<NodeId> {
        let parent = self.parent(summary)?;
        if !self.is_html_element(parent, "details") {
            return None;
        }
        let first = self
            .element_children(parent)
            .find(|&c| self.is_html_element(c, "summary"))?;
        (first == summary).then_some(parent)
    }

    /// A label's labeled control: the `for` target if labelable, else the first labelable
    /// descendant.
    #[must_use]
    pub fn labeled_control(&self, label: NodeId) -> Option<NodeId> {
        if let Some(id) = self.attr(label, "for") {
            let root = self.root(label);
            return self
                .get_element_by_id(root, id)
                .filter(|&c| self.is_labelable(c));
        }
        self.descendants(label).find(|&d| self.is_labelable(d))
    }

    /// Whether an element is labelable.
    #[must_use]
    pub fn is_labelable(&self, element: NodeId) -> bool {
        if !self.is_html_namespace(element) {
            return false;
        }
        match self.local_name(element).unwrap_or("") {
            "button" | "meter" | "output" | "progress" | "select" | "textarea" => true,
            "input" => self.input_type(element) != "hidden",
            _ => false,
        }
    }

    /// The *reset algorithm* for a form: reset every control it owns.
    pub fn reset_form(&mut self, form: NodeId) {
        let root = self.root(form);
        let controls: Vec<NodeId> = self
            .descendants(root)
            .filter(|&n| self.form_state(n).is_some() && self.form_owner(n) == Some(form))
            .collect();
        for control in controls {
            self.reset_control(control);
        }
    }

    /// The reset algorithm of one control.
    pub fn reset_control(&mut self, control: NodeId) {
        let before = self.element_state(control);
        if self.is_html_element(control, "select") {
            let options = self.select_options(control);
            for o in options {
                let selected = self.has_attr(o, "selected");
                if let Some(state) = self.form_state_mut(o) {
                    state.selected = selected;
                    state.dirty_selected = false;
                }
            }
            self.selectedness_setting(control);
            self.update_selectedcontent(control);
        } else {
            let checked = self.has_attr(control, "checked");
            self.store_value(control, None);
            if let Some(state) = self.form_state_mut(control) {
                state.checked = checked;
                state.dirty_checked = false;
                state.user_interacted = false;
            }
        }
        self.control_changed(control, before);
    }

    /// Whether a control *suffers from being missing* or a type mismatch (the parts of
    /// constraint validation `:valid` / `:invalid` use).
    #[must_use]
    pub fn is_invalid(&self, element: NodeId) -> bool {
        if self.is_actually_disabled(element) || self.has_attr(element, "readonly") {
            return false;
        }
        let required = self.has_attr(element, "required");
        if self.is_html_element(element, "input") {
            let kind = self.input_type(element);
            if matches!(
                kind.as_str(),
                "hidden" | "submit" | "image" | "reset" | "button"
            ) {
                return false;
            }
            if required {
                match kind.as_str() {
                    "checkbox" => {
                        if !self.checkedness(element) {
                            return true;
                        }
                    }
                    "radio" => {
                        if !self
                            .radio_group(element)
                            .iter()
                            .any(|&r| self.checkedness(r))
                        {
                            return true;
                        }
                    }
                    _ => {
                        if self.control_value(element).is_empty() {
                            return true;
                        }
                    }
                }
            }
            let value = self.control_value(element);
            if kind == "email"
                && !value.is_empty()
                && !is_valid_email_list(&value, self.has_attr(element, "multiple"))
            {
                return true;
            }
            if kind == "url" && !value.is_empty() && !value.contains(':') {
                return true;
            }
            if let Some(len) = self
                .attr(element, "maxlength")
                .and_then(|v| v.trim().parse::<usize>().ok())
                && self.dirty_value(element)
                && crate::node::utf16_len(&value) > len
            {
                return true;
            }
            return self.is_out_of_range(element);
        }
        if self.is_html_element(element, "textarea") {
            return required && self.control_value(element).is_empty();
        }
        if self.is_html_element(element, "select") {
            if !required {
                return false;
            }
            let options = self.select_options(element);
            let selected: Vec<NodeId> = options
                .iter()
                .copied()
                .filter(|&o| self.selectedness(o))
                .collect();
            if selected.is_empty() {
                return true;
            }
            // A placeholder label option selected alone counts as missing.
            let placeholder = !self.has_attr(element, "multiple")
                && self.display_size(element) == 1
                && options.first().is_some_and(|&first| {
                    self.option_value(first).is_empty() && self.parent(first) == Some(element)
                });
            return placeholder && selected == [options[0]];
        }
        false
    }

    /// Whether a number / range / date-like input has a range and its value is outside it.
    #[must_use]
    pub fn has_range_limitations(&self, element: NodeId) -> bool {
        self.is_html_element(element, "input")
            && matches!(self.input_type(element).as_str(), "number" | "range")
            && (self.has_attr(element, "min") || self.has_attr(element, "max"))
    }

    /// Whether the value is outside `min` / `max` (`:out-of-range`).
    #[must_use]
    pub fn is_out_of_range(&self, element: NodeId) -> bool {
        if !self.has_range_limitations(element) {
            return false;
        }
        let Some(value) = parse_float(&self.control_value(element)) else {
            return false;
        };
        let below = self
            .attr(element, "min")
            .and_then(parse_float)
            .is_some_and(|m| value < m);
        let above = self
            .attr(element, "max")
            .and_then(parse_float)
            .is_some_and(|m| value > m);
        below || above
    }

    /// Whether the `placeholder` is shown (`:placeholder-shown`).
    #[must_use]
    pub fn placeholder_shown(&self, element: NodeId) -> bool {
        let candidate = (self.is_html_element(element, "input")
            && matches!(
                self.input_type(element).as_str(),
                "text" | "search" | "url" | "tel" | "email" | "password" | "number"
            ))
            || self.is_html_element(element, "textarea");
        candidate && self.has_attr(element, "placeholder") && self.control_value(element).is_empty()
    }

    /// Whether the element is mutable for `:read-write`.
    #[must_use]
    pub fn is_read_write(&self, element: NodeId) -> bool {
        if self.is_html_element(element, "input") {
            let text_like = !matches!(
                self.input_type(element).as_str(),
                "hidden"
                    | "range"
                    | "color"
                    | "checkbox"
                    | "radio"
                    | "file"
                    | "submit"
                    | "image"
                    | "reset"
                    | "button"
            );
            return text_like
                && !self.has_attr(element, "readonly")
                && !self.is_actually_disabled(element);
        }
        if self.is_html_element(element, "textarea") {
            return !self.has_attr(element, "readonly") && !self.is_actually_disabled(element);
        }
        self.is_editing_host_or_editable(element)
    }

    /// Whether an element is editable through `contenteditable`.
    #[must_use]
    pub fn is_editing_host_or_editable(&self, element: NodeId) -> bool {
        // Looked up once: every restyled element asks, and few pages have the attribute.
        let Some(name) = self.lookup_atom("contenteditable") else {
            return false;
        };
        for ancestor in self.inclusive_ancestors(element) {
            let Some(data) = self.element_data(ancestor) else {
                continue;
            };
            if data.name.ns != Ns::Html {
                continue;
            }
            if let Some(index) = self.find_attr_ns(ancestor, Ns::None, name) {
                return match data.attrs[index].value.to_ascii_lowercase().as_str() {
                    "" | "true" | "plaintext-only" => true,
                    "false" => false,
                    _ => continue,
                };
            }
        }
        false
    }
}

fn keep_if(value: &str, valid: fn(&str) -> bool) -> String {
    if valid(value) {
        value.to_string()
    } else {
        String::new()
    }
}

/// The HTML *rules for parsing floating-point number values* (strict valid-number check).
fn parse_float(text: &str) -> Option<f64> {
    let t = text;
    if t.is_empty() || t.starts_with('+') || t.ends_with('.') || t.starts_with('.') && t.len() == 1
    {
        return None;
    }
    let body = t.strip_prefix('-').unwrap_or(t);
    if body.starts_with('.') || body.is_empty() {
        return None;
    }
    if !body
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '-' | '+'))
    {
        return None;
    }
    t.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        #[allow(clippy::cast_possible_truncation)]
        // Whole numbers below 1e15 fit in i64 exactly.
        let whole = value as i64;
        whole.to_string()
    } else {
        value.to_string()
    }
}

fn digits(text: &str, count: usize) -> Option<u32> {
    (text.len() == count && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

const fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        2 => {
            if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn parse_year_month(text: &str) -> Option<(u32, u32)> {
    let (year, month) = text.rsplit_once('-')?;
    if year.len() < 4 || !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: u32 = year.parse().ok().filter(|&y| y > 0)?;
    let month = digits(month, 2).filter(|m| (1..=12).contains(m))?;
    Some((year, month))
}

fn is_valid_month(text: &str) -> bool {
    parse_year_month(text).is_some()
}

fn is_valid_date(text: &str) -> bool {
    let Some((ym, day)) = text.rsplit_once('-') else {
        return false;
    };
    let Some((year, month)) = parse_year_month(ym) else {
        return false;
    };
    digits(day, 2).is_some_and(|d| d >= 1 && d <= days_in_month(year, month))
}

fn is_valid_week(text: &str) -> bool {
    let Some((year, week)) = text.split_once("-W") else {
        return false;
    };
    year.len() >= 4
        && year.bytes().all(|b| b.is_ascii_digit())
        && digits(week, 2).is_some_and(|w| (1..=53).contains(&w))
}

fn is_valid_time(text: &str) -> bool {
    let mut parts = text.splitn(3, ':');
    let (Some(h), Some(m)) = (parts.next(), parts.next()) else {
        return false;
    };
    if digits(h, 2).is_none_or(|h| h >= 24) || digits(m, 2).is_none_or(|m| m >= 60) {
        return false;
    }
    parts.next().is_none_or(|s| {
        let (sec, frac) = s.split_once('.').unwrap_or((s, ""));
        digits(sec, 2).is_some_and(|s| s < 60)
            && frac.len() <= 3
            && frac.bytes().all(|b| b.is_ascii_digit())
            && !(s.contains('.') && frac.is_empty())
    })
}

fn is_valid_email(text: &str) -> bool {
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && local
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".!#$%&'*+/=?^_`{|}~-".contains(c))
        && !domain.is_empty()
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

fn is_valid_email_list(text: &str, multiple: bool) -> bool {
    if multiple {
        text.split(',')
            .all(|e| is_valid_email(names::trim_ascii_whitespace(e)))
    } else {
        is_valid_email(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(dom: &mut Dom, name: &str) -> NodeId {
        let doc = dom.document();
        let e = dom.create_element(doc, name).unwrap();
        let body = dom.body(doc).or_else(|| dom.document_element(doc));
        match body {
            Some(b) => dom.append_child(b, e).unwrap(),
            None => dom.append_child(doc, e).unwrap(),
        };
        e
    }

    #[test]
    fn input_value_modes_and_sanitization() {
        let mut dom = Dom::new();
        let root = el(&mut dom, "form");
        let doc = dom.document();
        let input = dom.create_element(doc, "input").unwrap();
        dom.append_child(root, input).unwrap();
        dom.set_attribute(input, "value", "a\nb").unwrap();
        assert_eq!(dom.control_value(input), "ab");
        assert!(!dom.dirty_value(input));
        dom.set_control_value(input, "typed");
        assert!(dom.dirty_value(input));
        dom.set_attribute(input, "value", "attr").unwrap();
        assert_eq!(dom.control_value(input), "typed");
        dom.set_attribute(input, "type", "checkbox").unwrap();
        assert_eq!(dom.control_value(input), "attr");
        dom.remove_attribute(input, "value");
        assert_eq!(dom.control_value(input), "on");
        dom.set_attribute(input, "type", "number").unwrap();
        dom.set_control_value(input, "12x");
        assert_eq!(dom.control_value(input), "");
        dom.set_control_value(input, "-1.5e3");
        assert_eq!(dom.control_value(input), "-1.5e3");
        dom.set_attribute(input, "type", "color").unwrap();
        dom.set_control_value(input, "#ABCDEF");
        assert_eq!(dom.control_value(input), "#abcdef");
        dom.set_attribute(input, "type", "range").unwrap();
        dom.set_control_value(input, "");
        assert_eq!(dom.control_value(input), "50");
        dom.set_attribute(input, "type", "date").unwrap();
        dom.set_control_value(input, "2024-02-30");
        assert_eq!(dom.control_value(input), "");
        dom.set_control_value(input, "2024-02-29");
        assert_eq!(dom.control_value(input), "2024-02-29");
        dom.reset_form(root);
        assert!(!dom.dirty_value(input));
    }

    #[test]
    fn checkboxes_and_radio_groups() {
        let mut dom = Dom::new();
        let form = el(&mut dom, "form");
        let doc = dom.document();
        let mut radios = Vec::new();
        for _ in 0..3 {
            let r = dom.create_element(doc, "input").unwrap();
            dom.set_attribute(r, "type", "radio").unwrap();
            dom.set_attribute(r, "name", "g").unwrap();
            dom.append_child(form, r).unwrap();
            radios.push(r);
        }
        dom.set_attribute(radios[0], "checked", "").unwrap();
        assert!(dom.checkedness(radios[0]));
        dom.set_checked(radios[1], true);
        assert!(!dom.checkedness(radios[0]));
        assert!(dom.checkedness(radios[1]));
        // Dirty: the attribute no longer changes checkedness.
        dom.remove_attribute(radios[1], "checked");
        assert!(dom.checkedness(radios[1]));
        assert_eq!(dom.radio_group(radios[2]).len(), 3);
        dom.reset_form(form);
        assert!(dom.checkedness(radios[0]));
        assert!(!dom.checkedness(radios[1]));
    }

    #[test]
    fn select_selectedness() {
        let mut dom = Dom::new();
        let select = el(&mut dom, "select");
        let doc = dom.document();
        let mut options = Vec::new();
        for value in ["a", "b", "c"] {
            let o = dom.create_element(doc, "option").unwrap();
            let t = dom.create_text(doc, &format!("  {value}  x "));
            dom.append_child(o, t).unwrap();
            dom.set_attribute(o, "value", value).unwrap();
            dom.append_child(select, o).unwrap();
            options.push(o);
        }
        assert_eq!(dom.selected_index(select), 0);
        assert_eq!(dom.control_value(select), "a");
        dom.set_attribute(options[2], "selected", "").unwrap();
        assert_eq!(dom.selected_index(select), 2);
        dom.set_control_value(select, "b");
        assert_eq!(dom.selected_index(select), 1);
        dom.set_selected_index(select, -1);
        assert_eq!(dom.selected_index(select), -1);
        dom.set_option_selected(options[0], true);
        assert_eq!(dom.control_value(select), "a");
        assert_eq!(dom.option_text(options[0]), "a x");
        dom.remove_attribute(options[0], "value");
        assert_eq!(dom.option_value(options[0]), "a x");
    }

    #[test]
    fn textarea_values() {
        let mut dom = Dom::new();
        let ta = el(&mut dom, "textarea");
        dom.set_text_content(ta, "a\r\nb");
        assert_eq!(dom.control_value(ta), "a\nb");
        assert_eq!(dom.default_value(ta), "a\r\nb");
        dom.set_control_value(ta, "new");
        dom.set_text_content(ta, "changed default");
        assert_eq!(dom.control_value(ta), "new");
    }

    #[test]
    fn disabled_and_validity() {
        let mut dom = Dom::new();
        let fieldset = el(&mut dom, "fieldset");
        let doc = dom.document();
        let legend = dom.create_element(doc, "legend").unwrap();
        let in_legend = dom.create_element(doc, "input").unwrap();
        dom.append_child(legend, in_legend).unwrap();
        dom.append_child(fieldset, legend).unwrap();
        let input = dom.create_element(doc, "input").unwrap();
        dom.append_child(fieldset, input).unwrap();
        dom.set_attribute(fieldset, "disabled", "").unwrap();
        assert!(dom.is_actually_disabled(input));
        assert!(!dom.is_actually_disabled(in_legend));
        dom.remove_attribute(fieldset, "disabled");
        dom.set_attribute(input, "required", "").unwrap();
        assert!(dom.is_invalid(input));
        dom.set_control_value(input, "x");
        assert!(!dom.is_invalid(input));
        dom.set_attribute(input, "type", "email").unwrap();
        assert!(dom.is_invalid(input));
        dom.set_control_value(input, "a@b.c");
        assert!(!dom.is_invalid(input));
        dom.set_attribute(input, "type", "number").unwrap();
        dom.set_attribute(input, "max", "5").unwrap();
        dom.set_control_value(input, "7");
        assert!(dom.is_out_of_range(input));
        assert!(dom.is_invalid(input));
    }

    #[test]
    fn labels_and_summary() {
        let mut dom = Dom::new();
        let label = el(&mut dom, "label");
        let doc = dom.document();
        let input = dom.create_element(doc, "input").unwrap();
        dom.append_child(label, input).unwrap();
        assert_eq!(dom.labeled_control(label), Some(input));
        let details = el(&mut dom, "details");
        let s1 = dom.create_element(doc, "summary").unwrap();
        let s2 = dom.create_element(doc, "summary").unwrap();
        dom.append_child(details, s1).unwrap();
        dom.append_child(details, s2).unwrap();
        assert_eq!(dom.summary_details(s1), Some(details));
        assert_eq!(dom.summary_details(s2), None);
    }

    #[test]
    fn date_time_validators() {
        assert!(is_valid_time("23:59"));
        assert!(is_valid_time("23:59:59.999"));
        assert!(!is_valid_time("24:00"));
        assert!(!is_valid_time("12:00:00."));
        assert!(is_valid_week("2024-W53"));
        assert!(!is_valid_week("2024-W54"));
        assert!(is_valid_month("2024-12"));
        assert!(!is_valid_month("2024-13"));
        assert!(parse_float("1e3").is_some());
        assert!(parse_float("+1").is_none());
        assert!(parse_float("1.").is_none());
    }
}
