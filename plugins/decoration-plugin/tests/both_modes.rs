//! The decoration plugin's generated providers, run in both packaging modes
//! by `TestHost`.
//!
//! The test's calls carry no client identity, so every personal-view
//! operation is refused; the shared decoration state answers and its
//! mutations go through the decoration engine, which publishes the scene on
//! the activation's event bus in both modes.

use bmux_decoration_plugin_api::decoration_commands;
use bmux_decoration_plugin_api::decoration_state::{self, BorderStyle, ValidationResult};
use bmux_decoration_plugin_api::decoration_view_v1;
use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_decoration_plugin::plugin_crate())
        .await?;

    let state = host.remote::<decoration_state::v1::Client>();
    assert_eq!(state.default_border_style().await?, BorderStyle::Ascii);
    assert_eq!(
        state.validate_theme_extension(String::new()).await?,
        ValidationResult::Ok
    );
    assert!(state.current_theme_extension().await?.is_none());

    let commands = host.remote::<decoration_commands::v1::Client>();
    assert_eq!(
        commands.set_default_border(BorderStyle::Double).await?,
        Ok(())
    );
    assert_eq!(state.default_border_style().await?, BorderStyle::Double);
    // The retained decoration scene is published on the activation's bus in
    // both modes (over plug-rt as a dylib).
    let mut scenes = host.subscribe::<bmux_scene_protocol::scene_protocol::DecorationScene>()?;
    let scene = switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, scenes.next())
        .await
        .map_err(|_| author::Error::failed(format!("{mode:?}: no decoration scene")))?
        .expect("the retained scene replays")?;
    assert!(scene.revision > 0, "{mode:?}: the plugin published a scene");
    // Script checkpoints belong to the theme coordinator.
    assert!(commands.checkpoint_script_state().await.is_err());

    // A personal view needs an authenticated connection.
    let refused = host
        .remote::<decoration_view_v1::v1::Client>()
        .scene()
        .await;
    assert!(
        refused.is_err_and(|error| error.message.contains("authenticated caller required")),
        "a view without a caller is refused"
    );
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn decoration_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}
