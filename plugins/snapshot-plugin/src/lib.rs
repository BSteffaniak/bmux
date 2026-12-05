//! bmux snapshot orchestration plugin.
//!
//! Walks the `bmux_snapshot_runtime::StatefulPluginRegistry`, builds
//! a combined envelope over every registered `StatefulPlugin`
//! participant, debounces dirty marks, and persists the result to a
//! CLI-configured file path.
//!
//! Consumed through generated `snapshot-state` and `snapshot-commands`
//! services. The plugin registers a `SnapshotOrchestratorHandle` trait
//! object in the plugin state registry so server startup/shutdown code
//! can still drive baseline restore and debounce flushing.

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
    }
}

mod cli;
mod managed_catalog;
mod orchestrator;
mod participants;
mod portable;
pub use portable::portable_participant;

pub use bmux_snapshot_plugin_api::envelope::{CombinedSnapshotEnvelope, SectionV1};
pub use orchestrator::BmuxSnapshotOrchestrator;

use std::sync::{Arc, RwLock};

use bmux_plugin_sdk::ComponentRole;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::host_lifecycle::extension_points::lifecycle_v1 as lifecycle;
use bmux_plugin_sdk::host_lifecycle::host_lifecycle_types::ShutdownPhase;
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::rt;
use bmux_snapshot_plugin_api::snapshot_participant_types_v1::{
    ParticipantError, ParticipantSnapshot,
};
use bmux_snapshot_plugin_api::{SnapshotPluginConfig, snapshot_types};
use bmux_snapshot_runtime::{
    SnapshotDirtyFlagHandle, SnapshotOrchestratorError, SnapshotOrchestratorHandle,
    StatefulPluginRegistry,
};
use declaration::provides::{
    snapshot_changes_v1, snapshot_commands, snapshot_participant_commands_v1,
    snapshot_participant_state_v1, snapshot_state,
};
use switchy_log::{debug, warn};

/// Default debounce window when config doesn't supply one.
const DEFAULT_DEBOUNCE_MS: u64 = 1_000;
/// Poll tick for the debounce-flush background thread.
const DEBOUNCE_POLL_MS: u64 = 200;

/// Explicit host state port: the registry belongs to one host runtime.
#[derive(Clone)]
pub struct SnapshotRuntime {
    pub state: Arc<bmux_plugin::PluginStateRegistry>,
    pub progress: bmux_plugin_runtime::shutdown_progress::ShutdownProgress,
    /// Exact managed target and public identity selected by the host.
    /// None means explicitly non-managed, never environment fallback.
    pub managed_target: Option<(String, String)>,
    /// Host-owned startup admission. False during ordinary live operation.
    /// The host takes the write lock to close admission and drain restores.
    pub participant_restore_admitted: Arc<RwLock<bool>>,
    /// Open only for the owning host's final-snapshot shutdown phase.
    pub participant_quiesce_admitted: Arc<RwLock<bool>>,
}

impl SnapshotRuntime {
    /// Bind production capture and storage to the registry selected by the host.
    ///
    /// This must be the same registry receiving `SnapshotPluginConfig`, live
    /// `StatefulPluginRegistry` participants and `SnapshotDirtyFlagHandle`.
    /// No registry, path, participant projection or managed identity is inferred
    /// from process environment. The supplied managed pair is (target, identity).
    /// Keep a clone to control restore/quiesce admission at host lifecycle edges.
    ///
    /// # Errors
    /// Rejects an empty managed identity or poisoned shared progress state.
    pub fn from_host_registry(
        state: Arc<bmux_plugin::PluginStateRegistry>,
        managed_target: Option<(String, String)>,
    ) -> std::result::Result<Self, PluginCommandError> {
        if managed_target
            .as_ref()
            .is_some_and(|(target, identity)| target.is_empty() || identity.is_empty())
        {
            return Err(PluginCommandError::failed(
                "snapshot managed target and identity must be nonempty",
            ));
        }
        let progress = state
            .get_or_insert_with(bmux_plugin_runtime::shutdown_progress::ShutdownProgress::default)
            .read()
            .map_err(|_| PluginCommandError::failed("snapshot shutdown progress lock poisoned"))?
            .clone();
        Ok(Self {
            progress,
            managed_target,
            ..Self::new(state)
        })
    }

