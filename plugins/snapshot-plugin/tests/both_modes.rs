//! The snapshot plugin, run in both packaging modes by `TestHost`: the
//! durable save, the dry run and the restore of a real snapshot file, with
//! another plugin's state captured through the participant point.
//!
//! As in a server, the plugin saves to `<data dir>/runtime/bmux-snapshot-v1.json`,
//! restores that file in its host lifecycle startup step, before any write,
//! and saves the final snapshot in its shutdown step. The workspaces plugin
//! contributes its catalog to the snapshot plugin's participant point; a
//! host restarted on the same data directory restores it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bmux_contexts_plugin_api::contexts_state::{
    self, ContextQueryError, ContextSelector, ContextSummary,
};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_snapshot_plugin::{CombinedSnapshotEnvelope, SNAPSHOT_FILE_NAME, SectionV1};
use bmux_snapshot_plugin_api::snapshot_participant_commands_v1;
use bmux_snapshot_plugin_api::snapshot_participant_state_v1;
use bmux_snapshot_plugin_api::snapshot_participant_types_v1::{
    ParticipantError, ParticipantSnapshot,
};
use bmux_snapshot_plugin_api::snapshot_types::SnapshotError;
use bmux_snapshot_plugin_api::{
    snapshot_changes_v1, snapshot_commands, snapshot_removals_v1, snapshot_state,
};
use bmux_tab_bar_plugin_api::status_items;
use bmux_tab_bar_plugin_api::status_items_list::Severity;
use bmux_workspaces_plugin_api::workspaces_commands;
use bmux_workspaces_plugin_api::workspaces_state::{self, WorkspaceSelector};

const PLUGIN: &str = "bmux.snapshot";
const CATALOG: &str = "bmux.workspaces/catalog";

fn failed(mode: Mode, what: &str) -> author::Error {
    author::Error::failed(format!("{mode:?}: {what}"))
}

/// A host without tabs: the workspaces plugin lists workspaces against it.
struct NoContexts;

impl contexts_state::v1::ContextsState for NoContexts {
    async fn list_contexts(&self, _cx: &Call) -> author::Result<Vec<ContextSummary>> {
        Ok(Vec::new())
    }

    async fn get_context(
        &self,
        _cx: &Call,
        _selector: ContextSelector,
    ) -> author::Result<Result<ContextSummary, ContextQueryError>> {
        Ok(Err(ContextQueryError::NotFound))
    }

    async fn current_context(&self, _cx: &Call) -> author::Result<Option<ContextSummary>> {
        Ok(None)
    }
}

/// A fresh installation data directory, kept across host restarts.
fn data_dir() -> switchy_fs::TempDir {
    std::env::var_os("BMUX_TEST_TMP_ROOT").map_or_else(
        || switchy_fs::tempdir().unwrap(),
        |root| {
            switchy_fs::sync::create_dir_all(&root).unwrap();
            switchy_fs::tempdir_in(root).unwrap()
        },
    )
}

fn snapshot_path(data_dir: &Path) -> PathBuf {
    data_dir.join("runtime").join(SNAPSHOT_FILE_NAME)
}

fn settings(text: &str) -> bmux_toml::Value {
    bmux_toml::from_str(text).unwrap()
}

/// A started host on `data_dir` with the snapshot plugin and the workspaces
/// plugin (a participant): the snapshot plugin restored the saved file in
/// its startup step.
async fn host(mode: Mode, data_dir: &Path) -> author::Result<TestHost> {
    TestHost::in_data_dir(mode, data_dir.to_path_buf())
        .fake::<dyn contexts_state::v1::ContextsState, _>(NoContexts)?
        .settings(PLUGIN, settings("debounce-ms = 50\n"))
        .load(bmux_snapshot_plugin::plugin_crate())
        .await?
        .load(bmux_workspaces_plugin::plugin_crate())
        .await?
        .start()
        .await
}

fn read_envelope(path: &Path) -> CombinedSnapshotEnvelope {
    let envelope: CombinedSnapshotEnvelope =
        serde_json::from_slice(&switchy_fs::sync::read(path).unwrap()).unwrap();
    envelope.validate().unwrap();
    envelope
}

