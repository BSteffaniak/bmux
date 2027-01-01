//! The sessions plugin's provider contract, run in both packaging modes by
//! `TestHost`: its session records live on the activated plugin, are
//! reached only through its generated providers and the host's extension
//! points, and are forgotten in the host's clear shutdown phase.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::host_points::extension_points::lifecycle_v1 as lifecycle;
use bmux_plugin_sdk::host_points::host_lifecycle_types::ShutdownPhase;
use bmux_plugin_test::{Mode, TestHost};
use bmux_sessions_plugin_api::sessions_commands::{self, KillSessionError};
use bmux_sessions_plugin_api::sessions_events::SessionEvent;
use bmux_sessions_plugin_api::sessions_records_v1::{self, RecordError};
use bmux_sessions_plugin_api::sessions_state::{self, SessionSelector};
use bmux_snapshot_plugin_api::snapshot_changes_v1;
use switchy_uuid::Uuid;

const SESSION: Uuid = Uuid::from_u128(0x5E);
const CLIENT: Uuid = Uuid::from_u128(0xC1);

fn by_name(name: &str) -> SessionSelector {
    SessionSelector {
        id: None,
        name: Some(name.into()),
    }
}

fn domain<T, E: std::fmt::Debug>(result: Result<T, E>) -> author::Result<T> {
    result.map_err(|error| author::Error::failed(format!("{error:?}")))
}

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_sessions_plugin::plugin_crate())
        .await?;
    let records = host.remote::<sessions_records_v1::v1::Client>();
    let state = host.remote::<sessions_state::v1::Client>();
    let commands = host.remote::<sessions_commands::v1::Client>();

    // The pane runtime records a session it started; a second record of
    // the same id is refused.
    domain(
        records
            .record_session(SESSION, Some("alpha".into()))
            .await?,
    )?;
    assert_eq!(
        records.record_session(SESSION, None).await?,
        Err(RecordError::AlreadyExists)
    );
    let listed = host
        .client::<sessions_state::v1::Client>()
        .list_sessions()
        .await?;
    assert_eq!(
        listed.iter().map(|session| session.id).collect::<Vec<_>>(),
        [SESSION]
    );

    // A rename is announced on the plugin's event channel in both modes.
    let mut events = host.subscribe::<SessionEvent>()?;
    let renamed = domain(
        commands
            .rename_session(by_name("alpha"), " beta ".into())
            .await?,
    )?;
    assert_eq!(renamed.id, SESSION);
    let event = switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, events.next())
        .await
        .map_err(|_| author::Error::failed(format!("{mode:?}: no rename event")))?
        .expect("the session event channel stays open")?;
    assert_eq!(
        event,
        SessionEvent::Renamed {
            session_id: SESSION,
            name: "beta".into(),
        }
    );
    let summary = domain(state.get_session(by_name("beta")).await?)?;
    assert_eq!((summary.id, summary.client_count), (SESSION, 0));

    // Membership follows reconciliation, and a client whose connection
    // ends (`bmux.host.connections/v1`) leaves every session.
    host.connect(CLIENT, Uuid::from_u128(0x9)).await?;
    domain(
        commands
            .reconcile_client_membership(CLIENT, None, Some(SESSION))
            .await?,
    )?;
    assert_eq!(
        domain(state.get_session(by_name("beta")).await?)?.client_count,
        1
    );
    host.disconnect(CLIENT).await?;
    assert_eq!(
        domain(state.get_session(by_name("beta")).await?)?.client_count,
        0
    );

    // Name selection resolves locally: an unknown name never reaches the
    // pane runtime.
    assert_eq!(
        commands.kill_session(by_name("missing"), false).await?,
        Err(KillSessionError::NotFound)
    );

    // Forgetting a record removes it once.
    domain(records.forget_session(SESSION).await?)?;
    assert_eq!(
        records.forget_session(SESSION).await?,
        Err(RecordError::NotFound)
    );
    assert!(state.list_sessions().await?.is_empty());

    // The host's clear shutdown phase (`bmux.host.lifecycle/v1`) forgets
    // every session; the other phases keep them.
    domain(records.record_session(SESSION, None).await?)?;
    let steps = host.extensions::<lifecycle::Point>()?.snapshot()?;
    let [step] = steps.as_slice() else {
        panic!("sessions contributes one lifecycle step");
    };
    assert!(!step.data.startup);
    assert_eq!(step.data.shutdown, Some(ShutdownPhase::Clear));
    step.call::<()>(&lifecycle::Request::Shutdown {
        phase: ShutdownPhase::Release,
    })
    .await?;
    assert_eq!(state.list_sessions().await?.len(), 1);
    step.call::<()>(&lifecycle::Request::Shutdown {
        phase: ShutdownPhase::Clear,
    })
    .await?;
    assert!(state.list_sessions().await?.is_empty());
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_contract_bundled() {
    contract(Mode::Bundled).await.unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_contract_dylib() {
    contract(Mode::Dylib).await.unwrap();
}

/// A snapshot plugin from before `snapshot-removals-v1`: it only knows of changes.
struct OlderSnapshots(Arc<AtomicUsize>);

impl snapshot_changes_v1::v1::SnapshotChangesV1 for OlderSnapshots {
    async fn mark_dirty(&self, _cx: &Call) -> author::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

async fn an_older_snapshot_plugin_is_told_of_a_removal(mode: Mode) -> author::Result<()> {
    let told = Arc::new(AtomicUsize::new(0));
    let host = TestHost::new(mode)
        .fake::<dyn snapshot_changes_v1::v1::SnapshotChangesV1, _>(OlderSnapshots(Arc::clone(
            &told,
        )))?
        .load(bmux_sessions_plugin::plugin_crate())
        .await?;
    let records = host.remote::<sessions_records_v1::v1::Client>();
    for (what, expected) in [("the new session", 1), ("the closed one", 2)] {
        if expected == 1 {
            domain(records.record_session(SESSION, None).await?)?;
        } else {
            domain(records.forget_session(SESSION).await?)?;
        }
        bmux_test_support::wait::until_async(
            what,
            || told.load(Ordering::SeqCst) == expected,
            || switchy_async::time::sleep(bmux_test_support::wait::POLL_INTERVAL),
        )
        .await;
    }
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_snapshot_plugin_is_told_of_a_removal_bundled() {
    an_older_snapshot_plugin_is_told_of_a_removal(Mode::Bundled)
        .await
        .unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_snapshot_plugin_is_told_of_a_removal_dylib() {
    an_older_snapshot_plugin_is_told_of_a_removal(Mode::Dylib)
        .await
        .unwrap();
}
