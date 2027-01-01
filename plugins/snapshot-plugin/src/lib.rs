//! bmux snapshot orchestration plugin.
//!
//! Saves the state of every participant contributed to this plugin's own
//! participant extension point (`bmux.snapshot.participant/v1`) into one
//! combined envelope under the host's data directory, debounces the change
//! reports participants send (`snapshot-changes-v1`), restores the saved
//! file in its host lifecycle startup step and saves the final snapshot in
//! its persist-phase shutdown step. All of it works the same whether the
//! plugin, or any participant, is bundled or a dynamic library.
//!
//! Settings (`[plugins.settings."bmux.snapshot"]`): `enabled` (default
//! true) and `debounce-ms` (default 1000). A managed server names its exact
//! target with `BMUX_MANAGED_TARGET_ID` and `BMUX_MANAGED_TARGET_IDENTITY`;
//! its layouts are kept in a shared catalog beside the snapshot file.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_snapshot_plugin_api::export_schema,
            crate_path: ::bmux_snapshot_plugin_api,
        },
        imports: {
            host: {
                schema: ::bmux_plugin_sdk::export_host_schema,
                crate_path: ::bmux_plugin_sdk::host_points,
            },
        },
    }
}

mod cli;
mod managed_catalog;
mod notice;
mod orchestrator;
mod participant;

pub use bmux_snapshot_plugin_api::envelope::{CombinedSnapshotEnvelope, SectionV1};
pub use orchestrator::BmuxSnapshotOrchestrator;

use bmux_plugin_sdk::ComponentRole;
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::host_points::extension_points::lifecycle_v1 as lifecycle;
use bmux_plugin_sdk::host_points::host_events_commands;
use bmux_plugin_sdk::host_points::host_lifecycle_types::ShutdownPhase;
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::rt;
use bmux_snapshot_plugin_api::envelope::SectionV1 as Section;
use bmux_snapshot_plugin_api::snapshot_participant_types_v1::{
    ParticipantError, ParticipantSnapshot,
};
use bmux_snapshot_plugin_api::snapshot_types;
use bmux_snapshot_runtime::SnapshotOrchestratorError;
use declaration::provides::{
    snapshot_adopt_v1, snapshot_changes_v1, snapshot_commands, snapshot_participant_commands_v1,
    snapshot_participant_state_v1, snapshot_removals_v1, snapshot_state,
};
use switchy_log::{debug, warn};
use switchy_thread::sync::Arc;

/// The combined snapshot's file (`bmux-snapshot-v1.json`), under the host
/// data directory's `runtime`.
pub use bmux_snapshot_plugin_api::SNAPSHOT_FILE_NAME;
/// Default debounce window between a change report and its save.
const DEFAULT_DEBOUNCE_MS: u64 = 1_000;
/// The time between a failed save and the next try, which doubles with every
/// further failure up to [`LONGEST_SAVE_RETRY_PAUSE`].
const SAVE_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);
const LONGEST_SAVE_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a restore goes on once whoever asked for it left.
const RESTORE_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
/// Most participants one snapshot serves through its participant services.
const MAX_PARTICIPANTS: usize = 256;

/// A participant restore or quiesce window: open only while a host
/// lifecycle step restores or finalizes.
type Admission = switchy_async::sync::RwLock<bool>;

pub struct SnapshotPlugin {
    orchestrator: switchy_thread::sync::RwLock<Option<Arc<BmuxSnapshotOrchestrator>>>,
    /// Participant restores are admitted only during the startup step.
    restore_admitted: Admission,
    /// Participant quiesce is admitted only during the shutdown step.
    quiesce_admitted: Admission,
    client_preflight: Option<fn() -> std::result::Result<(), PluginCommandError>>,
    /// Shows whoever attaches next what the startup step could not restore.
    notice: switchy_thread::sync::RwLock<Option<notice::Notice>>,
}