    /// Construct isolated ports; production hosts should use `from_host_registry`
    /// so shutdown progress is shared with the selected lifecycle authority.
    #[must_use]
    pub fn new(state: Arc<bmux_plugin::PluginStateRegistry>) -> Self {
        Self {
            state,
            progress: bmux_plugin_runtime::shutdown_progress::ShutdownProgress::default(),
            managed_target: None,
            participant_restore_admitted: Arc::new(RwLock::new(false)),
            participant_quiesce_admitted: Arc::new(RwLock::new(false)),
        }
    }
}

pub struct SnapshotPlugin {
    runtime: SnapshotRuntime,
    orchestrator: std::sync::RwLock<Option<Arc<BmuxSnapshotOrchestrator>>>,
    /// Bound to explicit host ports (`plugin_definition_with_runtime`): the
    /// host drives startup restore and the final snapshot. Unbound instances
    /// (`plugin_definition()`, a dynamic library) host themselves.
    bound: bool,
    /// The state registry an unbound activation was given: the host's when it
    /// bound one in process, a private one otherwise (a dynamic library).
    activated_states: std::sync::RwLock<Option<Arc<bmux_plugin::PluginStateRegistry>>>,
    client_preflight: Option<fn() -> std::result::Result<(), PluginCommandError>>,
}

fn slot_mut<T>(
    slot: &std::sync::RwLock<T>,
) -> std::result::Result<std::sync::RwLockWriteGuard<'_, T>, bmux_plugin_sdk::PluginCommandError> {
    slot.write()
        .map_err(|_| bmux_plugin_sdk::PluginCommandError::failed("plugin state lock poisoned"))
}

/// Settings of a self-hosted (unbound) instance. Without `snapshot-path` it
/// persists nothing; a bound instance is configured by its host instead.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct SelfHostedSettings {
    /// Absolute path of the combined snapshot file.
    snapshot_path: Option<std::path::PathBuf>,
    /// Debounce window between a dirty mark and its flush.
    debounce_ms: Option<u64>,
}

impl SelfHostedSettings {
    fn config(settings: Option<&bmux_toml::Value>) -> author::Result<Option<SnapshotPluginConfig>> {
        let settings: Self = settings
            .cloned()
            .map(bmux_toml::from_value)
            .transpose()
            .map_err(|error| {
                author::Error::invalid_arguments(format!("invalid bmux.snapshot settings: {error}"))
            })?
            .unwrap_or_default();
        settings
            .snapshot_path
            .map(|path| {
                if path.is_absolute() {
                    Ok(SnapshotPluginConfig::new(
                        path,
                        settings.debounce_ms.unwrap_or(DEFAULT_DEBOUNCE_MS),
                    ))
                } else {
                    Err(author::Error::invalid_arguments(
                        "bmux.snapshot snapshot-path must be absolute",
                    ))
                }
            })
            .transpose()
    }
}

impl SnapshotPlugin {
    #[must_use]
    pub fn new(runtime: SnapshotRuntime) -> Self {
        Self {
            runtime,
            orchestrator: std::sync::RwLock::new(None),
            bound: true,
            activated_states: std::sync::RwLock::new(None),
            client_preflight: None,
        }
    }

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

    /// The registry participants are read from: the host's selected one when
    /// bound, else the one this activation was given.
    fn states(&self) -> Option<Arc<bmux_plugin::PluginStateRegistry>> {
        if self.bound {
            return Some(Arc::clone(&self.runtime.state));
        }
        self.activated_states
            .read()
            .ok()
            .and_then(|states| states.clone())
    }

