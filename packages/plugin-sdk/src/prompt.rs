//! Prompt data types for building interactive user prompts.
//!
//! These types define the structure of prompt requests, field types, validation
//! rules, and response values.  The actual prompt host registration and
//! async submission machinery lives in `bmux_cli::runtime::prompt` — this
//! module only provides the serializable data model so that plugins can
//! construct prompts without depending on the full CLI crate.

use bmux_plugin_runtime::run_shared::RunShared;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use switchy_thread::sync::atomic::{AtomicU64, Ordering};

// ── Prompt policy & layout ───────────────────────────────────────────────────

/// Controls how a prompt request interacts with already-queued prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptPolicy {
    /// Always append to the end of the queue.
    Enqueue,
    /// Cancel the active prompt (if any) and jump to the front.
    ReplaceActive,
    /// If another prompt is already active or queued, reject immediately
    /// with [`PromptResponse::RejectedBusy`].
    RejectIfBusy,
}

/// Width constraints for the prompt overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptWidth {
    pub min: u16,
    pub max: u16,
}

impl Default for PromptWidth {
    fn default() -> Self {
        Self { min: 40, max: 92 }
    }
}

// ── Options ──────────────────────────────────────────────────────────────────

/// A selectable option for [`PromptField::SingleSelect`] and
/// [`PromptField::MultiToggle`] prompts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptOption {
    pub value: String,
    pub label: String,
    /// Optional caller-defined text used by searchable prompts. When absent,
    /// hosts search only the label. Details and key hints are presentation metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_text: Option<String>,
    /// Primary searchable value for ordered relevance; independent of display labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_primary: Option<String>,
    /// Optional secondary description rendered with muted styling by capable hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Optional active keybinding or shortcut hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_hint: Option<String>,
    /// Caller-owned ordering used only by the explicitly selected ordered-v1 search mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_order: Option<PromptSearchOrder>,
}

/// Generic ordering metadata; groups precede ranking (for example, pinned items).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSearchOrder {
    pub group: u8,
    pub initial: usize,
    pub filtered: usize,
}

impl PromptOption {
    #[must_use]
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            search_text: None,
            search_primary: None,
            detail: None,
            key_hint: None,
            search_order: None,
        }
    }

    /// Set optional caller-defined searchable text.
    #[must_use]
    pub fn search_text(mut self, search_text: impl Into<String>) -> Self {
        self.search_text = Some(search_text.into());
        self
    }

    /// Set optional secondary descriptive text.
    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Set an optional active keybinding or shortcut hint.
    #[must_use]
    pub fn key_hint(mut self, key_hint: impl Into<String>) -> Self {
        self.key_hint = Some(key_hint.into());
        self
    }
}

// ── Validation ───────────────────────────────────────────────────────────────

/// Validation rules for [`PromptField::TextInput`] fields.
///
/// When a validation rule is set, the prompt UI will check the user's input
/// on submission and display an inline error if the value is invalid.  The
/// prompt stays open until the user corrects the input or cancels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptValidation {
    /// The value must not be empty or whitespace-only.
    NonEmpty,
    /// The value must parse as a positive integer (`u64 > 0`).
    PositiveInteger,
    /// The value must parse as an integer (`i64`).
    Integer,
    /// The value must parse as a floating-point number (`f64`).
    Number,
    /// The value must match a regular expression pattern.
    Regex {
        /// The regex pattern (as a string).
        pattern: String,
        /// Human-readable error message shown when validation fails.
        message: String,
    },
}

impl PromptValidation {
    /// Validate a text input value against this rule.
    ///
    /// Returns `Ok(())` if valid, or `Err(message)` with a human-readable
    /// error description.
    ///
    /// # Errors
    ///
    /// Returns `Err(String)` with a human-readable message when the value
    /// does not satisfy the validation rule.
    pub fn validate(&self, value: &str) -> Result<(), String> {
        match self {
            Self::NonEmpty => {
                if value.trim().is_empty() {
                    Err("value must not be empty".to_string())
                } else {
                    Ok(())
                }
            }
            Self::PositiveInteger => match value.trim().parse::<u64>() {
                Ok(0) => Err("value must be a positive integer (> 0)".to_string()),
                Ok(_) => Ok(()),
                Err(_) => Err("value must be a positive integer".to_string()),
            },
            Self::Integer => {
                if value.trim().parse::<i64>().is_ok() {
                    Ok(())
                } else {
                    Err("value must be an integer".to_string())
                }
            }
            Self::Number => {
                if value.trim().parse::<f64>().is_ok() {
                    Ok(())
                } else {
                    Err("value must be a number".to_string())
                }
            }
            Self::Regex { pattern, message } => {
                // Best-effort regex validation using a simple approach.
                // A regex engine is intentionally not a dependency of the
                // SDK — callers that need regex validation should ensure
                // the pattern is valid before constructing the prompt.
                //
                // At the SDK level we store the pattern; the host (bmux_cli)
                // performs the actual regex match.
                //
                // This method always returns Ok for Regex variants — the host
                // prompt UI is responsible for the actual match.
                let _ = (pattern, message);
                Ok(())
            }
        }
    }
}

