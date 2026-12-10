//! Typed public API of the bmux theme plugin.
//!
//! The [`theme_settings_types`], [`theme_settings_form`] and
//! [`theme_settings_commands`] modules are generated from
//! `bpdl/theme-settings.bpdl`: the protocol through which the theme plugin
//! reaches the plugin that owns an external settings provider's settings.
//! Hand-written code here is limited to conversions between the wire types
//! and the SDK's prompt types.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

use bmux_plugin_sdk::{PromptFormValue, PromptRequest};

bmux_plugin_schema_macros::schema! {
    source: "bpdl/theme-settings.bpdl",
    export: export_schema,
}

pub use capabilities::THEME_SETTINGS;
pub use theme_settings_types::{FormValue, SettingsForm};

impl From<PromptFormValue> for FormValue {
    fn from(value: PromptFormValue) -> Self {
        match value {
            PromptFormValue::Bool(value) => Self::Bool { value },
            PromptFormValue::Text(value) => Self::Text { value },
            PromptFormValue::Integer(value) => Self::Integer { value },
            PromptFormValue::Number(value) => Self::Number { value },
            PromptFormValue::Single(value) => Self::Single { value },
            PromptFormValue::Multi(values) => Self::Multi { values },
        }
    }
}

impl From<FormValue> for PromptFormValue {
    fn from(value: FormValue) -> Self {
        match value {
            FormValue::Bool { value } => Self::Bool(value),
            FormValue::Text { value } => Self::Text(value),
            FormValue::Integer { value } => Self::Integer(value),
            FormValue::Number { value } => Self::Number(value),
            FormValue::Single { value } => Self::Single(value),
            FormValue::Multi { values } => Self::Multi(values),
        }
    }
}

impl TryFrom<&PromptRequest> for SettingsForm {
    type Error = serde_json::Error;

    fn try_from(value: &PromptRequest) -> Result<Self, Self::Error> {
        serde_json::to_vec(value).map(|encoded| Self { encoded })
    }
}

impl TryFrom<SettingsForm> for PromptRequest {
    type Error = serde_json::Error;

    fn try_from(value: SettingsForm) -> Result<Self, Self::Error> {
        serde_json::from_slice(&value.encoded)
    }
}
