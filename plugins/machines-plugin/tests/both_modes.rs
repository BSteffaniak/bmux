//! The machines plugin with a real provider plugin, in both packaging modes by
//! `TestHost`: `machine-commands` reaches the provider that contributes to the
//! `provider` point, and its answers and errors come back typed.
use bmux_machines_plugin_api::machine_types::MachineError;
use bmux_machines_plugin_api::{machine_commands, provider_commands};
use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};

async fn providers_answer(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_machines_plugin::plugin_crate())
        .await?
        .load(bmux_boat_plugin::plugin_crate())
        .await?;
    let machines = host.remote::<machine_commands::v1::Client>();

    let providers = machines.providers().await?;
    assert_eq!(providers.len(), 1, "{mode:?}: {providers:?}");
    assert_eq!(
        (&*providers[0].id, &*providers[0].name),
        ("boat", "boat.dev")
    );

    let more = host.remote::<provider_commands::v1::Client>();
    let statuses = more.statuses().await?;
    assert_eq!(statuses.len(), 1, "{mode:?}: {statuses:?}");
    assert!(!statuses[0].existing, "{mode:?}");
    let added = more
        .add("boat".into(), "desk".into(), "me@desk".into())
        .await?;
    assert!(
        matches!(added, Err(MachineError::Unsupported { .. })),
        "{mode:?}: {added:?}"
    );

    // Neither identifier is one the boat command could be asked about.
    let none = "nothing".to_owned();
    assert_eq!(
        machines.get("boat".into(), none.clone()).await?,
        Err(MachineError::NotFound)
    );
    assert_eq!(machines.delete("boat".into(), none.clone()).await?, Ok(()));

    let unknown = machines.reach("elsewhere".into(), none, false).await?;
    assert!(
        matches!(&unknown, Err(MachineError::Failed { reason }) if reason.contains("elsewhere")),
        "{mode:?}: {unknown:?}"
    );
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn providers_answer_in_both_modes() {
    both_modes(providers_answer).await.unwrap();
}
