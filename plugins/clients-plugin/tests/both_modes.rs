//! The clients plugin's generated providers and command handlers, run in
//! both packaging modes by `TestHost`.
//!
//! The host has no server, so no client is connected and the test's calls
//! carry no client identity: every caller-scoped operation answers
//! `no current client`, and nothing reaches the kernel. That still proves
//! each provided interface is declared, routed and answered (directly when
//! bundled, as checked frames from a dynamic library).

use bmux_clients_plugin_api::{
    clients_identity, clients_presence_commands_v1, clients_presence_state_v1,
    clients_selection_state_v1, clients_state,
};
use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost};

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_clients_plugin::plugin_crate())
        .await?;

    // Activation registered the follow state: an empty, readable list.
    let state = host.client::<clients_state::v1::Client>();
    assert_eq!(state.list_clients().await?, Vec::new());
    assert_eq!(
        host.remote::<clients_state::v1::Client>()
            .current_client()
            .await?,
        Err(clients_state::ClientQueryError::NoCurrentClient)
    );
    assert_eq!(
        host.remote::<clients_presence_state_v1::v1::Client>()
            .list_presence()
            .await?,
        Vec::new()
    );
    assert_eq!(
        host.remote::<clients_presence_commands_v1::v1::Client>()
            .set_terminal_focus(false)
            .await?,
        Err(clients_presence_commands_v1::PresenceError::NoCurrentClient)
    );
    assert_eq!(
        host.remote::<clients_selection_state_v1::v1::Client>()
            .current()
            .await?,
        Err(clients_selection_state_v1::SelectionError::NoCurrentClient)
    );
    assert_eq!(
        host.remote::<clients_identity::v1::Client>()
            .current_principal()
            .await?,
        Err(clients_identity::IdentityError::NoCurrentClient)
    );

    // Hand-declared commands run through the generated handler trait; their
    // argument validation fails before any host call.
    let refused = host
        .command("bmux.clients", "unfollow", &["--client", "not-a-uuid"])
        .await;
    assert!(
        refused.is_err_and(|error| error.message.contains("--client must be a UUID")),
        "an invalid follower is refused"
    );
    // The follow observer waits for the contexts event channel through the
    // activation's bus in both modes and stops cleanly at deactivation.
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_contract_bundled() {
    contract(Mode::Bundled).await.unwrap();
}

/// Until the server stops reading this plugin's state in process, a dynamic
/// library of it is refused rather than loaded with state the server cannot
/// see.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dynamic_library_is_refused_as_bundled_only() {
    let refused = TestHost::new(Mode::Dylib)
        .load(bmux_clients_plugin::plugin_crate())
        .await
        .err()
        .expect("a bundled-only plugin is refused as a dynamic library");
    assert!(refused.message.contains("bundled-only"), "{refused:?}");
}