impl Default for SnapshotPlugin {
    fn default() -> Self {
        Self {
            orchestrator: switchy_thread::sync::RwLock::new(None),
            restore_admitted: Admission::new(false),
            quiesce_admitted: Admission::new(false),
            client_preflight: None,
            notice: switchy_thread::sync::RwLock::new(None),
        }
    }
}

fn slot_mut<T>(
    slot: &switchy_thread::sync::RwLock<T>,
) -> std::result::Result<
    switchy_thread::sync::RwLockWriteGuard<'_, T>,
    bmux_plugin_sdk::PluginCommandError,
> {
    slot.write()
        .map_err(|_| bmux_plugin_sdk::PluginCommandError::failed("plugin state lock poisoned"))
}

/// The plugin's settings.
#[derive(Debug, serde::Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct Settings {
    /// Save and restore at all.
    enabled: bool,
    /// Debounce window between a change report and its save.
    debounce_ms: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            debounce_ms: DEFAULT_DEBOUNCE_MS,
        }
    }
}

impl Settings {
    fn load(settings: Option<&bmux_toml::Value>) -> author::Result<Self> {
        settings
            .cloned()
            .map(bmux_toml::from_value)
            .transpose()
            .map_err(|error| {
                author::Error::invalid_arguments(format!("invalid bmux.snapshot settings: {error}"))
            })
            .map(Option::unwrap_or_default)
    }
}

/// The exact managed target and public identity this server runs as, when
/// it is managed: both or neither must be set, and nonempty.
fn managed_target() -> author::Result<Option<(String, String)>> {
    // As the system has it: a value that is not UTF-8 is refused, not taken for a missing one.
    let read = |name| switchy_env::var_os(name).map(std::ffi::OsString::into_string);
    match (
        read("BMUX_MANAGED_TARGET_ID"),
        read("BMUX_MANAGED_TARGET_IDENTITY"),
    ) {
        (None, None) => Ok(None),
        (Some(Ok(target)), Some(Ok(identity))) if !target.is_empty() && !identity.is_empty() => {
            Ok(Some((target, identity)))
        }
        _ => Err(author::Error::failed(
            "snapshot managed target and public identity must both be present, nonempty and UTF-8",
        )),
    }
}

impl SnapshotPlugin {
    fn orchestrator(&self) -> Option<Arc<BmuxSnapshotOrchestrator>> {
        self.orchestrator
            .read()
            .ok()
            .and_then(|orchestrator| orchestrator.clone())
    }

    fn require_orchestrator(
        &self,
    ) -> Result<Arc<BmuxSnapshotOrchestrator>, snapshot_types::SnapshotError> {
        self.orchestrator()
            .ok_or_else(|| snapshot_types::SnapshotError::NotRegistered {
                message: "snapshot orchestrator not registered".into(),
            })
    }

    /// The participant `id`, for the participant services.
    async fn participant(&self, id: &str) -> Result<participant::Participant, ParticipantError> {
        if id.is_empty() || id.len() > 256 {
            return Err(invalid("invalid participant identity"));
        }
        let orchestrator = self
            .orchestrator()
            .ok_or_else(|| unavailable("participant registry not registered"))?;
        orchestrator
            .participants()
            .await
            .map_err(|error| unavailable(&error.to_string()))?
            .into_iter()
            .find(|participant| participant.id == id)
            .ok_or_else(|| unavailable("participant not registered"))
    }
}

fn unavailable(message: &str) -> ParticipantError {
    ParticipantError::Unavailable {
        message: message.into(),
    }
}

fn invalid(message: &str) -> ParticipantError {
    ParticipantError::Invalid {
        message: message.into(),
    }
}

#[allow(clippy::needless_pass_by_value)] // Used as `map_err(failed)` on owned errors.
fn failed(message: String) -> ParticipantError {
    ParticipantError::Failed { message }
}

fn section(snapshot: ParticipantSnapshot) -> Result<Section, ParticipantError> {
    if snapshot.payload.len() > 16 * 1024 * 1024 {
        return Err(invalid("snapshot payload capacity exceeded"));
    }
    Ok(Section {
        id: snapshot.participant_id,
        version: snapshot.schema_version,
        bytes: snapshot.payload,
    })
}