    fn participants(&self) -> Result<participants::Participants, ParticipantError> {
        self.states()
            .and_then(|states| states.get::<StatefulPluginRegistry>())
            .map(participants::Participants)
            .ok_or_else(|| participants::unavailable("participant registry not registered"))
    }
}

impl Default for SnapshotPlugin {
    fn default() -> Self {
        Self {
            runtime: SnapshotRuntime::new(Arc::new(bmux_plugin::PluginStateRegistry::new())),
            orchestrator: std::sync::RwLock::new(None),
            bound: false,
            activated_states: std::sync::RwLock::new(None),
            client_preflight: None,
        }
    }
}

impl Plugin for SnapshotPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn snapshot_state::v1::SnapshotState>()
            .provide::<dyn snapshot_commands::v1::SnapshotCommands>()
            .provide::<dyn snapshot_participant_state_v1::v1::SnapshotParticipantStateV1>()
            .provide::<dyn snapshot_participant_commands_v1::v1::SnapshotParticipantCommandsV1>()
            .provide::<dyn snapshot_changes_v1::v1::SnapshotChangesV1>()
            .commands::<dyn declaration::Commands>()
            // The host restores before it reports ready and saves the final
            // snapshot before releasing resources, in either packaging mode.
            .extend::<lifecycle::Point>(lifecycle::Data {
                startup: true,
                shutdown: Some(ShutdownPhase::Persist),
            });
    }

    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        if self.client_preflight.is_some() {
            return Ok(());
        }
        if self.orchestrator().is_some() {
            return Err(author::Error::unavailable(
                "snapshot runtime already activated",
            ));
        }
        if self.bound {
            let runtime = self.runtime.clone();
            let orchestrator =
                author::blocking("snapshot-activate", move || activate_bound(&runtime)).await??;
            *slot_mut(&self.orchestrator)? = Some(Arc::clone(&orchestrator));
            start_debounce(&orchestrator)?;
            return Ok(());
        }
        // Self-hosted: only a backend instance serves snapshots; an instance
        // made to run one CLI command only runs it.
        let scope = &cx.lifecycle().scope;
        if scope.role != ComponentRole::Backend || scope.cli_command.is_some() {
            return Ok(());
        }
        let config = SelfHostedSettings::config(cx.settings())?;
        let states = bmux_plugin::activation_state_registry(&cx.native_with_capabilities());
        *slot_mut(&self.activated_states)? = Some(Arc::clone(&states));
        let progress = self.runtime.progress.clone();
        let orchestrator = author::blocking("snapshot-activate", move || {
            build_orchestrator(&states, config, None, progress).map(Arc::new)
        })
        .await??;
        *slot_mut(&self.orchestrator)? = Some(Arc::clone(&orchestrator));
        start_debounce(&orchestrator)?;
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

/// Hold `admission` open while `work` runs on the blocking pool: the
/// participant restore (or quiesce) window of a host lifecycle step.
async fn admitted<T: Send + 'static>(
    name: &str,
    admission: &Arc<RwLock<bool>>,
    work: impl FnOnce() -> T + Send + 'static,
) -> author::Result<T> {
    let set = |open: bool| {
        admission
            .write()
            .map(|mut admitted| *admitted = open)
            .map_err(|_| author::Error::failed("snapshot participant admission poisoned"))
    };
    set(true)?;
    let result = author::blocking(name, work).await;
    // Closing takes the write lock: it drains participant calls admitted in
    // the window before the step reports done.
    set(false)?;
    result
}

