//! The sidebar plugin's backend, run in both packaging modes by `TestHost`.
//!
//! The backend owns no presentation: each attach client installs its own,
//! which answers the visibility and width commands. The plugin activates
//! with its settings validated, and a command that reaches it (from a shell,
//! or a client without the sidebar) is refused with the same message in
//! both modes.

use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_sidebar_plugin::plugin_crate())
        .await?;
    for command in ["toggle", "show", "hide", "widen", "narrow"] {
        let refused = host.command("bmux.sidebar", command, &[]).await;
        assert!(
            refused.as_ref().is_err_and(|error| error
                .message
                .contains("only apply inside an attach client showing the sidebar")),
            "{mode:?} {command}: {refused:?}"
        );
    }
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn sidebar_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}