// ── Field types ──────────────────────────────────────────────────────────────

/// The concrete field type for a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptField {
    /// Yes / No confirmation.
    Confirm {
        default: bool,
        yes_label: String,
        no_label: String,
    },
    /// Free-text input.
    TextInput {
        initial_value: String,
        placeholder: Option<String>,
        required: bool,
        /// Optional validation rule applied on submission.
        validation: Option<PromptValidation>,
    },
    /// Pick one option from a list.
    SingleSelect {
        options: Vec<PromptOption>,
        default_index: usize,
        /// Emit selection-change events while the user moves through the list.
        /// Hosts can use this for live previews without waiting for submit.
        live_preview: bool,
    },
    /// Fuzzy-search a list and pick one option.
    SearchSelect {
        options: Vec<PromptOption>,
        default_index: usize,
        placeholder: Option<String>,
        /// Matching strategy used by the host while filtering options.
        #[serde(default)]
        match_mode: PromptSearchMatchMode,
        /// Wrap single-step navigation at the filtered list boundaries.
        #[serde(default)]
        wrap_selection: bool,
        /// Emit selection-change events while the user moves through the filtered list.
        /// Hosts can use this for live previews without waiting for submit.
        live_preview: bool,
    },
    /// Toggle multiple options on/off.
    MultiToggle {
        options: Vec<PromptOption>,
        default_indices: Vec<usize>,
        min_selected: usize,
    },
    /// Multi-field settings form. This is intentionally generic so plugins can
    /// use it for advanced configuration without the prompt host knowing the
    /// plugin domain.
    Form {
        sections: Vec<PromptFormSection>,
        live_preview: bool,
        /// Allow the host to restore modal-open form defaults with its reset shortcut.
        #[serde(default)]
        resettable: bool,
        /// Present form sections as pages on tiny terminals.
        #[serde(default)]
        paged_on_small: bool,
        /// Preferred field layout. Users can override this in their config.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layout: Option<PromptFormLayout>,
    },
}

/// Visual arrangement of form fields.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptFormLayout {
    /// One row per field with a right-aligned label column.
    #[default]
    Compact,
    /// Labels above bordered controls, with help text always shown.
    Stacked,
}

/// Matching strategy for searchable select prompts.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptSearchMatchMode {
    #[default]
    Fuzzy,
    Prefix,
    Substring,
    /// Explicit v1 ordered matching. Older readers reject this enum variant.
    /// Groups precede relevance. With relevance enabled, exact primary/text matches,
    /// whole words or phrases, word prefixes, and substrings outrank fuzzy-only
    /// matches, in that order. Equal literal quality uses caller-provided order;
    /// fuzzy-only ties use fuzzy score first. Empty queries use initial order.
    OrderedV1 {
        matching: PromptOrderedMatchMode,
        relevance: bool,
    },
}

/// Matching independent from caller-provided order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptOrderedMatchMode {
    Fuzzy,
    Prefix,
    Substring,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptFormSection {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub fields: Vec<PromptFormField>,
}