impl Plugin for SnapshotPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn snapshot_state::v1::SnapshotState>()
            .provide::<dyn snapshot_commands::v2::SnapshotCommands>()
            .provide::<dyn snapshot_adopt_v1::v1::SnapshotAdoptV1>()
            .provide::<dyn snapshot_participant_state_v1::v1::SnapshotParticipantStateV1>()
            .provide::<dyn snapshot_participant_commands_v1::v1::SnapshotParticipantCommandsV1>()
            .provide::<dyn snapshot_changes_v1::v1::SnapshotChangesV1>()
            .provide::<dyn snapshot_removals_v1::v1::SnapshotRemovalsV1>()
            .commands::<dyn declaration::Commands>()
            // The host restores before it reports ready and saves the final
            // snapshot before releasing resources, in either packaging mode.
            .extend::<lifecycle::Point>();
    }

    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        if self.client_preflight.is_some() {
            return Ok(());
        }
        // Only a backend instance serves snapshots; an instance made to run
        // one CLI command only runs it.
        let scope = &cx.lifecycle().scope;
        if scope.role != ComponentRole::Backend || scope.cli_command.is_some() {
            return Ok(());
        }
        if self.orchestrator().is_some() {
            return Err(author::Error::unavailable(
                "snapshot runtime already activated",
            ));
        }
        let settings = Settings::load(cx.settings())?;
        let managed = managed_target()?;
        let data_dir = cx.native().connection.data_dir.clone();
        // This plugin's own participant point, in either packaging mode.
        let contributions = bmux_plugin::owned_extensions::take(cx.capabilities());
        let orchestrator = author::blocking("snapshot-activate", move || {
            build_orchestrator(&settings, &data_dir, managed, contributions).map(Arc::new)
        })
        .await??;
        *slot_mut(&self.orchestrator)? = Some(Arc::clone(&orchestrator));
        start_debounce(&orchestrator)?;
        *slot_mut(&self.notice)? = notice::Notice::spawn(cx)?;
        notice::show_unsaved(cx, orchestrator.not_saved())?;
        Ok(())
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        // The final snapshot was saved by the host's shutdown step;
        // deactivation does not discard retained snapshot/recovery authority.
        if let Some(orchestrator) = self.orchestrator() {
            orchestrator
                .stop_debounce()
                .await
                .map_err(author::Error::failed)?;
        }
        Ok(())
    }
}

/// Have the plugins that keep what a restore may have changed read it again. No
/// event tells of each restored thing; that this is told fails no restore.
async fn tell_others(host: Option<PluginHostServices>) {
    let Some(host) = host else {
        return;
    };
    let told = host_events_commands::v1::Client::remote(host)
        .state_replaced()
        .await;
    if let Err(error) = told {
        warn!(%error, "other plugins do not hear that state was restored");
    }
}

/// Hold `admission` open while `work` runs: the participant restore (or
/// quiesce) window of a host lifecycle step.
async fn admitted<T>(admission: &Admission, work: impl std::future::Future<Output = T>) -> T {
    *admission.write().await = true;
    let result = work.await;
    // Closing takes the write lock: it drains participant calls admitted in
    // the window before the step reports done.
    *admission.write().await = false;
    result
}

impl lifecycle::Behavior for SnapshotPlugin {
    /// Restore the saved snapshot before the host reports ready; the host
    /// runs whatever comes of it. What could not be restored is kept (see
    /// [`BmuxSnapshotOrchestrator::restore_if_present`]) and shown to whoever
    /// attaches first.
    async fn startup(&self, _cx: &Call) -> author::Result<()> {
        let Some(orchestrator) = self.orchestrator() else {
            return Ok(());
        };
        let restored = admitted(&self.restore_admitted, orchestrator.restore_if_present()).await;
        match restored {
            Ok(Some(summary)) => switchy_log::info!(
                "bmux snapshot restored: {} plugins ok, {} failed",
                summary.restored_plugins,
                summary.failed_plugins
            ),
            Ok(None) => {}
            Err(error) => {
                let saving = orchestrator.writes_allowed().unwrap_or(false);
                warn!(saving, "bmux snapshot restore: {error}");
                if let Some(notice) = slot_mut(&self.notice)?.take() {
                    notice.show(saving, &error);
                }
            }
        }
        Ok(())
    }

