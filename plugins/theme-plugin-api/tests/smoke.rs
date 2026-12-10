use bmux_plugin_sdk::{PromptFormValue, PromptRequest};
use bmux_theme_plugin_api::{
    FormValue, SettingsForm, capabilities, theme_settings_commands, theme_settings_form,
};

#[test]
fn interface_ids_match_bpdl_source() {
    assert_eq!(theme_settings_form::INTERFACE_ID, "theme-settings-form");
    assert_eq!(
        theme_settings_commands::INTERFACE_ID,
        "theme-settings-commands"
    );
    assert_eq!(capabilities::THEME_SETTINGS, "bmux.theme.settings");
}

#[test]
fn prompt_types_round_trip() {
    let value = PromptFormValue::Multi(vec!["cpu".into(), "memory".into()]);
    assert_eq!(PromptFormValue::from(FormValue::from(value.clone())), value);

    let request = PromptRequest::form("Settings", Vec::new());
    let form = SettingsForm::try_from(&request).expect("form encodes");
    let decoded = PromptRequest::try_from(form).expect("form decodes");
    assert_eq!(
        serde_json::to_value(decoded).unwrap(),
        serde_json::to_value(request).unwrap()
    );
}