impl PromptFormSection {
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        fields: Vec<PromptFormField>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            description: None,
            fields,
        }
    }

    #[must_use]
    pub fn description(mut self, value: impl Into<String>) -> Self {
        self.description = Some(value.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptFormField {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
    pub disabled: bool,
    pub disabled_reason: Option<String>,
    pub required: bool,
    pub kind: PromptFormFieldKind,
    /// Error shown when the form opens, e.g. after a plugin rejected a value
    /// and reopened the form with the user's previous input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl PromptFormField {
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>, kind: PromptFormFieldKind) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            description: None,
            disabled: false,
            disabled_reason: None,
            required: false,
            kind,
            error: None,
        }
    }

    /// Text field with an initial value.
    #[must_use]
    pub fn text(
        id: impl Into<String>,
        label: impl Into<String>,
        initial: impl Into<String>,
    ) -> Self {
        Self::new(
            id,
            label,
            PromptFormFieldKind::Text {
                initial_value: initial.into(),
                placeholder: None,
                validation: None,
            },
        )
    }

    /// Boolean toggle.
    #[must_use]
    pub fn toggle(id: impl Into<String>, label: impl Into<String>, default: bool) -> Self {
        Self::new(id, label, PromptFormFieldKind::Bool { default })
    }

    /// Single choice among `options`.
    #[must_use]
    pub fn choice(
        id: impl Into<String>,
        label: impl Into<String>,
        options: Vec<PromptOption>,
        default_index: usize,
    ) -> Self {
        Self::new(
            id,
            label,
            PromptFormFieldKind::SingleSelect {
                options,
                default_index,
            },
        )
    }

    /// Any number of `options`.
    #[must_use]
    pub fn multi(
        id: impl Into<String>,
        label: impl Into<String>,
        options: Vec<PromptOption>,
        default_indices: Vec<usize>,
    ) -> Self {
        Self::new(
            id,
            label,
            PromptFormFieldKind::MultiToggle {
                options,
                default_indices,
                min_selected: 0,
            },
        )
    }

    /// Set the placeholder of a text field.
    #[must_use]
    pub fn placeholder(mut self, value: impl Into<String>) -> Self {
        if let PromptFormFieldKind::Text { placeholder, .. } = &mut self.kind {
            *placeholder = Some(value.into());
        }
        self
    }

    /// Set the validation rule of a text field.
    #[must_use]
    pub fn validation(mut self, rule: PromptValidation) -> Self {
        if let PromptFormFieldKind::Text { validation, .. } = &mut self.kind {
            *validation = Some(rule);
        }
        self
    }

    /// Show `message` on this field when the form opens.
    #[must_use]
    pub fn error(mut self, message: impl Into<String>) -> Self {
        self.error = Some(message.into());
        self
    }

    #[must_use]
    pub fn description(mut self, value: impl Into<String>) -> Self {
        self.description = Some(value.into());
        self
    }

    #[must_use]
    pub fn disabled(mut self, reason: impl Into<String>) -> Self {
        self.disabled = true;
        self.disabled_reason = Some(reason.into());
        self
    }

    #[must_use]
    pub const fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptFormFieldKind {
    Bool {
        default: bool,
    },
    Text {
        initial_value: String,
        placeholder: Option<String>,
        validation: Option<PromptValidation>,
    },
    Integer {
        initial_value: i64,
        min: Option<i64>,
        max: Option<i64>,
    },
    Number {
        initial_value: String,
        min: Option<String>,
        max: Option<String>,
    },
    SingleSelect {
        options: Vec<PromptOption>,
        default_index: usize,
    },
    MultiToggle {
        options: Vec<PromptOption>,
        default_indices: Vec<usize>,
        min_selected: usize,
    },
}

// ── Prompt request ───────────────────────────────────────────────────────────

// simulation-safe: one per run
static PROMPT_REQUEST_SEQUENCE: RunShared<AtomicU64> = RunShared::new(|| AtomicU64::new(1));

fn next_prompt_id() -> u64 {
    PROMPT_REQUEST_SEQUENCE.with(|next| next.fetch_add(1, Ordering::Relaxed))
}

/// A complete prompt request.
///
/// Constructed via the builder methods [`PromptRequest::confirm`],
/// [`PromptRequest::text_input`], [`PromptRequest::single_select`], and
/// [`PromptRequest::multi_toggle`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptRequest {
    pub id: u64,
    pub owner_plugin_id: Option<String>,
    pub modal_id: Option<String>,
    pub title: String,
    pub message: Option<String>,
    pub submit_label: String,
    pub cancel_label: String,
    pub esc_cancels: bool,
    pub policy: PromptPolicy,
    pub width: PromptWidth,
    /// Optional advisory cap on total overlay rows, including chrome. Hosts clamp
    /// this to their minimum usable height and available terminal geometry.
    /// Absent values preserve legacy sizing; older hosts may ignore this hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u16>,
    pub field: PromptField,
}