impl lifecycle::Behavior for SnapshotPlugin {
    /// Restore the saved snapshot before the host reports ready. A failed
    /// restore keeps snapshot writes blocked, so no write can replace the
    /// source snapshot; the host keeps running.
    async fn startup(&self, _cx: &Call) -> author::Result<()> {
        let Some(orchestrator) = self.orchestrator() else {
            return Ok(());
        };
        let restored = admitted(
            "snapshot-restore",
            &self.runtime.participant_restore_admitted,
            move || orchestrator.restore_if_present_blocking(),
        )
        .await?;
        match restored {
            Ok(Some(summary)) => switchy_log::info!(
                "bmux snapshot restored: {} plugins ok, {} failed",
                summary.restored_plugins,
                summary.failed_plugins
            ),
            Ok(None) => {}
            Err(error) => warn!(
                "bmux snapshot restore failed; persisted snapshot writes remain blocked: {error}"
            ),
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
        let writes_allowed = orchestrator.writes_allowed().unwrap_or(false);
        let finalized = admitted(
            "snapshot-finalize",
            &self.runtime.participant_quiesce_admitted,
            move || bmux_snapshot_runtime::SnapshotOrchestrator::finalize(orchestrator.as_ref()),
        )
        .await?;
        match finalized {
            Ok(_) => Ok(()),
            // A failed startup restore blocked writes to keep the source file.
            Err(error) if !writes_allowed => {
                warn!(%error, "final snapshot not written: writes are blocked");
                Ok(())
            }
            Err(error) => Err(author::Error::failed(error.to_string())),
        }
    }
}

/// Activate under explicit host ports: register the orchestrator handle.
fn activate_bound(
    runtime: &SnapshotRuntime,
) -> std::result::Result<Arc<BmuxSnapshotOrchestrator>, PluginCommandError> {
    let registry = &runtime.state;
    if registry.get::<SnapshotOrchestratorHandle>().is_some() {
        return Err(PluginCommandError::unavailable(
            "snapshot authority already registered in this host",
        ));
    }
    // Pull the CLI-registered config if present; otherwise activate
    // in disabled mode (orchestrator ops return Ok(None) / Disabled).
    let config: Option<SnapshotPluginConfig> = registry
        .get::<SnapshotPluginConfig>()
        .map(|handle| {
            handle
                .read()
                .map(|g| (*g).clone())
                .map_err(|_| PluginCommandError::failed("snapshot configuration lock poisoned"))
        })
        .transpose()?;
    let orchestrator = Arc::new(build_orchestrator(
        registry,
        config,
        runtime.managed_target.as_ref(),
        runtime.progress.clone(),
    )?);
    let handle = SnapshotOrchestratorHandle::from_shared(Arc::clone(&orchestrator));
    let handle_entry = Arc::new(RwLock::new(handle));
    registry.register::<SnapshotOrchestratorHandle>(&handle_entry);
    Ok(orchestrator)
}

/// Build the orchestrator over `registry`'s participants and dirty flag
/// (registering both when absent), persisting to `config`'s path.
fn build_orchestrator(
    registry: &bmux_plugin::PluginStateRegistry,
    config: Option<SnapshotPluginConfig>,
    managed_target: Option<&(String, String)>,
    progress: bmux_plugin_runtime::shutdown_progress::ShutdownProgress,
) -> std::result::Result<BmuxSnapshotOrchestrator, PluginCommandError> {
    // Ensure a shared dirty flag exists and is registered so every
    // server mutation site can flip it without needing to look the
    // orchestrator up on the hot path.
    let dirty_handle_entry = bmux_snapshot_runtime::get_or_init_stateful_dirty_flag(
        || registry.get(),
        |fresh| {
            registry.register_communal::<SnapshotDirtyFlagHandle>(fresh);
        },
    );
    let dirty_flag_arc = {
        let guard = dirty_handle_entry
            .read()
            .map_err(|_| PluginCommandError::failed("snapshot dirty flag handle lock poisoned"))?;
        Arc::clone(&guard.0)
    };

    // Ensure the stateful registry exists (plugins that activated
    // earlier will have populated it; we register a fresh empty
    // one as a no-op fallback in headless tests).
    let stateful_registry = bmux_snapshot_runtime::get_or_init_stateful_registry(
        || registry.get::<StatefulPluginRegistry>(),
        |fresh| {
            registry.register_communal::<StatefulPluginRegistry>(fresh);
        },
    );

    let managed_catalog = match (&config, managed_target) {
        (Some(config), Some((target, identity))) => Some(
            managed_catalog::ManagedCatalog::new(&config.snapshot_path, target.clone(), identity)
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
    let debounce_ms = config.as_ref().map(|config| config.debounce_ms);
    Ok(BmuxSnapshotOrchestrator::new(
        config.map(|config| config.snapshot_path),
        dirty_flag_arc,
        stateful_registry,
    )
    .with_debounce_ms(debounce_ms.map(|ms| if ms == 0 { DEFAULT_DEBOUNCE_MS } else { ms }))
    .with_managed_catalog(managed_catalog)
    .with_progress(progress))
}

fn error_response(code: &str, err: &SnapshotOrchestratorError) -> snapshot_types::SnapshotError {
    snapshot_types::SnapshotError::Failed {
        code: code.to_string(),
        message: err.to_string(),
    }
}

/// Run synchronous orchestrator work (participants and durable file IO) on
/// the host's blocking pool.
async fn on_blocking_pool<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> author::Result<T> {
    author::blocking(name, work).await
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
        let report = on_blocking_pool("snapshot-status", move || {
            bmux_snapshot_runtime::SnapshotOrchestrator::status(orchestrator.as_ref())
        })
        .await?;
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
        let report =
            on_blocking_pool("snapshot-dry-run", move || orchestrator.dry_run_blocking()).await?;
        Ok(report
            .map(|report| snapshot_types::SnapshotDryRunResult {
                ok: report.ok,
                message: report.message,
            })
            .map_err(|err| error_response("dry_run_failed", &err)))
    }
}

impl snapshot_commands::v1::SnapshotCommands for SnapshotPlugin {
    async fn save_now(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<snapshot_types::SnapshotSaveResult, snapshot_types::SnapshotError>>
    {
        let orchestrator = match self.require_orchestrator() {
            Ok(orchestrator) => orchestrator,
            Err(error) => return Ok(Err(error)),
        };
        let saved =
            on_blocking_pool("snapshot-save", move || orchestrator.save_now_blocking()).await?;
        Ok(saved
            .map(|path| snapshot_types::SnapshotSaveResult {
                path: path.map(|p| p.display().to_string()),
            })
            .map_err(|err| error_response("save_failed", &err)))
    }

    #[allow(clippy::cast_possible_truncation)]
    async fn restore_apply(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<snapshot_types::SnapshotApplySummary, snapshot_types::SnapshotError>>
    {
        let orchestrator = match self.require_orchestrator() {
            Ok(orchestrator) => orchestrator,
            Err(error) => return Ok(Err(error)),
        };
        let summary = on_blocking_pool("snapshot-restore", move || {
            orchestrator.restore_apply_blocking()
        })
        .await?;
        Ok(summary
            .map(|summary| snapshot_types::SnapshotApplySummary {
                restored_plugins: summary.restored_plugins as u64,
                failed_plugins: summary.failed_plugins as u64,
            })
            .map_err(|err| error_response("restore_failed", &err)))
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

impl snapshot_participant_state_v1::v1::SnapshotParticipantStateV1 for SnapshotPlugin {
    async fn participants(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<Vec<String>, ParticipantError>> {
        let port = match self.participants() {
            Ok(port) => port,
            Err(error) => return Ok(Err(error)),
        };
        on_blocking_pool("snapshot-participants", move || port.ids()).await
    }

    async fn restore_dependencies(
        &self,
        _cx: &Call,
        participant_id: String,
    ) -> author::Result<Result<Vec<String>, ParticipantError>> {
        let port = match self.participants() {
            Ok(port) => port,
            Err(error) => return Ok(Err(error)),
        };
        on_blocking_pool("snapshot-participant-dependencies", move || {
            port.dependencies(&participant_id)
        })
        .await
    }

    async fn snapshot(
        &self,
        _cx: &Call,
        participant_id: String,
    ) -> author::Result<Result<ParticipantSnapshot, ParticipantError>> {
        let port = match self.participants() {
            Ok(port) => port,
            Err(error) => return Ok(Err(error)),
        };
        on_blocking_pool("snapshot-participant-snapshot", move || {
            port.snapshot(&participant_id)
        })
        .await
    }

    async fn validate(
        &self,
        _cx: &Call,
        snapshot: ParticipantSnapshot,
    ) -> author::Result<Result<(), ParticipantError>> {
        let port = match self.participants() {
            Ok(port) => port,
            Err(error) => return Ok(Err(error)),
        };
        on_blocking_pool("snapshot-participant-validate", move || {
            port.validate(snapshot)
        })
        .await
    }
}

impl snapshot_participant_commands_v1::v1::SnapshotParticipantCommandsV1 for SnapshotPlugin {
    async fn quiesce(
        &self,
        _cx: &Call,
        participant_id: String,
    ) -> author::Result<Result<(), ParticipantError>> {
        let port = match self.participants() {
            Ok(port) => port,
            Err(error) => return Ok(Err(error)),
        };
        let admission = Arc::clone(&self.runtime.participant_quiesce_admitted);
        on_blocking_pool("snapshot-participant-quiesce", move || {
            let admitted = admission
                .read()
                .map_err(|_| participants::unavailable("participant quiesce admission poisoned"))?;
            if !*admitted {
                return Err(participants::unavailable(
                    "participant quiesce requires host shutdown admission",
                ));
            }
            let result = port.quiesce(&participant_id);
            drop(admitted);
            result
        })
        .await
    }

    async fn restore(
        &self,
        _cx: &Call,
        snapshot: ParticipantSnapshot,
    ) -> author::Result<Result<(), ParticipantError>> {
        let port = match self.participants() {
            Ok(port) => port,
            Err(error) => return Ok(Err(error)),
        };
        let admission = Arc::clone(&self.runtime.participant_restore_admitted);
        on_blocking_pool("snapshot-participant-restore", move || {
            let admitted = admission
                .read()
                .map_err(|_| participants::unavailable("participant restore admission poisoned"))?;
            if !*admitted {
                return Err(participants::unavailable(
                    "participant restore requires host startup admission",
                ));
            }
            // Keep the read guard through validation/application. Closing
            // startup admission takes the write lock and drains restores.
            let result = port.restore(snapshot);
            drop(admitted);
            result
        })
        .await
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
    let owner = Arc::clone(orchestrator);
    let orchestrator = Arc::downgrade(orchestrator);
    let task = rt::spawn_named("snapshot-debounce", async move {
        debug!("snapshot debounce loop started (debounce_ms={debounce_ms})");
        loop {
            switchy_async::select! {
                _ = &mut stopped => break,
                () = rt::time::sleep(std::time::Duration::from_millis(DEBOUNCE_POLL_MS)) => {}
            }
            // The orchestrator is gone: nothing is left to flush.
            let Some(orchestrator) = orchestrator.upgrade() else {
                break;
            };
            if !orchestrator.writes_allowed().unwrap_or(false) {
                continue;
            }
            let dirty_flag = orchestrator.dirty_flag();
            if dirty_flag.take_dirty_after_debounce(debounce_ms).is_none() {
                continue;
            }
            let saving = Arc::clone(&orchestrator);
            let saved = rt::spawn_blocking_named("snapshot-debounce-flush", move || {
                saving.save_now_blocking()
            })
            .await;
            let failure = match saved {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(error) => Some(error.to_string()),
            };
            if let Some(error) = failure {
                dirty_flag.mark_dirty();
                warn!("snapshot debounce flush failed: {error}");
            }
        }
        debug!("snapshot debounce loop exited");
    });
    owner
        .install_debounce(orchestrator::Debounce { stop, task })
        .map_err(PluginCommandError::failed)
}

/// Build one host-scoped definition. All instances created from it use the
/// explicitly selected host ports, while retaining separate implementation state.
///
/// # Panics
/// Panics if the embedded manifest is rejected, including invalid contract declarations.
#[must_use]
pub fn plugin_definition_with_runtime(
    runtime: SnapshotRuntime,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_plugin_sdk::author::definition::<SnapshotPlugin>(
        crate::declaration::PLUGIN_MANIFEST,
        crate::declaration::SERVICE_CONTRACTS,
        move |_| Ok(SnapshotPlugin::new(runtime.clone())),
    )
    .expect("embedded snapshot declaration must be valid")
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

// Unbound (and dynamic library) instances host themselves: they persist
// nothing unless their settings name a snapshot path, and read participants
// from the state registry their activation was given.
bmux_plugin_sdk::plugin!(SnapshotPlugin);

#[cfg(test)]
mod scoped_runtime_tests {
    use super::*;

    #[test]
    fn production_ports_retain_selected_authority_and_target() {
        let state = Arc::new(bmux_plugin::PluginStateRegistry::new());
        let participants = state.get_or_insert_with(StatefulPluginRegistry::new);
        let config = state.get_or_insert_with(|| SnapshotPluginConfig {
            snapshot_path: std::path::PathBuf::from("selected-host/snapshot.json"),
            debounce_ms: 1000,
        });
        let dirty = state.get_or_insert_with(SnapshotDirtyFlagHandle::new);
        let runtime = SnapshotRuntime::from_host_registry(
            Arc::clone(&state),
            Some(("selected-target".into(), "selected-identity".into())),
        )
        .unwrap();
        assert!(Arc::ptr_eq(&runtime.state, &state));
        assert!(Arc::ptr_eq(
            &runtime.state.get::<StatefulPluginRegistry>().unwrap(),
            &participants
        ));
        assert!(Arc::ptr_eq(
            &runtime.state.get::<SnapshotPluginConfig>().unwrap(),
            &config
        ));
        assert!(Arc::ptr_eq(
            &runtime.state.get::<SnapshotDirtyFlagHandle>().unwrap(),
            &dirty
        ));
        assert_eq!(
            runtime.managed_target,
            Some(("selected-target".into(), "selected-identity".into()))
        );
        assert!(!*runtime.participant_restore_admitted.read().unwrap());
        assert!(!*runtime.participant_quiesce_admitted.read().unwrap());
        assert!(
            SnapshotRuntime::from_host_registry(state, Some((String::new(), "identity".into())),)
                .is_err()
        );
    }

    #[test]
    fn host_ports_are_explicit_and_lifecycle_admission_defaults_closed() {
        let a = SnapshotRuntime::new(Arc::new(bmux_plugin::PluginStateRegistry::new()));
        let b = SnapshotRuntime::new(Arc::new(bmux_plugin::PluginStateRegistry::new()));
        assert!(!Arc::ptr_eq(&a.state, &b.state));
        assert!(!*a.participant_restore_admitted.read().unwrap());
        assert!(!*a.participant_quiesce_admitted.read().unwrap());
        *a.participant_restore_admitted.write().unwrap() = true;
        assert!(!*b.participant_restore_admitted.read().unwrap());
        assert!(!SnapshotPlugin::default().bound);
    }
}

#[cfg(test)]
mod definition_contract_tests {
    #[test]
    fn explicit_contract_versions_preserve_service_wire_routes() {
        let definition = super::plugin_definition();
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        let injected = super::plugin_definition_with_runtime(super::SnapshotRuntime::new(
            std::sync::Arc::new(bmux_plugin::PluginStateRegistry::new()),
        ));
        injected.validate().unwrap();
        assert_eq!(injected.metadata, definition.metadata);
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
            assert_eq!((contract.major, contract.minor), (1, 0));
        }
    }
}