fn section_ids(envelope: &CombinedSnapshotEnvelope) -> Vec<&str> {
    envelope
        .sections
        .iter()
        .map(|section| section.id.as_str())
        .collect()
}

async fn workspace_names(host: &TestHost) -> author::Result<Vec<String>> {
    Ok(host
        .remote::<workspaces_state::v1::Client>()
        .list_workspaces()
        .await?
        .into_iter()
        .map(|workspace| workspace.name)
        .collect())
}

async fn save_and_restore(mode: Mode) -> author::Result<()> {
    let dir = data_dir();
    let path = snapshot_path(dir.path());
    let host = host(mode, dir.path()).await?;
    let state = host.remote::<snapshot_state::v1::Client>();
    let commands = host.remote::<snapshot_commands::v2::Client>();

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

    // Another plugin's state is a section, reached through the point.
    let participants = host.remote::<snapshot_participant_state_v1::v1::Client>();
    assert_eq!(
        participants.participants().await?,
        Ok(vec![CATALOG.to_owned()])
    );
    host.remote::<workspaces_commands::v1::Client>()
        .rename_workspace(
            WorkspaceSelector {
                id: None,
                name: Some(workspace_names(&host).await?[0].clone()),
            },
            "saved".into(),
        )
        .await?
        .map_err(|error| failed(mode, &format!("rename: {error:?}")))?;

    // A save publishes the file atomically, creating its directory.
    let saved = commands
        .save_now()
        .await?
        .map_err(|error| failed(mode, &format!("save: {error:?}")))?;
    assert_eq!(saved.path.as_deref(), Some(path.to_str().unwrap()));
    assert_eq!(section_ids(&read_envelope(&path)), [CATALOG]);
    let status = state.status().await?.map_err(|_| failed(mode, "status"))?;
    assert!(status.snapshot_exists && status.last_write_epoch_ms.is_some());

    // The saved file validates with its participant and restores.
    let dry_run = state
        .restore_dry_run()
        .await?
        .map_err(|_| failed(mode, "dry run"))?;
    assert!(
        dry_run.ok && dry_run.message.starts_with("1 sections, 1 registered"),
        "{mode:?}: {}",
        dry_run.message
    );
    let applied = commands
        .restore_apply()
        .await?
        .map_err(|error| failed(mode, &format!("restore: {error:?}")))?;
    assert_eq!((applied.restored_plugins, applied.failed_plugins), (1, 0));

    // Restoring a participant needs the host's startup admission, which is
    // open only while the startup step restores.
    let refused = host
        .remote::<snapshot_participant_commands_v1::v1::Client>()
        .restore(ParticipantSnapshot {
            participant_id: CATALOG.into(),
            schema_version: 1,
            payload: b"[]".to_vec(),
        })
        .await?;
    assert!(
        matches!(refused, Err(ParticipantError::Unavailable { .. })),
        "{mode:?}: {refused:?}"
    );

    // The shutdown step saves the final snapshot.
    host.shutdown().await?;
    assert_eq!(section_ids(&read_envelope(&path)), [CATALOG]);

    // A host restarted on the same installation restores the catalog
    // before anything writes.
    let host = self::host(mode, dir.path()).await?;
    assert_eq!(workspace_names(&host).await?, ["saved"], "{mode:?}");
    let status = host
        .remote::<snapshot_state::v1::Client>()
        .status()
        .await?
        .map_err(|_| failed(mode, "status"))?;
    assert!(status.last_restore_epoch_ms.is_some() && status.last_restore_error.is_none());

    // A section no participant owns is skipped.
    let foreign = CombinedSnapshotEnvelope::build(vec![SectionV1 {
        id: "test.other".into(),
        version: 3,
        bytes: b"retained".to_vec(),
    }])
    .unwrap();
    switchy_fs::sync::write(&path, serde_json::to_vec(&foreign).unwrap()).unwrap();
    let applied = host
        .remote::<snapshot_commands::v2::Client>()
        .restore_apply()
        .await?
        .map_err(|_| failed(mode, "restore"))?;
    assert_eq!((applied.restored_plugins, applied.failed_plugins), (0, 0));
    host.shutdown().await
}