impl PromptRequest {
    // ── Constructors ─────────────────────────────────────────────────

    #[must_use]
    pub fn confirm(title: impl Into<String>) -> Self {
        Self {
            id: next_prompt_id(),
            owner_plugin_id: None,
            modal_id: None,
            title: title.into(),
            message: None,
            submit_label: "Submit".to_string(),
            cancel_label: "Cancel".to_string(),
            esc_cancels: true,
            policy: PromptPolicy::Enqueue,
            width: PromptWidth::default(),
            max_height: None,
            field: PromptField::Confirm {
                default: false,
                yes_label: "Yes".to_string(),
                no_label: "No".to_string(),
            },
        }
    }

    #[must_use]
    pub fn text_input(title: impl Into<String>) -> Self {
        Self {
            id: next_prompt_id(),
            owner_plugin_id: None,
            modal_id: None,
            title: title.into(),
            message: None,
            submit_label: "Submit".to_string(),
            cancel_label: "Cancel".to_string(),
            esc_cancels: true,
            policy: PromptPolicy::Enqueue,
            width: PromptWidth::default(),
            max_height: None,
            field: PromptField::TextInput {
                initial_value: String::new(),
                placeholder: None,
                required: false,
                validation: None,
            },
        }
    }

    #[must_use]
    pub fn single_select(title: impl Into<String>, options: Vec<PromptOption>) -> Self {
        Self {
            id: next_prompt_id(),
            owner_plugin_id: None,
            modal_id: None,
            title: title.into(),
            message: None,
            submit_label: "Select".to_string(),
            cancel_label: "Cancel".to_string(),
            esc_cancels: true,
            policy: PromptPolicy::Enqueue,
            width: PromptWidth::default(),
            max_height: None,
            field: PromptField::SingleSelect {
                options,
                default_index: 0,
                live_preview: false,
            },
        }
    }

    #[must_use]
    pub fn search_select(title: impl Into<String>, options: Vec<PromptOption>) -> Self {
        Self {
            id: next_prompt_id(),
            owner_plugin_id: None,
            modal_id: None,
            title: title.into(),
            message: None,
            submit_label: "Select".to_string(),
            cancel_label: "Cancel".to_string(),
            esc_cancels: true,
            policy: PromptPolicy::Enqueue,
            width: PromptWidth::default(),
            max_height: None,
            field: PromptField::SearchSelect {
                options,
                default_index: 0,
                placeholder: Some("Type to search".to_string()),
                match_mode: PromptSearchMatchMode::Fuzzy,
                wrap_selection: false,
                live_preview: false,
            },
        }
    }

    #[must_use]
    pub fn multi_toggle(title: impl Into<String>, options: Vec<PromptOption>) -> Self {
        Self {
            id: next_prompt_id(),
            owner_plugin_id: None,
            modal_id: None,
            title: title.into(),
            message: None,
            submit_label: "Apply".to_string(),
            cancel_label: "Cancel".to_string(),
            esc_cancels: true,
            policy: PromptPolicy::Enqueue,
            width: PromptWidth::default(),
            max_height: None,
            field: PromptField::MultiToggle {
                options,
                default_indices: Vec::new(),
                min_selected: 0,
            },
        }
    }

    #[must_use]
    pub fn form(title: impl Into<String>, sections: Vec<PromptFormSection>) -> Self {
        Self {
            id: next_prompt_id(),
            owner_plugin_id: None,
            modal_id: None,
            title: title.into(),
            message: None,
            submit_label: "Apply".to_string(),
            cancel_label: "Cancel".to_string(),
            esc_cancels: true,
            policy: PromptPolicy::Enqueue,
            width: PromptWidth::default(),
            max_height: None,
            field: PromptField::Form {
                sections,
                live_preview: false,
                resettable: false,
                paged_on_small: false,
                layout: None,
            },
        }
    }

    // ── Builder methods ──────────────────────────────────────────────

    #[must_use]
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    #[must_use]
    pub fn submit_label(mut self, label: impl Into<String>) -> Self {
        self.submit_label = label.into();
        self
    }

    #[must_use]
    pub fn cancel_label(mut self, label: impl Into<String>) -> Self {
        self.cancel_label = label.into();
        self
    }

    #[must_use]
    pub const fn esc_cancels(mut self, enabled: bool) -> Self {
        self.esc_cancels = enabled;
        self
    }

