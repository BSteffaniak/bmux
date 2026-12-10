//! The theme plugin's generated providers and command handlers, run in both
//! packaging modes by `TestHost`.
//!
//! Theme views belong to attachments, and the test host has none: its calls
//! carry no client. That still proves both interfaces and every command are
//! declared, routed and answered, and that attachment-scoped operations
//! refuse a caller without an attachment.
//!
//! With the decoration and performance plugins loaded, calls attributed to
//! connected clients drive the performance theme's external settings
//! provider end to end: the settings form a view submits applies and is
//! stored, the provider resets when no view displays its theme, and
//! displaying the theme again applies the stored settings.

use std::collections::BTreeMap;

use bmux_performance_plugin_api::{ThemeHeaderSettings, performance_state};
use bmux_plugin_sdk::{PromptFormValue, author};
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_theme_plugin::theme_control_v1::{self, Selection, Snapshot};

async fn contract(mode: Mode) -> author::Result<()> {
    // The theme declares a backend and a frontend role; its dylib packages
    // the backend alone.
    let host = TestHost::new(mode)
        .load(bmux_theme_plugin::plugin_crate())
        .await?;

    let control = host.remote::<theme_control_v1::v1::Client>();
    for refused in [
        control.current().await.map(|_| ()),
        control.begin_preview(0).await.map(|_| ()),
        control.cancel_preview(1).await.map(|_| ()),
    ] {
        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.message.contains("requires an attachment")),
            "{mode:?}: {refused:?}"
        );
    }

    for command in ["pick-theme", "show-theme", "refresh-theme"] {
        let refused = host.command("bmux.theme", command, &[]).await;
        assert!(
            refused.as_ref().is_err_and(|error| error
                .message
                .contains("theme command requires an attachment")),
            "{mode:?} {command}: {refused:?}"
        );
    }
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn theme_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}

fn preset(name: &str) -> Selection {
    Selection::Preset { name: name.into() }
}

fn applied(
    mode: Mode,
    step: &str,
    result: author::Result<Result<Snapshot, String>>,
) -> author::Result<Snapshot> {
    result?.map_err(|error| author::Error::failed(format!("{mode:?} {step}: {error}")))
}

async fn external_settings(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_decoration_plugin::plugin_crate())
        .await?
        .load(bmux_performance_plugin::plugin_crate())
        .await?
        .load(bmux_theme_plugin::plugin_crate())
        .await?;
    let header = host.remote::<performance_state::v1::Client>();
    let header = &header;
    let interval = move || async move {
        Ok::<_, author::Error>(header.get_theme_header_settings().await?.sample_interval_ms)
    };
    let defaults = ThemeHeaderSettings::default();
    assert_ne!(defaults.sample_interval_ms, 3_000);

    let first =
        host.remote_as_client::<theme_control_v1::v1::Client>(switchy_uuid::Uuid::from_u128(0xF1));
    let second =
        host.remote_as_client::<theme_control_v1::v1::Client>(switchy_uuid::Uuid::from_u128(0xF2));

    // Selecting the theme with nothing stored leaves the provider's defaults.
    let current = first.current().await?;
    let shown = applied(
        mode,
        "select",
        first.select(current.revision, preset("performance")).await,
    )?;
    assert_eq!(interval().await?, defaults.sample_interval_ms, "{mode:?}");

    // The submitted form applies through the provider, for every view.
    let form = serde_json::to_vec(&BTreeMap::from([(
        "sample_interval_ms",
        PromptFormValue::Integer(3_000),
    )]))
    .expect("form encodes");
    let shown = applied(
        mode,
        "submit",
        first
            .apply_external_form(shown.revision, "performance".into(), form)
            .await,
    )?;
    assert_eq!(interval().await?, 3_000, "{mode:?}");

    // A second view displaying the theme shares the settings in effect.
    let other = second.current().await?;
    let other = applied(
        mode,
        "second select",
        second.select(other.revision, preset("performance")).await,
    )?;
    assert_eq!(interval().await?, 3_000, "{mode:?}");

    // The provider stays in effect until the last view stops displaying it.
    let shown = applied(
        mode,
        "first away",
        first.select(shown.revision, preset("minimal")).await,
    )?;
    assert_eq!(interval().await?, 3_000, "{mode:?}");
    applied(
        mode,
        "second away",
        second.select(other.revision, preset("minimal")).await,
    )?;
    assert_eq!(
        header.get_theme_header_settings().await?,
        defaults,
        "{mode:?}: the provider resets"
    );

    // Displaying the theme again applies the stored settings.
    applied(
        mode,
        "back",
        first.select(shown.revision, preset("performance")).await,
    )?;
    assert_eq!(interval().await?, 3_000, "{mode:?}");
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_settings_in_both_modes() {
    both_modes(external_settings).await.unwrap();
}
