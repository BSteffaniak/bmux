//! The agents plugin's generated provider and command handlers, run in both
//! packaging modes by `TestHost`.
//!
//! The host has no pane runtime, so no pane runs an agent: the snapshot is
//! empty. That still proves the provided interface is declared, routed and
//! answered (directly when bundled, as checked frames from a dynamic
//! library), and that the commands run through the generated handler trait.

use bmux_agents_plugin_api::agents_state;
use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_agents_plugin::plugin_crate())
        .await?;

    let snapshot = host
        .client::<agents_state::v1::Client>()
        .list_agents()
        .await?;
    assert!(snapshot.panes.is_empty());
    let snapshot = host
        .remote::<agents_state::v1::Client>()
        .list_agents()
        .await?;
    assert!(snapshot.panes.is_empty());

    // An agent without an integration is refused before anything is written.
    let refused = host
        .command("bmux.agents", "install", &["not-an-agent"])
        .await;
    assert!(
        refused.is_err_and(|error| error.message.contains("no integration for `not-an-agent`")),
        "an unknown agent is refused"
    );
    let refused = host.command("bmux.agents", "report", &["dancing"]).await;
    assert!(
        refused.is_err_and(|error| error.message.contains("unknown state `dancing`")),
        "an unknown state is refused"
    );
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}