    #[must_use]
    pub const fn policy(mut self, policy: PromptPolicy) -> Self {
        self.policy = policy;
        self
    }

    #[must_use]
    pub const fn width_range(mut self, min: u16, max: u16) -> Self {
        let normalized = if min <= max {
            PromptWidth { min, max }
        } else {
            PromptWidth { min: max, max: min }
        };
        self.width = normalized;
        self
    }

    /// Cap the total overlay height while retaining content-driven sizing.
    #[must_use]
    pub const fn max_height(mut self, rows: u16) -> Self {
        self.max_height = Some(rows);
        self
    }

    #[must_use]
    pub fn owner_plugin_id(mut self, value: impl Into<String>) -> Self {
        self.owner_plugin_id = Some(value.into());
        self
    }

    #[must_use]
    pub fn modal_id(mut self, value: impl Into<String>) -> Self {
        self.modal_id = Some(value.into());
        self
    }

    #[must_use]
    pub const fn confirm_default(mut self, default: bool) -> Self {
        if let PromptField::Confirm {
            default: slot_default,
            ..
        } = &mut self.field
        {
            *slot_default = default;
        }
        self
    }

    #[must_use]
    pub fn confirm_labels(mut self, yes: impl Into<String>, no: impl Into<String>) -> Self {
        if let PromptField::Confirm {
            yes_label,
            no_label,
            ..
        } = &mut self.field
        {
            *yes_label = yes.into();
            *no_label = no.into();
        }
        self
    }

    #[must_use]
    pub fn input_initial(mut self, value: impl Into<String>) -> Self {
        if let PromptField::TextInput { initial_value, .. } = &mut self.field {
            *initial_value = value.into();
        }
        self
    }

    #[must_use]
    pub fn input_placeholder(mut self, value: impl Into<String>) -> Self {
        if let PromptField::TextInput { placeholder, .. } = &mut self.field {
            *placeholder = Some(value.into());
        }
        self
    }

    #[must_use]
    pub const fn input_required(mut self, required: bool) -> Self {
        if let PromptField::TextInput {
            required: slot_required,
            ..
        } = &mut self.field
        {
            *slot_required = required;
        }
        self
    }

    /// Set a validation rule for a [`PromptField::TextInput`] field.
    ///
    /// The validation is checked when the user presses Enter.  If it fails,
    /// the prompt stays open and an error message is displayed inline.
    #[must_use]
    pub fn input_validation(mut self, validation: PromptValidation) -> Self {
        if let PromptField::TextInput {
            validation: slot, ..
        } = &mut self.field
        {
            *slot = Some(validation);
        }
        self
    }

    #[must_use]
    pub const fn single_default_index(mut self, index: usize) -> Self {
        if let PromptField::SingleSelect { default_index, .. } = &mut self.field {
            *default_index = index;
        }
        self
    }

    #[must_use]
    pub const fn single_live_preview(mut self, enabled: bool) -> Self {
        match &mut self.field {
            PromptField::SingleSelect { live_preview, .. }
            | PromptField::SearchSelect { live_preview, .. } => {
                *live_preview = enabled;
            }
            _ => {}
        }
        self
    }

    #[must_use]
    pub fn search_placeholder(mut self, value: impl Into<String>) -> Self {
        if let PromptField::SearchSelect { placeholder, .. } = &mut self.field {
            *placeholder = Some(value.into());
        }
        self
    }

    #[must_use]
    pub const fn search_match_mode(mut self, mode: PromptSearchMatchMode) -> Self {
        if let PromptField::SearchSelect { match_mode, .. } = &mut self.field {
            *match_mode = mode;
        }
        self
    }

    /// Configure wrapping for single-step searchable-list navigation.
    #[must_use]
    pub const fn search_wrap_selection(mut self, wrap: bool) -> Self {
        if let PromptField::SearchSelect { wrap_selection, .. } = &mut self.field {
            *wrap_selection = wrap;
        }
        self
    }

    #[must_use]
    pub fn multi_defaults(mut self, indices: Vec<usize>) -> Self {
        if let PromptField::MultiToggle {
            default_indices, ..
        } = &mut self.field
        {
            *default_indices = indices;
        }
        self
    }

    #[must_use]
    pub const fn multi_min_selected(mut self, min_selected: usize) -> Self {
        if let PromptField::MultiToggle {
            min_selected: slot_min,
            ..
        } = &mut self.field
        {
            *slot_min = min_selected;
        }
        self
    }

