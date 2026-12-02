//! The theme plugin's generated providers and command handlers, run in both
//! packaging modes by `TestHost`.
//!
//! Theme views belong to attachments, and the test host has none: its calls
//! carry no client. That still proves both interfaces and every command are
//! declared, routed and answered, and that attachment-scoped operations
//! refuse a caller without an attachment.

use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_theme_plugin::theme_control_v1;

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