    /// Save the final snapshot and seal writes, in the persist phase.
    async fn shutdown(&self, _cx: &Call, phase: ShutdownPhase) -> author::Result<()> {
        let Some(orchestrator) = self.orchestrator() else {
            return Ok(());
        };
        if phase != ShutdownPhase::Persist {
            return Ok(());
        }
        orchestrator
            .stop_debounce()
            .await
            .map_err(author::Error::failed)?;
        let finalized = admitted(&self.quiesce_admitted, orchestrator.finalize()).await;
        match finalized {
            Ok(_) => Ok(()),
            // The start failed before there was anything to save.
            Err(error) if !orchestrator.restore_started() => {
                warn!(%error, "no final snapshot");
                Ok(())
            }
            // The host tells whoever stopped it.
            Err(error) => Err(author::Error::failed(format!(
                "changes since the last save are not saved: {error}"
            ))),
        }
    }
}

/// Build the orchestrator: it persists to `<data_dir>/runtime` (into the
/// managed catalog there for a managed target) unless disabled.
fn build_orchestrator(
    settings: &Settings,
    data_dir: &str,
    managed_target: Option<(String, String)>,
    contributions: Option<bmux_plugin::owned_extensions::OwnedExtensions>,
) -> std::result::Result<BmuxSnapshotOrchestrator, PluginCommandError> {
    let path = (settings.enabled && !data_dir.is_empty())
        .then(|| switchy_fs::join(switchy_fs::join(data_dir, "runtime"), SNAPSHOT_FILE_NAME));
    let managed_catalog = match (&path, managed_target) {
        (Some(path), Some((target, identity))) => Some(
            managed_catalog::ManagedCatalog::new(path, target, &identity)
                .map_err(|error| PluginCommandError::failed(error.to_string()))?,
        ),
        _ => None,
    };
    if let Some(catalog) = &managed_catalog {
        let discovery = catalog
            .discovery()
            .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        switchy_log::warn!(%discovery, "managed snapshot layout ownership and discovery");
    }
    let debounce_ms = path.as_ref().map(|_| {
        if settings.debounce_ms == 0 {
            DEFAULT_DEBOUNCE_MS
        } else {
            settings.debounce_ms
        }
    });
    Ok(BmuxSnapshotOrchestrator::new(path)
        .with_debounce_ms(debounce_ms)
        .with_managed_catalog(managed_catalog)
        .with_contributions(contributions))
}

fn error_response(code: &str, err: &SnapshotOrchestratorError) -> snapshot_types::SnapshotError {
    snapshot_types::SnapshotError::Failed {
        code: code.to_string(),
        message: err.to_string(),
    }
}