/// A reported change is saved once it settled for the debounce window, and
/// not before; a change reported meanwhile starts the window again. The window
/// (1 s) runs on the test host's virtual clock. Without a change no timer runs.
async fn debounced_save(mode: Mode) -> author::Result<()> {
    const WINDOW: std::time::Duration = std::time::Duration::from_secs(1);
    const PART: std::time::Duration = std::time::Duration::from_millis(400);
    let dir = data_dir();
    let host = TestHost::in_data_dir(mode, dir.path().to_path_buf())
        .virtual_clock()
        .settings(PLUGIN, settings("debounce-ms = 1000\n"))
        .load(bmux_snapshot_plugin::plugin_crate())
        .await?
        .start()
        .await?;
    let state = host.remote::<snapshot_state::v1::Client>();
    let last_write = || async {
        Ok::<_, author::Error>(
            state
                .status()
                .await?
                .map_err(|_| failed(mode, "status"))?
                .last_write_epoch_ms,
        )
    };
    // The loop waits on the clock.
    let window_runs = || async {
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, host.wait_for_timers(1))
            .await
            .map_err(|_| failed(mode, "the debounce loop never waited"))?
    };
    // Nothing on disk yet: the startup restore found no file.
    let before = last_write().await?;
    assert_eq!(before, None, "{mode:?}");
    let changes = host.remote::<snapshot_changes_v1::v1::Client>();
    let clean = switchy_async::time::timeout(
        std::time::Duration::from_millis(300),
        host.wait_for_timers(1),
    );
    assert!(clean.await.is_err(), "{mode:?}: a timer without a change");

    changes.mark_dirty().await?;
    window_runs().await?;
    host.advance(PART)?;
    changes.mark_dirty().await?;
    // A window after the first report, the second is not yet as old.
    assert_eq!(host.advance_to_next_timer()?, WINDOW - PART, "{mode:?}");
    window_runs().await?;
    assert_eq!(last_write().await?, before, "{mode:?}: saved early");
    // A window after the second report, it is saved.
    assert_eq!(host.advance_to_next_timer()?, PART, "{mode:?}");
    let saved = async {
        while last_write().await?.is_none() {
            switchy_async::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        Ok::<_, author::Error>(())
    };
    switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, saved)
        .await
        .map_err(|_| failed(mode, "never saved"))??;

    // Something closed waits for a moment only, also behind a change that waits already.
    changes.mark_dirty().await?;
    window_runs().await?;
    host.remote::<snapshot_removals_v1::v1::Client>()
        .mark_removed()
        .await?;
    let before = last_write().await?;
    // The time of a save is in milliseconds of the real clock.
    switchy_async::time::sleep(std::time::Duration::from_millis(5)).await;
    host.advance(std::time::Duration::from_millis(50))?;
    let saved = async {
        while last_write().await? == before {
            switchy_async::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        Ok::<_, author::Error>(())
    };
    switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, saved)
        .await
        .map_err(|_| failed(mode, "a removal waits as long as a change"))??;
    host.shutdown().await
}

async fn unreadable_snapshot_is_never_replaced(mode: Mode) -> author::Result<()> {
    let dir = data_dir();
    let path = snapshot_path(dir.path());
    switchy_fs::sync::create_dir_all(path.parent().unwrap()).unwrap();
    switchy_fs::sync::write(&path, b"not a snapshot").unwrap();
    let host = host(mode, dir.path()).await?;
    let state = host.remote::<snapshot_state::v1::Client>();
    let commands = host.remote::<snapshot_commands::v2::Client>();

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
    assert_eq!(switchy_fs::sync::read(&path).unwrap(), b"not a snapshot");
    Ok(())
}

