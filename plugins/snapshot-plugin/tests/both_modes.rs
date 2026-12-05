//! The snapshot plugin's generated providers, run in both packaging modes by
//! `TestHost`: the durable save, the dry run and the restore of a real
//! snapshot file.
//!
//! The test host binds no host state registry, so the plugin's settings name
//! the snapshot file. As in a server, the plugin restores that file in its
//! host lifecycle startup step, before any write, and saves the final
//! snapshot in its shutdown step. Its participants are the ones its activation's
//! registry holds, none here, so a section no participant owns is skipped.

use std::path::{Path, PathBuf};

use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_snapshot_plugin::{CombinedSnapshotEnvelope, SectionV1};
use bmux_snapshot_plugin_api::snapshot_participant_commands_v1;
use bmux_snapshot_plugin_api::snapshot_participant_state_v1;
use bmux_snapshot_plugin_api::snapshot_participant_types_v1::{
    ParticipantError, ParticipantSnapshot,
};
use bmux_snapshot_plugin_api::snapshot_types::SnapshotError;
use bmux_snapshot_plugin_api::{snapshot_changes_v1, snapshot_commands, snapshot_state};

const PLUGIN: &str = "bmux.snapshot";

fn failed(mode: Mode, what: &str) -> author::Error {
    author::Error::failed(format!("{mode:?}: {what}"))
}

/// A fresh directory for one host's snapshot file, outside the host's own
/// data directory so the file outlives the host.
fn snapshot_dir() -> switchy_fs::standard::temp_dir::TempDir {
    std::env::var_os("BMUX_TEST_TMP_ROOT").map_or_else(
        || switchy_fs::standard::temp_dir::tempdir().unwrap(),
        |root| {
            std::fs::create_dir_all(&root).unwrap();
            switchy_fs::standard::temp_dir::tempdir_in(root).unwrap()
        },
    )
}

fn settings(path: &Path) -> bmux_toml::Value {
    bmux_toml::from_str(&format!(
        "snapshot-path = {:?}\ndebounce-ms = 50\n",
        path.display().to_string()
    ))
    .unwrap()
}

/// A started host: the plugin restored `path` in its startup step.
async fn host(mode: Mode, path: &Path) -> author::Result<TestHost> {
    TestHost::new(mode)
        .settings(PLUGIN, settings(path))
        .load(bmux_snapshot_plugin::plugin_crate())
        .await?
        .start()
        .await
}

fn read_envelope(path: &Path) -> CombinedSnapshotEnvelope {
    let envelope: CombinedSnapshotEnvelope =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    envelope.validate().unwrap();
    envelope
}