    #[must_use]
    pub const fn form_live_preview(mut self, enabled: bool) -> Self {
        if let PromptField::Form { live_preview, .. } = &mut self.field {
            *live_preview = enabled;
        }
        self
    }

    #[must_use]
    pub const fn form_resettable(mut self, enabled: bool) -> Self {
        if let PromptField::Form { resettable, .. } = &mut self.field {
            *resettable = enabled;
        }
        self
    }

    /// Prefer a field layout for a form prompt.
    #[must_use]
    pub const fn form_layout(mut self, value: PromptFormLayout) -> Self {
        if let PromptField::Form { layout, .. } = &mut self.field {
            *layout = Some(value);
        }
        self
    }

    #[must_use]
    pub const fn form_paged_on_small(mut self, enabled: bool) -> Self {
        if let PromptField::Form { paged_on_small, .. } = &mut self.field {
            *paged_on_small = enabled;
        }
        self
    }
}

// ── Response types ───────────────────────────────────────────────────────────

/// The typed value extracted from a completed prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptValue {
    Confirm(bool),
    Text(String),
    Single(String),
    Multi(Vec<String>),
    Form(BTreeMap<String, PromptFormValue>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptFormValue {
    Bool(bool),
    Text(String),
    Integer(i64),
    Number(String),
    Single(String),
    Multi(Vec<String>),
}

/// The outcome of a prompt interaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptResponse {
    /// The user submitted a value.
    Submitted(PromptValue),
    /// The user cancelled (e.g. pressed Esc).
    Cancelled,
    /// The prompt was rejected because the host was busy and the policy
    /// was [`PromptPolicy::RejectIfBusy`].
    RejectedBusy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptEvent {
    SelectionChanged {
        index: usize,
        value: String,
    },
    FormChanged {
        field_id: String,
        value: PromptFormValue,
        values: BTreeMap<String, PromptFormValue>,
    },
}

impl PromptResponse {
    #[must_use]
    pub const fn submitted_value(&self) -> Option<&PromptValue> {
        if let Self::Submitted(value) = self {
            Some(value)
        } else {
            None
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_height_hint_preserves_legacy_requests() {
        let request = PromptRequest::confirm("Continue?");
        let value = serde_json::to_value(&request).expect("serialize");
        assert!(value.get("max_height").is_none());
        assert_eq!(
            serde_json::from_value::<PromptRequest>(value).expect("legacy request"),
            request
        );
        let bounded = request.max_height(30);
        let value = serde_json::to_value(&bounded).expect("serialize bounded request");
        assert_eq!(
            serde_json::from_value::<PromptRequest>(value).expect("bounded request"),
            bounded
        );
    }

    #[test]
    fn form_layout_and_field_error_preserve_legacy_forms() {
        let legacy = PromptRequest::form(
            "Settings",
            vec![PromptFormSection::new(
                "general",
                "General",
                vec![PromptFormField::text("name", "Name", "")],
            )],
        );
        let value = serde_json::to_value(&legacy).expect("serialize");
        let form = &value["field"]["form"];
        assert!(form.get("layout").is_none());
        assert!(form["sections"][0]["fields"][0].get("error").is_none());
        assert_eq!(
            serde_json::from_value::<PromptRequest>(value).expect("legacy form"),
            legacy
        );

        let hinted = legacy.form_layout(PromptFormLayout::Stacked);
        let PromptField::Form { sections, .. } = &hinted.field else {
            panic!("form field");
        };
        let mut sections = sections.clone();
        sections[0].fields[0] = sections[0].fields[0].clone().error("taken");
        let hinted = PromptRequest {
            field: PromptField::Form {
                sections,
                live_preview: false,
                resettable: false,
                paged_on_small: false,
                layout: Some(PromptFormLayout::Stacked),
            },
            ..hinted
        };
        let value = serde_json::to_value(&hinted).expect("serialize hinted form");
        assert_eq!(
            serde_json::from_value::<PromptRequest>(value).expect("hinted form"),
            hinted
        );
    }

    #[test]
    fn validation_non_empty_rejects_blank() {
        let rule = PromptValidation::NonEmpty;
        assert!(rule.validate("hello").is_ok());
        assert!(rule.validate("").is_err());
        assert!(rule.validate("   ").is_err());
    }

    #[test]
    fn validation_positive_integer_accepts_valid() {
        let rule = PromptValidation::PositiveInteger;
        assert!(rule.validate("1").is_ok());
        assert!(rule.validate("42").is_ok());
        assert!(rule.validate("0").is_err());
        assert!(rule.validate("-1").is_err());
        assert!(rule.validate("abc").is_err());
        assert!(rule.validate("").is_err());
    }

    #[test]
    fn validation_integer_accepts_negative() {
        let rule = PromptValidation::Integer;
        assert!(rule.validate("0").is_ok());
        assert!(rule.validate("-42").is_ok());
        assert!(rule.validate("100").is_ok());
        assert!(rule.validate("3.14").is_err());
        assert!(rule.validate("abc").is_err());
    }

    #[test]
    fn validation_number_accepts_float() {
        let rule = PromptValidation::Number;
        assert!(rule.validate("3.14").is_ok());
        assert!(rule.validate("-0.5").is_ok());
        assert!(rule.validate("42").is_ok());
        assert!(rule.validate("abc").is_err());
    }

    #[test]
    fn validation_regex_defers_to_host() {
        let rule = PromptValidation::Regex {
            pattern: r"^\d+$".to_string(),
            message: "digits only".to_string(),
        };
        // SDK-level validate always returns Ok for Regex — host handles it.
        assert!(rule.validate("anything").is_ok());
    }

    #[test]
    fn text_input_builder_sets_validation() {
        let request = PromptRequest::text_input("Duration")
            .input_validation(PromptValidation::PositiveInteger);
        let PromptField::TextInput { validation, .. } = &request.field else {
            panic!("expected TextInput");
        };
        assert_eq!(validation, &Some(PromptValidation::PositiveInteger));
    }

    #[test]
    fn prompt_option_metadata_round_trips_through_service_codec() {
        let option = PromptOption::new("quit", "Quit")
            .detail("Close the current client")
            .key_hint("Ctrl-A q");

        let payload = crate::encode_service_message(&option).expect("encode prompt option");
        let decoded: PromptOption =
            crate::decode_service_message(&payload).expect("decode prompt option");

        assert_eq!(decoded, option);
    }

    #[test]
    fn prompt_response_submitted_value() {
        let response = PromptResponse::Submitted(PromptValue::Text("hello".into()));
        assert_eq!(
            response.submitted_value(),
            Some(&PromptValue::Text("hello".into()))
        );

        let cancelled = PromptResponse::Cancelled;
        assert_eq!(cancelled.submitted_value(), None);
    }

    #[test]
    fn prompt_form_request_round_trips_through_service_codec() {
        let request = PromptRequest::form(
            "Performance settings",
            vec![PromptFormSection::new(
                "general",
                "General",
                vec![
                    PromptFormField::new(
                        "enabled",
                        "Enabled",
                        PromptFormFieldKind::Bool { default: true },
                    ),
                    PromptFormField::new(
                        "sample_interval_ms",
                        "Sample interval",
                        PromptFormFieldKind::Integer {
                            initial_value: 1_000,
                            min: Some(250),
                            max: Some(60_000),
                        },
                    ),
                    PromptFormField::new(
                        "label",
                        "Label",
                        PromptFormFieldKind::Text {
                            initial_value: "CPU".to_string(),
                            placeholder: Some("Metric label".to_string()),
                            validation: Some(PromptValidation::NonEmpty),
                        },
                    ),
                ],
            )],
        );

        let payload = crate::encode_service_message(&request).expect("encode prompt request");
        let decoded: PromptRequest =
            crate::decode_service_message(&payload).expect("decode prompt request");

        assert_eq!(decoded, request);
    }

    #[test]
    fn prompt_form_values_round_trip_through_service_codec() {
        let values = BTreeMap::from([
            ("enabled".to_string(), PromptFormValue::Bool(true)),
            (
                "sample_interval_ms".to_string(),
                PromptFormValue::Integer(1_000),
            ),
            (
                "metrics".to_string(),
                PromptFormValue::Multi(vec!["cpu".to_string(), "memory".to_string()]),
            ),
        ]);

        let payload = crate::encode_service_message(&values).expect("encode form values");
        let decoded: BTreeMap<String, PromptFormValue> =
            crate::decode_service_message(&payload).expect("decode form values");

        assert_eq!(decoded, values);
    }
}