async fn disabled_snapshot_persists_nothing(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .settings(PLUGIN, settings("enabled = false\n"))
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
        .remote::<snapshot_commands::v2::Client>()
        .save_now()
        .await?
        .map_err(|_| failed(mode, "save"))?;
    assert!(saved.path.is_none(), "{mode:?}: nothing is persisted");
    assert!(matches!(
        state.restore_dry_run().await?,
        Err(SnapshotError::Failed { .. })
    ));
    let data_dir = host.data_dir().to_path_buf();
    host.shutdown().await?;
    assert!(!snapshot_path(&data_dir).exists());
    Ok(())
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_save_and_restore_in_both_modes() {
    both_modes(save_and_restore).await.unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reported_change_is_saved_after_the_debounce_window_in_both_modes() {
    both_modes(debounced_save).await.unwrap();
}

/// Whoever stops the server is told that what changed is not saved, when the
/// saved file could not be kept.
#[cfg(unix)]
async fn a_stop_that_loses_changes_fails(mode: Mode) -> author::Result<()> {
    let dir = data_dir();
    let path = snapshot_path(dir.path());
    let runtime = path.parent().unwrap();
    switchy_fs::sync::create_dir_all(runtime).unwrap();
    let unreadable = CombinedSnapshotEnvelope::build(vec![SectionV1 {
        id: "bmux.workspaces/catalog".into(),
        version: 1,
        bytes: b"bad".to_vec(),
    }])
    .unwrap();
    switchy_fs::sync::write(&path, serde_json::to_vec(&unreadable).unwrap()).unwrap();
    let rights = |mode| {
        switchy_fs::sync::set_permissions(runtime, switchy_fs::Permissions::from_mode(mode))
            .unwrap();
    };
    rights(0o500);
    let stopped = match host(mode, dir.path()).await {
        Ok(host) => host.shutdown().await,
        Err(error) => Err(error),
    };
    rights(0o700);
    let error = stopped.expect_err("a stop that loses changes").to_string();
    assert!(error.contains("are not saved"), "{mode:?}: {error}");
    Ok(())
}

#[cfg(unix)]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_that_loses_changes_fails_in_both_modes() {
    both_modes(a_stop_that_loses_changes_fails).await.unwrap();
}

/// Whether the status item was there, after each time it was set or cleared.
#[derive(Clone, Default)]
struct Shown(Arc<Mutex<Vec<bool>>>);

impl status_items::v1::StatusItems for Shown {
    async fn set_status_item(
        &self,
        _cx: &Call,
        _id: String,
        _text: String,
        _severity: Severity,
        _priority: i32,
        _tooltip: Option<String>,
    ) -> author::Result<Result<(), status_items::StatusItemError>> {
        self.0.lock().unwrap().push(true);
        Ok(Ok(()))
    }

    async fn clear_status_item(&self, _cx: &Call, _id: String) -> author::Result<bool> {
        self.0.lock().unwrap().push(false);
        Ok(true)
    }

    async fn clear_status_items(&self, _cx: &Call) -> author::Result<u32> {
        Ok(0)
    }
}

/// While nothing is saved, the status bar says so.
async fn the_status_bar_says_that_nothing_is_saved(mode: Mode) -> author::Result<()> {
    let dir = data_dir();
    let path = snapshot_path(dir.path());
    switchy_fs::sync::create_dir_all(path.parent().unwrap()).unwrap();
    switchy_fs::sync::write(&path, b"not a snapshot").unwrap();
    let shown = Shown::default();
    let host = TestHost::in_data_dir(mode, dir.path().to_path_buf())
        .fake::<dyn status_items::v1::StatusItems, _>(shown.clone())?
        .load(bmux_snapshot_plugin::plugin_crate())
        .await?
        .start()
        .await?;
    let shows = async |wanted: &[bool]| {
        let started = std::time::Instant::now();
        while *shown.0.lock().unwrap() != wanted {
            if started.elapsed() > bmux_test_support::wait::HANG_GUARD {
                return Err(failed(mode, "the status bar shows something else"));
            }
            switchy_async::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        Ok(())
    };
    shows(&[true]).await?;
    switchy_fs::sync::rename(&path, dir.path().join("moved")).unwrap();
    host.remote::<snapshot_commands::v2::Client>()
        .save_now()
        .await?
        .map_err(|_| failed(mode, "save"))?;
    shows(&[true, false]).await?;
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_bar_says_that_nothing_is_saved_in_both_modes() {
    both_modes(the_status_bar_says_that_nothing_is_saved)
        .await
        .unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_snapshot_is_never_replaced_in_both_modes() {
    both_modes(unreadable_snapshot_is_never_replaced)
        .await
        .unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_snapshot_persists_nothing_in_both_modes() {
    both_modes(disabled_snapshot_persists_nothing)
        .await
        .unwrap();
}
