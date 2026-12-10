//! The performance plugin's generated providers, run in both packaging modes
//! by `TestHost`: its own state and commands, and the theme plugin's
//! settings-provider protocol, through which the performance theme edits the
//! header settings.

use std::collections::BTreeMap;

use bmux_performance_plugin_api::{ThemeHeaderSettings, performance_state};
use bmux_plugin_sdk::{PromptRequest, author};
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_theme_plugin_api::{FormValue, theme_settings_commands, theme_settings_form};

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_performance_plugin::plugin_crate())
        .await?;
    let state = host.remote::<performance_state::v1::Client>();
    let form = host.remote::<theme_settings_form::v1::Client>();
    let commands = host.remote::<theme_settings_commands::v1::Client>();

    // The form is filled from the defaults the theme passes.
    let built = form
        .build_form(br#"{"sample_interval_ms":2500}"#.to_vec())
        .await?;
    let request = PromptRequest::try_from(built).expect("the form decodes");
    let encoded = serde_json::to_string(&request).expect("the form encodes");
    assert!(encoded.contains("2500"), "{mode:?}: {encoded}");

    // Stored settings apply, normalized, and answer what is now in effect.
    let applied = commands
        .set_settings(br#"{"sample_interval_ms":1}"#.to_vec())
        .await?;
    let applied: ThemeHeaderSettings = serde_json::from_slice(&applied).expect("settings JSON");
    assert_eq!(applied.sample_interval_ms, 500, "{mode:?}");
    assert_eq!(
        state.get_theme_header_settings().await?,
        applied,
        "{mode:?}"
    );

    // A submitted form applies the same way.
    let values = BTreeMap::from([(
        "sample_interval_ms".to_string(),
        FormValue::Integer { value: 3_000 },
    )]);
    let applied: ThemeHeaderSettings =
        serde_json::from_slice(&commands.apply_form(values).await?).expect("settings JSON");
    assert_eq!(applied.sample_interval_ms, 3_000, "{mode:?}");

    // Reset returns to the defaults, as settings that set nothing do.
    commands.reset_settings().await?;
    let reset = state.get_theme_header_settings().await?;
    assert_ne!(reset.sample_interval_ms, 3_000, "{mode:?}");
    let defaults: ThemeHeaderSettings =
        serde_json::from_slice(&commands.set_settings(b"{}".to_vec()).await?)
            .expect("settings JSON");
    assert_eq!(reset, defaults, "{mode:?}");
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn performance_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}