async fn save_and_restore(mode: Mode) -> author::Result<()> {
    let dir = snapshot_dir();
    let path: PathBuf = dir.path().join("runtime").join("bmux-snapshot-v1.json");
    let host = host(mode, &path).await?;
    let state = host.remote::<snapshot_state::v1::Client>();
    let commands = host.remote::<snapshot_commands::v1::Client>();

    // Nothing on disk yet: the startup restore found no file and opened writes.
    let status = state.status().await?.map_err(|_| failed(mode, "status"))?;
    assert!(
        status.enabled && !status.snapshot_exists,
        "{mode:?}: {status:?}"
    );
    assert_eq!(status.path.as_deref(), Some(path.to_str().unwrap()));
    assert!(status.last_write_epoch_ms.is_none() && status.last_restore_error.is_none());
    let dry_run = state
        .restore_dry_run()
        .await?
        .map_err(|_| failed(mode, "dry run"))?;
    assert!(!dry_run.ok, "{mode:?}: no snapshot file to validate");

    // A save publishes the file atomically, creating its directory.
    let saved = commands
        .save_now()
        .await?
        .map_err(|error| failed(mode, &format!("save: {error:?}")))?;
    assert_eq!(saved.path.as_deref(), Some(path.to_str().unwrap()));
    assert!(read_envelope(&path).sections.is_empty());
    let status = state.status().await?.map_err(|_| failed(mode, "status"))?;
    assert!(status.snapshot_exists && status.last_write_epoch_ms.is_some());

    // The saved file reads back and restores.
    let dry_run = state
        .restore_dry_run()
        .await?
        .map_err(|_| failed(mode, "dry run"))?;
    assert!(dry_run.ok, "{mode:?}: {}", dry_run.message);
    assert!(
        dry_run.message.starts_with("0 sections"),
        "{}",
        dry_run.message
    );
    let applied = commands
        .restore_apply()
        .await?
        .map_err(|error| failed(mode, &format!("restore: {error:?}")))?;
    assert_eq!((applied.restored_plugins, applied.failed_plugins), (0, 0));
    let status = state.status().await?.map_err(|_| failed(mode, "status"))?;
    assert!(status.last_restore_epoch_ms.is_some() && status.last_restore_error.is_none());

    // A reported change is saved once it settles for the debounce window.
    let before = state
        .status()
        .await?
        .map_err(|_| failed(mode, "status"))?
        .last_write_epoch_ms;
    switchy_async::time::sleep(std::time::Duration::from_millis(5)).await;
    host.remote::<snapshot_changes_v1::v1::Client>()
        .mark_dirty()
        .await?;
    let mut saved_again = false;
    for _ in 0..200 {
        let status = state.status().await?.map_err(|_| failed(mode, "status"))?;
        if status.last_write_epoch_ms > before {
            saved_again = true;
            break;
        }
        switchy_async::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        saved_again,
        "{mode:?}: the debounce saved the reported change"
    );

    // Participants come from the activation's registry; restoring one needs
    // the host's startup admission, which a self-hosted instance never opens.
    let participants = host.remote::<snapshot_participant_state_v1::v1::Client>();
    assert_eq!(participants.participants().await?, Ok(Vec::new()));
    let refused = host
        .remote::<snapshot_participant_commands_v1::v1::Client>()
        .restore(ParticipantSnapshot {
            participant_id: "test.owner".into(),
            schema_version: 1,
            payload: vec![1],
        })
        .await?;
    assert!(
        matches!(refused, Err(ParticipantError::Unavailable { .. })),
        "{mode:?}: {refused:?}"
    );

    // A file another writer left, with a section no participant here owns.
    let foreign = CombinedSnapshotEnvelope::build(vec![SectionV1 {
        id: "test.other".into(),
        version: 3,
        bytes: b"retained".to_vec(),
    }])
    .unwrap();
    std::fs::write(&path, serde_json::to_vec(&foreign).unwrap()).unwrap();
    let dry_run = state
        .restore_dry_run()
        .await?
        .map_err(|_| failed(mode, "dry run"))?;
    assert!(
        dry_run.ok && dry_run.message.contains("[test.other]"),
        "{mode:?}: {}",
        dry_run.message
    );
    let applied = commands
        .restore_apply()
        .await?
        .map_err(|_| failed(mode, "restore"))?;
    assert_eq!((applied.restored_plugins, applied.failed_plugins), (0, 0));

    // The shutdown step saves the final snapshot of what this host owns.
    host.shutdown().await?;
    assert!(read_envelope(&path).sections.is_empty());
    let closed = std::fs::read(&path).unwrap();

    // A restarted host restores that file before it writes again.
    let host = self::host(mode, &path).await?;
    let state = host.remote::<snapshot_state::v1::Client>();
    let status = state.status().await?.map_err(|_| failed(mode, "status"))?;
    assert!(status.snapshot_exists && status.last_restore_epoch_ms.is_some());
    assert_eq!(std::fs::read(&path).unwrap(), closed);
    host.shutdown().await
}

async fn unreadable_snapshot_is_never_replaced(mode: Mode) -> author::Result<()> {
    let dir = snapshot_dir();
    let path = dir.path().join("bmux-snapshot-v1.json");
    std::fs::write(&path, b"not a snapshot").unwrap();
    let host = host(mode, &path).await?;
    let state = host.remote::<snapshot_state::v1::Client>();
    let commands = host.remote::<snapshot_commands::v1::Client>();

    // The startup restore failed: writes stay blocked to keep the source file.
    let status = state.status().await?.map_err(|_| failed(mode, "status"))?;
    assert!(status.last_restore_error.is_some(), "{mode:?}: {status:?}");
    assert!(
        matches!(
            state.restore_dry_run().await?,
            Err(SnapshotError::Failed { .. })
        ),
        "{mode:?}: an unreadable file does not validate"
    );
    assert!(
        matches!(
            commands.save_now().await?,
            Err(SnapshotError::Failed { ref code, .. }) if code == "save_failed"
        ),
        "{mode:?}: a save may not replace an unread snapshot"
    );
    host.shutdown().await?;
    assert_eq!(std::fs::read(&path).unwrap(), b"not a snapshot");
    Ok(())
}

async fn persists_nothing_without_a_snapshot_path(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_snapshot_plugin::plugin_crate())
        .await?
        .start()
        .await?;
    let state = host.remote::<snapshot_state::v1::Client>();
    let status = state.status().await?.map_err(|_| failed(mode, "status"))?;
    assert!(
        !status.enabled && status.path.is_none(),
        "{mode:?}: {status:?}"
    );
    let saved = host
        .remote::<snapshot_commands::v1::Client>()
        .save_now()
        .await?
        .map_err(|_| failed(mode, "save"))?;
    assert!(saved.path.is_none(), "{mode:?}: nothing is persisted");
    assert!(matches!(
        state.restore_dry_run().await?,
        Err(SnapshotError::Failed { .. })
    ));
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_save_and_restore_in_both_modes() {
    both_modes(save_and_restore).await.unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_snapshot_is_never_replaced_in_both_modes() {
    both_modes(unreadable_snapshot_is_never_replaced)
        .await
        .unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_without_a_path_persists_nothing_in_both_modes() {
    both_modes(persists_nothing_without_a_snapshot_path)
        .await
        .unwrap();
}