impl snapshot_state::v1::SnapshotState for SnapshotPlugin {
    async fn status(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<snapshot_types::SnapshotStatusPayload, snapshot_types::SnapshotError>>
    {
        let orchestrator = match self.require_orchestrator() {
            Ok(orchestrator) => orchestrator,
            Err(error) => return Ok(Err(error)),
        };
        let report = author::blocking("snapshot-status", move || orchestrator.status()).await?;
        Ok(Ok(snapshot_types::SnapshotStatusPayload {
            enabled: report.enabled,
            path: report.path,
            snapshot_exists: report.snapshot_exists,
            last_write_epoch_ms: report.last_write_epoch_ms,
            last_restore_epoch_ms: report.last_restore_epoch_ms,
            last_restore_error: report.last_restore_error,
        }))
    }

    async fn restore_dry_run(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<snapshot_types::SnapshotDryRunResult, snapshot_types::SnapshotError>>
    {
        let orchestrator = match self.require_orchestrator() {
            Ok(orchestrator) => orchestrator,
            Err(error) => return Ok(Err(error)),
        };
        let report = orchestrator.dry_run().await;
        Ok(report
            .map(|report| snapshot_types::SnapshotDryRunResult {
                ok: report.ok,
                message: report.message,
            })
            .map_err(|err| error_response("dry_run_failed", &err)))
    }
}

impl snapshot_commands::v2::SnapshotCommands for SnapshotPlugin {
    async fn save_now(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<snapshot_types::SnapshotSaveResult, snapshot_types::SnapshotError>>
    {
        let orchestrator = match self.require_orchestrator() {
            Ok(orchestrator) => orchestrator,
            Err(error) => return Ok(Err(error)),
        };
        let saved = orchestrator.save_now().await;
        Ok(saved
            .map(|path| snapshot_types::SnapshotSaveResult {
                path: path.map(|p| p.display().to_string()),
            })
            .map_err(|err| error_response("save_failed", &err)))
    }

    async fn restore_apply(
        &self,
        cx: &Call,
    ) -> author::Result<Result<snapshot_types::SnapshotApplySummary, snapshot_types::SnapshotError>>
    {
        Ok(self.apply_live(cx, None).await)
    }
}

impl snapshot_adopt_v1::v1::SnapshotAdoptV1 for SnapshotPlugin {
    async fn adopt(
        &self,
        cx: &Call,
        target: String,
    ) -> author::Result<Result<snapshot_types::SnapshotApplySummary, snapshot_types::SnapshotError>>
    {
        Ok(self.apply_live(cx, Some(target)).await)
    }
}

impl SnapshotPlugin {
    /// Add what this server saved, or another `target`, and is missing.
    async fn apply_live(
        &self,
        cx: &Call,
        target: Option<String>,
    ) -> Result<snapshot_types::SnapshotApplySummary, snapshot_types::SnapshotError> {
        let orchestrator = self.require_orchestrator()?;
        let restored = orchestrator
            .restore_to_the_end(RESTORE_LIMIT, target, tell_others(cx.host().cloned()))
            .await
            .map_err(|err| error_response("restore_failed", &err))?;
        let (brought_back, left) = restored
            .changes
            .map(|changes| (changes.brought_back, changes.left))
            .unzip();
        Ok(snapshot_types::SnapshotApplySummary {
            restored_plugins: restored.summary.restored_plugins as u64,
            failed_plugins: restored.summary.failed_plugins as u64,
            brought_back,
            left,
        })
    }
}

impl snapshot_changes_v1::v1::SnapshotChangesV1 for SnapshotPlugin {
    /// A participant's saved state changed: save once the debounce window
    /// passes. Without a persisting orchestrator there is nothing to save.
    fn mark_dirty(
        &self,
        _cx: &Call,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        if let Some(orchestrator) = self.orchestrator() {
            orchestrator.dirty_flag().mark_dirty();
        }
        std::future::ready(Ok(()))
    }
}

impl snapshot_removals_v1::v1::SnapshotRemovalsV1 for SnapshotPlugin {
    /// Something saved was removed: save it in a moment.
    fn mark_removed(
        &self,
        _cx: &Call,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        if let Some(orchestrator) = self.orchestrator() {
            orchestrator.dirty_flag().mark_removed();
        }
        std::future::ready(Ok(()))
    }
}

impl snapshot_participant_state_v1::v1::SnapshotParticipantStateV1 for SnapshotPlugin {
    async fn participants(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<Vec<String>, ParticipantError>> {
        let Some(orchestrator) = self.orchestrator() else {
            return Ok(Err(unavailable("participant registry not registered")));
        };
        Ok(orchestrator
            .participants()
            .await
            .map_err(|error| unavailable(&error.to_string()))
            .and_then(|participants| {
                if participants.len() > MAX_PARTICIPANTS {
                    return Err(unavailable("participant capacity exceeded"));
                }
                Ok(participants
                    .into_iter()
                    .map(|participant| participant.id)
                    .collect())
            }))
    }

    async fn restore_dependencies(
        &self,
        _cx: &Call,
        participant_id: String,
    ) -> author::Result<Result<Vec<String>, ParticipantError>> {
        Ok(match self.participant(&participant_id).await {
            Ok(participant) => participant.dependencies().await.map_err(failed),
            Err(error) => Err(error),
        })
    }

    async fn snapshot(
        &self,
        _cx: &Call,
        participant_id: String,
    ) -> author::Result<Result<ParticipantSnapshot, ParticipantError>> {
        Ok(match self.participant(&participant_id).await {
            Ok(participant) => participant
                .snapshot()
                .await
                .map(|section| ParticipantSnapshot {
                    participant_id: section.id,
                    schema_version: section.version,
                    payload: section.bytes,
                })
                .map_err(failed),
            Err(error) => Err(error),
        })
    }

    async fn validate(
        &self,
        _cx: &Call,
        snapshot: ParticipantSnapshot,
    ) -> author::Result<Result<(), ParticipantError>> {
        let participant = match self.participant(&snapshot.participant_id).await {
            Ok(participant) => participant,
            Err(error) => return Ok(Err(error)),
        };
        Ok(match section(snapshot) {
            Ok(section) => participant.validate(&section).await.map_err(failed),
            Err(error) => Err(error),
        })
    }
}

impl snapshot_participant_commands_v1::v1::SnapshotParticipantCommandsV1 for SnapshotPlugin {
    async fn quiesce(
        &self,
        _cx: &Call,
        participant_id: String,
    ) -> author::Result<Result<(), ParticipantError>> {
        // Hold the window open through the call: the shutdown step closes it
        // with the write lock and so drains admitted calls first.
        let admitted = self.quiesce_admitted.read().await;
        if !*admitted {
            return Ok(Err(unavailable(
                "participant quiesce requires host shutdown admission",
            )));
        }
        let result = match self.participant(&participant_id).await {
            Ok(participant) => participant.quiesce().await.map_err(failed),
            Err(error) => Err(error),
        };
        drop(admitted);
        Ok(result)
    }

    async fn restore(
        &self,
        _cx: &Call,
        snapshot: ParticipantSnapshot,
    ) -> author::Result<Result<(), ParticipantError>> {
        // Hold the window open through validation and application: the
        // startup step closes it with the write lock and drains restores.
        let admitted = self.restore_admitted.read().await;
        if !*admitted {
            return Ok(Err(unavailable(
                "participant restore requires host startup admission",
            )));
        }
        let result = match self.participant(&snapshot.participant_id).await {
            Ok(participant) => match section(snapshot) {
                Ok(section) => match participant.validate(&section).await {
                    Ok(()) => participant.restore(section).await.map_err(failed),
                    Err(error) => Err(failed(error)),
                },
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        drop(admitted);
        Ok(result)
    }
}

impl declaration::Commands for SnapshotPlugin {
    async fn save(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::run(self.client_preflight, cx, &context).await
    }

    async fn restore(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::run(self.client_preflight, cx, &context).await
    }
}

/// Start the debounce-flush loop when the orchestrator persists to a path.
/// It is a task of this activation: each pass waits on a host timer, and a
/// flush runs on the host's blocking pool.
fn start_debounce(
    orchestrator: &Arc<BmuxSnapshotOrchestrator>,
) -> std::result::Result<(), PluginCommandError> {
    let Some(debounce_ms) = orchestrator.debounce_ms() else {
        return Ok(());
    };
    let (stop, mut stopped) = switchy_async::sync::oneshot::channel::<()>();
    let debounce = std::time::Duration::from_millis(debounce_ms);
    let dirty_flag = orchestrator.dirty_flag();
    let owner = Arc::clone(orchestrator);
    let orchestrator = Arc::downgrade(orchestrator);
    let task = rt::spawn_named("snapshot-debounce", async move {
        debug!("snapshot debounce loop started (debounce_ms={debounce_ms})");
        let mut pause = SAVE_RETRY_PAUSE;
        let mut warned = None;
        loop {
            // Nothing runs while the saved state stays as it is.
            switchy_async::select! {
                _ = &mut stopped => break,
                () = dirty_flag.settled(debounce) => {}
            }
            // The orchestrator is gone: nothing is left to flush.
            let Some(orchestrator) = orchestrator.upgrade() else {
                break;
            };
            if !orchestrator.may_save() {
                drop(orchestrator);
                // Allowing writes wakes the flag.
                switchy_async::select! {
                    _ = &mut stopped => break,
                    () = dirty_flag.woken() => {}
                }
                continue;
            }
            if !dirty_flag.is_due(debounce) {
                continue;
            }
            // The save takes the marks, and puts them back if it fails.
            match orchestrator.save_due().await {
                Ok(Some(_)) => {
                    pause = SAVE_RETRY_PAUSE;
                    warned = None;
                }
                // The final save was made: later changes are not saved.
                Ok(None) if orchestrator.is_finalized().await => break,
                // A restore blocked writes meanwhile: the next round waits until
                // it allows them.
                Ok(None) => {}
                Err(error) => {
                    // Once, however long it stays so.
                    let error = error.to_string();
                    if warned.as_ref() != Some(&error) {
                        warn!("snapshot debounce flush failed: {error}");
                        warned = Some(error);
                    }
                    drop(orchestrator);
                    switchy_async::select! {
                        _ = &mut stopped => break,
                        () = rt::time::sleep(pause) => {}
                    }
                    pause = (pause * 2).min(LONGEST_SAVE_RETRY_PAUSE);
                }
            }
        }
        debug!("snapshot debounce loop exited");
    });
    owner
        .install_debounce(orchestrator::Debounce { stop, task })
        .map_err(PluginCommandError::failed)
}

/// A one-command client: never creates an orchestrator or starts a debounce task.
///
/// # Panics
/// Panics if the embedded snapshot declaration is invalid.
#[must_use]
pub fn client_definition(
    preflight: fn() -> std::result::Result<(), PluginCommandError>,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_plugin_sdk::author::definition::<SnapshotPlugin>(
        declaration::PLUGIN_MANIFEST,
        declaration::SERVICE_CONTRACTS,
        move |scope| {
            if !matches!(scope.cli_command.as_deref(), Some("save" | "restore")) {
                return Err(PluginCommandError::unavailable(
                    "snapshot client requires a standalone command",
                ));
            }
            Ok(SnapshotPlugin {
                client_preflight: Some(preflight),
                ..SnapshotPlugin::default()
            })
        },
    )
    .expect("embedded snapshot declaration must be valid")
}

// Every instance hosts itself through its activation: participants come
// from its own extension point and the host runs its lifecycle steps.
bmux_plugin_sdk::plugin!(SnapshotPlugin);

#[cfg(test)]
mod definition_contract_tests {
    #[test]
    fn explicit_contract_versions_preserve_service_wire_routes() {
        let definition = super::plugin_definition();
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        definition.validate().unwrap();
        assert_eq!(definition.metadata.plugin_id, manifest.id);
        assert_eq!(definition.metadata.version, manifest.version);
        assert_eq!(definition.metadata.roles, manifest.component_roles);
        let declared: std::collections::BTreeSet<_> = manifest
            .contracts
            .iter()
            .map(|contract| (&contract.interface_id, contract.major, contract.minor))
            .collect();
        let embedded: std::collections::BTreeSet<_> = definition
            .metadata
            .contracts
            .iter()
            .map(|contract| (&contract.interface_id, contract.major, contract.minor))
            .collect();
        assert_eq!(embedded, declared);
        let services = definition.declarations().unwrap().services;
        for service in services {
            let contract = definition
                .metadata
                .contracts
                .iter()
                .find(|contract| contract.interface_id == service.interface_id)
                .expect("every retained route requires explicit compatibility metadata");
            // The one route that names its version in its identity.
            let major = if service.interface_id == "snapshot-commands/v2" {
                2
            } else {
                1
            };
            assert_eq!((contract.major, contract.minor), (major, 0));
        }
    }
}
