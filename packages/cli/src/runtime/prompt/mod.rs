//! Prompt data types, re-exported from [`bmux_plugin::prompt`].
//!
//! Prompts reach the attach loop only through activation-bound ports
//! ([`bmux_plugin::prompt::PromptPort`]); there is no process-global host.

pub use bmux_plugin::prompt::{
    PromptEvent, PromptField, PromptFormField, PromptFormFieldKind, PromptFormLayout,
    PromptFormSection, PromptFormValue, PromptOption, PromptPolicy, PromptRequest, PromptResponse,
    PromptSearchMatchMode, PromptSubmitError, PromptValidation, PromptValue, PromptWidth,
};
