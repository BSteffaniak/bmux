//! bmux recording plugin — typed recording lifecycle handlers.
//!
//! The plugin implements BPDL-generated typed services for
//! `recording-state` and `recording-commands`. Each operation reaches the
//! manual / rolling runtimes its activation owns, performs the lifecycle
//! operation, and returns the generated response.
//!
//! The plugin itself owns construction of both runtimes. During
//! `activate` it reads the host-selected [`RecordingPluginConfig`] through
//! the recording bridge its host offered (a host port), constructs manual +
//! rolling runtimes, installs the fan-out sink as the host's producer sink,
//! spawns the hourly prune loop, and optionally auto-starts the rolling
//! recording.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_recording_plugin_api::export_schema,
            crate_path: ::bmux_recording_plugin_api,
        },
    }
}

mod activation_binding;
pub use activation_binding::definition as plugin_definition_with_activation_configuration;

mod commands;
mod durable;
mod export;
pub mod from_recording;
mod host_capture;
mod interactive_command;
mod interactive_terminal;
mod jobs;
mod platform;
mod process_artifacts;
mod process_bootstrap;
mod process_commands;
mod process_dispatch;
mod process_display;
mod process_live_presentation;
mod process_runtime;
mod process_store;
pub mod recording_runtime;
mod replay;
mod services;
pub use recording_runtime::{
    CutWindow, RecordingCutError, RecordingFailure, RecordingRuntime,
    cut_missing_active_recording_dir, execute_recording_cut, prune_old_recordings,
};

use bmux_pane_runtime_plugin_api::pane_runtime_recorded_events_v1::{
    EVENT_KIND as RECORDED_LAYOUT_KIND, RecordedEvent,
};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::rt;
use bmux_recording_plugin_api::{
    ManualRecordingStartOptions, RecordingExportFormat, RecordingExportSettings,
    RecordingPluginConfig, recording_events, recording_failure_events_v1, recording_types,
};
use bmux_recording_protocol::{
    RecordingCaptureTarget, RecordingEventKind, RecordingPayload as ProtocolRecordingPayload,
    RecordingProfile, RecordingRollingClearReport, RecordingRollingStartOptions,
    RecordingRollingStatus, RecordingRollingUsage, RecordingStatus, RecordingSummary,
};
use bmux_recording_runtime::{
    RecordMeta, RecordingSink, RecordingSinkHandle, RollingRecordingSettings,
};
use recording_runtime::{FailureReporter, maintenance};
use std::path::{Path, PathBuf};
use switchy_thread::sync::{Arc, Mutex, RwLock};
use switchy_time::Instant;

type RecordingPayload = ProtocolRecordingPayload<bmux_ipc::Event, bmux_ipc::ErrorCode>;

/// The manual recording runtime an activation owns. Plugin-local domain
/// type; the server never names it.
pub struct ManualRecordingRuntimeHandle(pub Arc<Mutex<RecordingRuntime>>);

/// The rolling recording runtime an activation owns. The inner option is
/// `None` when rolling recording is disabled in config.
pub struct RollingRecordingRuntimeHandle(pub Arc<Mutex<Option<RecordingRuntime>>>);

/// What `payload` says of a session's layout, if the pane runtime wrote it.
fn recorded_layout_event(payload: &RecordingPayload) -> Option<RecordedEvent> {
    let RecordingPayload::ServerEvent {
        event: bmux_ipc::Event::PluginBusEvent { kind, payload },
    } = payload
    else {
        return None;
    };
    if kind != RECORDED_LAYOUT_KIND.as_str() {
        return None;
    }
    serde_json::from_slice(payload)
        .inspect_err(|error| switchy_log::warn!(%error, "unreadable recorded layout"))
        .ok()
}

struct StartRequest {
    session_id: Option<switchy_uuid::Uuid>,
    capture_input: bool,
    name: Option<String>,
    profile: Option<recording_types::RecordingProfile>,
    event_kinds: Option<Vec<recording_types::RecordingEventKind>>,
}

struct WriteCustomEventRequest {
    session_id: Option<switchy_uuid::Uuid>,
    pane_id: Option<switchy_uuid::Uuid>,
    source: String,
    name: String,
    payload: Vec<u8>,
}

struct CutRequest {
    last_seconds: Option<u64>,
    name: Option<String>,
    start_epoch_ms: Option<u64>,
    end_epoch_ms: Option<u64>,
    without_input: Option<bool>,
}

struct QueueCutRequest {
    last_seconds: Option<u64>,
    name: Option<String>,
    export_fps: Option<u32>,
    start_epoch_ms: Option<u64>,
    end_epoch_ms: Option<u64>,
    without_input: Option<bool>,
}

/// Build the cut window from wire fields, rejecting a range combined with `last_seconds`.
fn cut_window(
    last_seconds: Option<u64>,
    start_epoch_ms: Option<u64>,
    end_epoch_ms: Option<u64>,
) -> bmux_error::Result<CutWindow> {
    match (last_seconds, start_epoch_ms, end_epoch_ms) {
        (seconds, None, None) => Ok(CutWindow::LastSeconds(seconds)),
        (None, Some(start_epoch_ms), end_epoch_ms) => Ok(CutWindow::Range {
            start_epoch_ms,
            end_epoch_ms,
        }),
        (Some(_), _, _) => {
            bmux_error::bail!(
                "recording cut takes either last seconds or a start/end range, not both"
            )
        }
        (None, None, Some(_)) => bmux_error::bail!("recording cut end requires a start"),
    }
}

/// `RecordingSink` impl that fans out each record to both the manual
/// and rolling runtimes. Registered behind a
/// `bmux_recording_runtime::RecordingSinkHandle` in the plugin state
/// registry so server's hot-path pane-output writes reach both
/// runtimes without naming this plugin impl crate.
struct DualRuntimeSink {
    manual: Arc<Mutex<RecordingRuntime>>,
    rolling: Arc<Mutex<Option<RecordingRuntime>>>,
}

impl RecordingSink for DualRuntimeSink {
    fn record_checked(
        &self,
        kind: RecordingEventKind,
        payload: RecordingPayload,
        meta: RecordMeta,
    ) -> Result<(), String> {
        let manual = self
            .manual
            .lock()
            .map_err(|_| "manual recording lock poisoned")?;
        if manual.held_recording().is_none() {
            return Err("manual recording capture owner unavailable".into());
        }
        manual
            .record(kind, payload.clone(), meta)
            .map_err(|error| error.to_string())?;
        let rolling = self
            .rolling
            .lock()
            .map_err(|_| "rolling recording lock poisoned")?;
        // The caller asked about the manual recording: a rolling one that failed says so itself.
        if let Some(runtime) = rolling.as_ref() {
            let _ = runtime.record(kind, payload, meta);
        }
        Ok(())
    }

    fn accepts(&self, kind: RecordingEventKind, meta: RecordMeta) -> bool {
        let manual = self
            .manual
            .lock()
            .is_ok_and(|runtime| runtime.accepts(kind, meta));
        manual
            || self.rolling.lock().is_ok_and(|runtime| {
                runtime
                    .as_ref()
                    .is_some_and(|runtime| runtime.accepts(kind, meta))
            })
    }

    fn record(&self, kind: RecordingEventKind, payload: RecordingPayload, meta: RecordMeta) {
        // Copy the payload only when both runtimes keep it.
        let rolling_accepts = self.rolling.lock().is_ok_and(|runtime| {
            runtime
                .as_ref()
                .is_some_and(|runtime| runtime.accepts(kind, meta))
        });
        let mut payload = Some(payload);
        if let Ok(runtime) = self.manual.lock()
            && runtime.accepts(kind, meta)
        {
            let event = if rolling_accepts {
                payload.clone()
            } else {
                payload.take()
            };
            if let Some(event) = event {
                let _ = runtime.record(kind, event, meta);
            }
        }
        if rolling_accepts
            && let Some(payload) = payload
            && let Ok(runtime) = self.rolling.lock()
            && let Some(runtime) = runtime.as_ref()
        {
            let _ = runtime.record(kind, payload, meta);
        }
    }
}

pub struct RecordingPlugin {
    owner: RwLock<Option<RecordingOwner>>,
    // A selected scoped definition supplies this slot. None is the default
    // composition, which reads the recording bridge its host offered;
    // Some(empty) is explicitly unbound.
    binding: Option<Arc<RwLock<Option<RecordingActivationConfiguration>>>>,
    /// The activation binding of a scoped definition; `None` for the default
    /// composition.
    scoped: Option<activation_binding::Scoped>,
}

impl Default for RecordingPlugin {
    fn default() -> Self {
        Self {
            owner: RwLock::new(None),
            binding: None,
            scoped: None,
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

/// Product configuration selected through the actual lifecycle host port.
/// The host owns config resolution; the plugin owns recording construction.
#[derive(Clone)]
pub struct RecordingActivationConfiguration {
    /// Absolute recording roots and product-owned recording policy.
    pub config: RecordingPluginConfig,
    /// Actual sink registration and recording event authority for this activation.
    pub host: Arc<dyn RecordingHost>,
}

/// An activation's configuration, and its host bridge attachment when dynamic.
type SelectedConfiguration = (
    RecordingActivationConfiguration,
    Option<Arc<host_capture::HostCapture>>,
);

impl RecordingPlugin {
    /// The default composition takes its configuration and sink slot from
    /// the recording bridge the host offered this activation as a host port
    /// (in `capabilities`): the bridge itself in process, its plug-rt
    /// service inside a dynamic library. `host` publishes a dynamic
    /// activation's recording events and `events` a bundled one's.
    fn configuration(
        &self,
        capabilities: &bmux_plugin_sdk::definition::ActivationCapabilities,
        host: Option<bmux_plugin_sdk::PluginHostServices>,
        events: impl FnOnce() -> Option<Arc<bmux_plugin::EventBus>>,
    ) -> Result<SelectedConfiguration, PluginCommandError> {
        if let Some(binding) = &self.binding {
            let configuration = binding
                .read()
                .map_err(|_| PluginCommandError::failed("recording configuration poisoned"))?
                .clone()
                .ok_or_else(|| {
                    PluginCommandError::unavailable("recording activation configuration not bound")
                })?;
            return Ok((configuration, None));
        }
        let decode = |bytes: &[u8]| {
            serde_json::from_slice::<RecordingPluginConfig>(bytes).map_err(|error| {
                PluginCommandError::failed(format!("host recording configuration invalid: {error}"))
            })
        };
        let bridge = bmux_recording_bridge::take_bridge(capabilities).ok_or_else(|| {
            PluginCommandError::unavailable(
                "the host offered this activation no recording sink bridge",
            )
        })?;
        let bridge = match bridge {
            bmux_recording_bridge::BridgeRoute::Local(bridge) => bridge,
            bmux_recording_bridge::BridgeRoute::Remote(remote) => {
                let config = decode(&remote.config().map_err(PluginCommandError::unavailable)?)?;
                let capture = host_capture::HostCapture::new(remote);
                return Ok((
                    RecordingActivationConfiguration {
                        config,
                        host: Arc::new(RemoteRecordingHost {
                            capture: Arc::clone(&capture),
                            events: host,
                        }),
                    },
                    Some(capture),
                ));
            }
        };
        Ok((
            RecordingActivationConfiguration {
                config: decode(bridge.config())?,
                host: Arc::new(LocalBridgeHost {
                    bridge,
                    events: events(),
                }),
            },
            None,
        ))
    }
}

impl Plugin for RecordingPlugin {
    fn declare(d: &mut Declarations<Self>) {
        use declaration::provides;
        d.provide::<dyn provides::recording_state::v1::RecordingState>()
            .provide::<dyn provides::recording_commands::v3::RecordingCommands>()
            .provide::<dyn provides::recording_failures_v1::v1::RecordingFailuresV1>()
            .provide::<dyn provides::recording_process_v4::v1::RecordingProcessV4>()
            .provide::<dyn provides::recording_process_capture_v1::v1::RecordingProcessCaptureV1>()
            .provide::<dyn provides::recording_process_presentation_v1::v1::RecordingProcessPresentationV1>()
            .provide::<dyn provides::recording_process_live_presentation_v1::v1::RecordingProcessLivePresentationV1>()
            .provide::<dyn provides::recording_process_human_input_v1::v1::RecordingProcessHumanInputV1>()
            .provide::<dyn provides::recording_process_presentation_wait_v1::v1::RecordingProcessPresentationWaitV1>()
            .provide::<dyn provides::recording_process_environment_v1::v1::RecordingProcessEnvironmentV1>()
            .commands::<dyn declaration::Commands>()
            // `record` and `recording process` reach their dedicated runtime's
            // socket (a named pipe on Windows) and stop on the caller's
            // terminal signals.
            .host_io(rt::io::HostIo::UnixConnect)
            .host_io(rt::io::HostIo::NamedPipeConnect)
            .host_io(rt::io::HostIo::Signal);
    }

    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        if let (Some(scoped), Some(configuration)) = (&self.scoped, &self.binding) {
            scoped.bind(cx.lifecycle(), configuration)?;
        }
        let native = cx.native_with_capabilities();
        let (binding, capture) =
            self.configuration(&native.capabilities, cx.host().ok(), || {
                bmux_plugin::activation_event_bus(&native)
            })?;
        let owner = {
            let mut selected = self
                .owner
                .write()
                .map_err(|_| PluginCommandError::failed("recording owner poisoned"))?;
            selected
                .get_or_insert_with(|| {
                    RecordingOwner::new(binding.host, binding.config).with_capture(capture)
                })
                .clone()
        };
        owner.bind_process(&native)?;
        owner.activate_owner().await?;
        if let Some(scoped) = &self.scoped {
            scoped.mark_active();
        }
        Ok(())
    }

    async fn deactivate(&self, cx: &mut Deactivation) -> author::Result<()> {
        if let Some(scoped) = &self.scoped {
            scoped.begin_cleanup(cx.lifecycle())?;
        }
        let owner = self
            .owner
            .read()
            .map_err(|_| PluginCommandError::failed("recording owner poisoned"))?
            .clone()
            .ok_or_else(|| PluginCommandError::unavailable("recording inactive"))?;
        owner.deactivate_owner().await?;
        slot_mut(&self.owner)?.take();
        if let (Some(scoped), Some(configuration)) = (&self.scoped, &self.binding) {
            scoped.finish_cleanup(configuration)?;
        }
        Ok(())
    }
}

// Every BPDL `cli-command` takes its raw argv and runs on this instance.
impl declaration::Commands for RecordingPlugin {
    async fn record(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn server_recording(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn playbook_from_recording(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_start(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_stop(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_status(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_path(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_list(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_delete(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_delete_all(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_cut(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_inspect(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_analyze(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_replay(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_verify_smoke(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_export(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_prune(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_process_start(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_process_run(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_process_status(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_process_read(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_process_screen(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_process_send(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_process_wait(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_process_terminate(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }

    async fn recording_process_finish(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, context).await
    }
}

impl RecordingPlugin {
    /// The activated owner, admitting work only once a scoped activation
    /// completed.
    fn active_owner(&self) -> author::Result<RecordingOwner> {
        if let Some(scoped) = &self.scoped {
            scoped.ready()?;
        }
        self.owner
            .read()
            .map_err(|_| PluginCommandError::failed("recording owner poisoned"))?
            .clone()
            .ok_or_else(|| PluginCommandError::unavailable("recording inactive"))
    }

    /// Run synchronous owner work (locks, file IO, writer joins) on the
    /// host's blocking pool, as the legacy synchronous service bodies ran.
    async fn with_owner<T: Send + 'static>(
        &self,
        name: &str,
        work: impl FnOnce(&RecordingOwner) -> T + Send + 'static,
    ) -> author::Result<T> {
        let owner = self.active_owner()?;
        // As with a direct sink, everything the host produced before this
        // call is in the runtimes first.
        owner.flush_host_capture().await?;
        author::blocking(name, move || work(&owner)).await
    }

    /// The process service bound to this call's host authority, after
    /// everything the host produced so far reached the runtimes.
    async fn process(&self, cx: &Call) -> author::Result<process_runtime::ProcessService> {
        let owner = self.active_owner()?;
        owner.flush_host_capture().await?;
        owner
            .dispatch_process(cx)
            .map_err(|error| author::Error::unavailable(error.to_string()))
    }

    async fn run_command(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        if let Some(scoped) = &self.scoped {
            scoped.ready()?;
        }
        if context.command == "record" {
            return Ok(interactive_command::run(&context).await);
        }
        if context.command.starts_with("recording-process-") {
            return Ok(process_commands::run(&context).await);
        }
        let owner = self.active_owner()?;
        owner.flush_host_capture().await?;
        if should_queue_recording_cut_for_non_cli(&context) {
            return owner.run_recording_cut_command_queued(cx, &context);
        }
        if context.command == "recording-export" {
            let asciicast = commands::exports_asciicast(&context);
            reject_unsupported_recording_export_args(&context.arguments, asciicast)?;
            return if asciicast {
                commands::run_export_asciicast(&owner, cx, &context).await
            } else {
                owner.run_recording_export_command(cx, context).await
            };
        }
        commands::run_recording_command(&owner, cx, &context).await
    }
}

/// Explicit owner-bound host mechanisms. The host installs/revokes the sink
/// using its activation registration port; no `TypeId` lookup is used by owners.
pub trait RecordingHost: Send + Sync {
    /// # Errors
    /// Reports unavailable or conflicting activation-owned sink registration.
    fn install_sink(&self, sink: RecordingSinkHandle) -> Result<(), String>;
    /// # Errors
    /// Reports failure to revoke the activation-owned sink.
    fn remove_sink(&self) -> Result<(), String>;
    /// # Errors
    /// Reports rejected or unavailable event publication.
    fn publish(&self, event: recording_events::RecordingEvent) -> Result<(), String>;
    /// # Errors
    /// Reports rejected or unavailable event publication.
    fn publish_failure(
        &self,
        event: recording_failure_events_v1::FailureEvent,
    ) -> Result<(), String>;
}
/// The hourly prune task and its stop signal.
struct PruneWorker {
    stop: Arc<switchy_async::sync::Notify>,
    task: rt::JoinHandle<()>,
}

/// Settles what earlier servers left, then prunes on a timer until `stopped`. No pass takes a
/// runtime lock: output goes on while directories are removed.
async fn prune_regularly(
    recordings_dir: PathBuf,
    rolling_recordings_dir: PathBuf,
    retention_days: u64,
    remove_tree: Arc<maintenance::RemoveTree>,
    stopped: Arc<switchy_async::sync::Notify>,
) {
    loop {
        let (recordings_dir, rolling_recordings_dir) =
            (recordings_dir.clone(), rolling_recordings_dir.clone());
        let remove_tree = Arc::clone(&remove_tree);
        let pruned = rt::spawn_blocking_named("recording-prune-pass", move || {
            maintenance::sweep_set_aside(&rolling_recordings_dir, &*remove_tree);
            maintenance::prune_recordings(&recordings_dir, retention_days, &*remove_tree)
        })
        .await;
        match pruned {
            Ok(Err(error)) => {
                switchy_log::warn!(error = %format!("{error:#}"), "recording prune failed");
            }
            Err(error) => {
                switchy_log::warn!(%error, "recording prune pass did not run");
            }
            Ok(Ok(_)) => {}
        }
        switchy_async::select! {
            () = stopped.notified() => return,
            () = rt::time::sleep(PRUNE_INTERVAL) => {}
        }
    }
}

/// How often completed recordings past retention are pruned.
const PRUNE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

/// Queued cut and export jobs admitted at once.
const MAX_RECORDING_TASKS: usize = 16;

/// Counts the cuts that still need the rolling recording. A cut is counted while the rolling
/// runtime is locked. Clearing the recording, and starting another after one that failed, drop
/// it under that lock once there are none: neither takes an accepted cut's source away.
#[derive(Default)]
struct AcceptedCuts {
    running: Mutex<usize>,
    done: switchy_thread::sync::Condvar,
}

impl AcceptedCuts {
    fn accept(self: &Arc<Self>) -> AcceptedCut {
        *self.count() += 1;
        AcceptedCut(Arc::clone(self))
    }

    fn any(&self) -> bool {
        *self.count() > 0
    }

    fn wait_until_done(&self) {
        let mut running = self.count();
        while *running > 0 {
            running = self
                .done
                .wait(running)
                .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner);
        }
    }

    fn count(&self) -> switchy_thread::sync::MutexGuard<'_, usize> {
        self.running
            .lock()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
    }
}

/// One accepted cut, until this is dropped.
struct AcceptedCut(Arc<AcceptedCuts>);

impl Drop for AcceptedCut {
    fn drop(&mut self) {
        *self.0.count() -= 1;
        self.0.done.notify_all();
    }
}

#[derive(Clone)]
pub struct RecordingOwner {
    host: Arc<dyn RecordingHost>,
    config: Arc<RwLock<RecordingPluginConfig>>,
    manual: Arc<RwLock<ManualRecordingRuntimeHandle>>,
    rolling: Arc<RwLock<RollingRecordingRuntimeHandle>>,
    jobs: Arc<Mutex<jobs::JobBook>>,
    cut_lock: Arc<Mutex<()>>,
    /// Cuts that were accepted and still need the rolling recording.
    accepted_cuts: Arc<AcceptedCuts>,
    tasks: Arc<Mutex<Vec<rt::JoinHandle<()>>>>,
    prune: Arc<Mutex<Option<PruneWorker>>>,
    process: Arc<RwLock<Option<process_runtime::ProcessBinding>>>,
    cleanup_failed: Arc<switchy_thread::sync::atomic::AtomicBool>,
    /// A queued cut or export job panicked.
    task_panicked: Arc<switchy_thread::sync::atomic::AtomicBool>,
    lifecycle: Arc<switchy_async::sync::Mutex<()>>,
    activation_claimed: Arc<switchy_thread::sync::atomic::AtomicBool>,
    /// Removes the directories of deleted and pruned recordings.
    remove_tree: Arc<maintenance::RemoveTree>,
    /// A dynamic activation's attachment to the host recording bridge.
    capture: Option<Arc<host_capture::HostCapture>>,
}
impl RecordingOwner {
    pub fn new(host: Arc<dyn RecordingHost>, config: RecordingPluginConfig) -> Self {
        let mut manual = RecordingRuntime::new(
            config.recordings_dir.clone(),
            config.rolling_segment_mb,
            config.retention_days,
        );
        manual.report_failures(failure_reporter(&host));
        let manual = Arc::new(Mutex::new(manual));
        let rolling = Arc::new(Mutex::new(config.rolling_defaults.is_available().then(
            || {
                Self::rolling_runtime(
                    &host,
                    &config.rolling_recordings_dir,
                    config.rolling_segment_mb,
                    config.rolling_defaults.window_secs,
                )
            },
        )));
        Self {
            host,
            config: Arc::new(RwLock::new(config)),
            manual: Arc::new(RwLock::new(ManualRecordingRuntimeHandle(manual))),
            rolling: Arc::new(RwLock::new(RollingRecordingRuntimeHandle(rolling))),
            jobs: Arc::default(),
            cut_lock: Arc::new(Mutex::new(())),
            accepted_cuts: Arc::default(),
            tasks: Arc::new(Mutex::new(Vec::new())),
            prune: Arc::new(Mutex::new(None)),
            process: Arc::new(RwLock::new(None)),
            cleanup_failed: Arc::new(switchy_thread::sync::atomic::AtomicBool::new(false)),
            task_panicked: Arc::new(switchy_thread::sync::atomic::AtomicBool::new(false)),
            lifecycle: Arc::new(switchy_async::sync::Mutex::new(())),
            activation_claimed: Arc::new(switchy_thread::sync::atomic::AtomicBool::new(false)),
            remove_tree: Arc::new(maintenance::remove_tree),
            capture: None,
        }
    }

    /// A rolling runtime whose failures `host` is told.
    fn rolling_runtime(
        host: &Arc<dyn RecordingHost>,
        root: &Path,
        segment_mb: usize,
        window_secs: u64,
    ) -> RecordingRuntime {
        let mut runtime =
            RecordingRuntime::new_rolling(root.to_path_buf(), segment_mb, window_secs);
        runtime.report_failures(failure_reporter(host));
        runtime
    }

    /// Feed the runtimes from the host bridge `capture` attaches to (a
    /// dynamic activation).
    fn with_capture(mut self, capture: Option<Arc<host_capture::HostCapture>>) -> Self {
        self.capture = capture;
        self
    }

    /// Wait until every event the host produced so far reached the
    /// runtimes (immediate when the host calls the sink directly).
    async fn flush_host_capture(&self) -> Result<(), PluginCommandError> {
        match &self.capture {
            Some(capture) => capture
                .flush()
                .await
                .map_err(PluginCommandError::unavailable),
            None => Ok(()),
        }
    }
    /// Bind process orchestration to this activation's host directories.
    /// Explicit plugin configuration establishes isolation opt-in; it is never
    /// inferred from an arbitrary caller-supplied path, and a normal user
    /// runtime is never mutated.
    fn bind_process(
        &self,
        native: &bmux_plugin_sdk::NativeLifecycleContext,
    ) -> Result<(), PluginCommandError> {
        let configured = native
            .plugin_settings_map
            .get("bmux.recording")
            .and_then(|settings| settings.get("process-runtime-root"))
            .and_then(|value| value.as_str());
        let runtime_dir = &native.connection.runtime_dir;
        let isolated = configured.is_some_and(|root| root == runtime_dir);
        let runtime_root = Path::new(runtime_dir).parent().map_or_else(
            || runtime_dir.clone(),
            |path| path.to_string_lossy().into_owned(),
        );
        let root = self
            .config
            .read()
            .map_err(|_| PluginCommandError::failed("recording configuration poisoned"))?
            .recordings_dir
            .clone();
        *self
            .process
            .write()
            .map_err(|_| PluginCommandError::failed("process owner poisoned"))? =
            Some(process_runtime::ProcessBinding::new(
                root,
                runtime_root,
                isolated,
                Arc::clone(&self.manual),
                self.capture.clone(),
            ));
        Ok(())
    }
    async fn activate_owner(&self) -> Result<(), PluginCommandError> {
        let _lifecycle = self.lifecycle.lock().await;
        // Claim before installing the sink or starting writers. Failed partial
        // activation remains owned until explicit successful cleanup.
        if self
            .cleanup_failed
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
            || self
                .activation_claimed
                .swap(true, switchy_thread::sync::atomic::Ordering::AcqRel)
        {
            return Err(PluginCommandError::unavailable(
                "recording active or cleanup required",
            ));
        }
        let mut prune = self
            .prune
            .lock()
            .map_err(|_| PluginCommandError::failed("recording prune lock poisoned"))?;
        if prune.is_some() {
            return Err(PluginCommandError::failed("recording already active"));
        }
        let manual = Arc::clone(
            &self
                .manual
                .read()
                .map_err(|_| PluginCommandError::failed("manual handle poisoned"))?
                .0,
        );
        let rolling = Arc::clone(
            &self
                .rolling
                .read()
                .map_err(|_| PluginCommandError::failed("rolling handle poisoned"))?
                .0,
        );
        let config = self
            .config
            .read()
            .map_err(|_| PluginCommandError::failed("recording configuration poisoned"))?;
        self.host
            .install_sink(RecordingSinkHandle::from_arc(Arc::new(DualRuntimeSink {
                manual: Arc::clone(&manual),
                rolling: Arc::clone(&rolling),
            })))
            .map_err(PluginCommandError::failed)?;
        // A dynamic activation's runtimes tell the host what they keep
        // before anything starts.
        if let Some(capture) = &self.capture {
            manual
                .lock()
                .map_err(|_| PluginCommandError::failed("manual runtime poisoned"))?
                .report_interest(capture.reporter(host_capture::MANUAL))
                .map_err(|error| PluginCommandError::failed(format!("{error:#}")))?;
            if let Some(runtime) = rolling
                .lock()
                .map_err(|_| PluginCommandError::failed("rolling runtime poisoned"))?
                .as_mut()
            {
                runtime
                    .report_interest(capture.reporter(host_capture::ROLLING))
                    .map_err(|error| PluginCommandError::failed(format!("{error:#}")))?;
            }
        }
        if let Some(options) = config.startup_recording.as_ref() {
            auto_start_manual(&manual, options)?;
        }
        // Auto-start applies only to an available selected capture runtime.
        // Standalone command hosts can carry enabled recording preferences but
        // no capture settings; preserve that distinction rather than inventing
        // a frame authority or failing unrelated recording-process commands.
        if config.rolling_auto_start && config.rolling_defaults.is_available() {
            auto_start_rolling(&rolling, &config.rolling_defaults)?;
        }
        let stop = Arc::new(switchy_async::sync::Notify::new());
        let task = rt::spawn_named(
            "recording-prune",
            prune_regularly(
                config.recordings_dir.clone(),
                config.rolling_recordings_dir.clone(),
                config.retention_days,
                Arc::clone(&self.remove_tree),
                Arc::clone(&stop),
            ),
        );
        *prune = Some(PruneWorker { stop, task });
        drop(config);
        drop(prune);
        Ok(())
    }
    /// Stop the prune task and complete admitted cut and export jobs; a
    /// panicked one marks cleanup failed and retains owner state.
    async fn drain_tasks(&self) -> Result<(), PluginCommandError> {
        let prune = self
            .prune
            .lock()
            .map_err(|_| PluginCommandError::failed("recording prune lock poisoned"))?
            .take();
        if let Some(PruneWorker { stop, task }) = prune {
            stop.notify_one();
            // Teardown may already have cancelled it; only a panic fails.
            if task.await.is_err_and(|error| error.is_panic()) {
                self.cleanup_failed
                    .store(true, switchy_thread::sync::atomic::Ordering::Release);
                return Err(PluginCommandError::failed("recording prune task panicked"));
            }
        }
        // The lifecycle host has already closed invocation admission. Complete
        // admitted exports before stopping writers; failures retain owner state.
        let tasks = std::mem::take(
            &mut *self
                .tasks
                .lock()
                .map_err(|_| PluginCommandError::failed("recording task lock poisoned"))?,
        );
        let mut task_failed = self
            .task_panicked
            .load(switchy_thread::sync::atomic::Ordering::Acquire);
        for task in tasks {
            task_failed |= task.await.is_err_and(|error| error.is_panic());
        }
        if task_failed {
            self.cleanup_failed
                .store(true, switchy_thread::sync::atomic::Ordering::Release);
            return Err(PluginCommandError::failed(
                "recording export task panicked; cleanup required",
            ));
        }
        Ok(())
    }
    async fn deactivate_owner(&self) -> Result<(), PluginCommandError> {
        let _lifecycle = self.lifecycle.lock().await;
        if self
            .cleanup_failed
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
        {
            return Err(PluginCommandError::failed(
                "recording producer failed; cleanup requires explicit recovery",
            ));
        }
        // A managed process owns its recording writer until explicit finish or
        // recovery finalization. Plugin retirement cannot truncate that work.
        {
            let manual = self
                .manual
                .read()
                .map_err(|_| PluginCommandError::failed("manual handle poisoned"))?;
            let runtime = manual
                .0
                .lock()
                .map_err(|_| PluginCommandError::failed("manual runtime poisoned"))?;
            if let Some(held) = runtime.held_recording()
                && switchy_fs::exists(Path::new(&held.path).join("process-capture"))
            {
                return Err(PluginCommandError::unavailable(
                    "recording cleanup required: managed process capture must finish explicitly",
                ));
            }
        }
        self.drain_tasks().await?;
        // Everything the host pushed reaches the writers before they stop.
        if let Some(capture) = &self.capture {
            capture.drain().await.map_err(PluginCommandError::failed)?;
        }
        // Stopping joins each writer and durably publishes its manifest.
        let manual = Arc::clone(
            &self
                .manual
                .read()
                .map_err(|_| PluginCommandError::failed("manual handle poisoned"))?
                .0,
        );
        let rolling = Arc::clone(
            &self
                .rolling
                .read()
                .map_err(|_| PluginCommandError::failed("rolling handle poisoned"))?
                .0,
        );
        author::blocking("recording-stop-writers", move || {
            // A recording that fails while it is finished was reported, and keeps what it wrote:
            // nothing is left for its owner to do.
            let stop = |runtime: &mut RecordingRuntime| {
                if runtime.held_recording().is_some()
                    && let Err(error) = runtime.stop(None)
                {
                    switchy_log::warn!("{error:#}");
                }
            };
            stop(
                &mut *manual
                    .lock()
                    .map_err(|_| PluginCommandError::failed("manual runtime poisoned"))?,
            );
            if let Some(runtime) = rolling
                .lock()
                .map_err(|_| PluginCommandError::failed("rolling runtime poisoned"))?
                .as_mut()
            {
                stop(runtime);
            }
            Ok::<(), PluginCommandError>(())
        })
        .await??;
        self.host
            .remove_sink()
            .map_err(PluginCommandError::failed)?;
        self.activation_claimed
            .store(false, switchy_thread::sync::atomic::Ordering::Release);
        Ok(())
    }
    /// The process service for one call, under that call's host authority.
    fn dispatch_process(&self, cx: &Call) -> bmux_error::Result<process_runtime::ProcessService> {
        let binding = self
            .process
            .read()
            .map_err(|_| bmux_error::err!("process owner poisoned"))?
            .clone()
            .ok_or_else(|| bmux_error::err!("process service not bound"))?;
        let host = cx
            .host()
            .cloned()
            .ok_or_else(|| bmux_error::err!("process service call carries no host services"))?;
        Ok(binding.service(host))
    }

    fn config_handle(&self) -> Arc<RwLock<RecordingPluginConfig>> {
        Arc::clone(&self.config)
    }
    pub(crate) fn current_auto_export_settings(
        &self,
        fps_override: Option<u32>,
    ) -> AutoExportSettings {
        let config_handle = self.config_handle();
        let Ok(config) = config_handle.read() else {
            return AutoExportSettings {
                enabled: false,
                output_dir: None,
                fps: fps_override.unwrap_or(24).max(1),
                scale_percent: 100,
                export: RecordingExportSettings::default(),
            };
        };
        AutoExportSettings {
            enabled: config.auto_export || config.auto_export_dir.is_some(),
            output_dir: config.auto_export_dir.clone(),
            fps: fps_override.unwrap_or(config.auto_export_fps).max(1),
            scale_percent: config.auto_export_scale_percent.max(1),
            export: config.export.clone(),
        }
    }
    fn cut_filesystem_lock(&self) -> &Mutex<()> {
        &self.cut_lock
    }
    fn handle_capture_targets(&self) -> Vec<RecordingCaptureTarget> {
        let mut targets: Vec<RecordingCaptureTarget> = Vec::new();

        let handle = self.manual_handle();
        if let Ok(guard) = handle.read()
            && let Ok(runtime) = guard.0.lock()
            && let Some((id, path)) = runtime.active_capture_target()
        {
            targets.push(RecordingCaptureTarget {
                recording_id: id,
                path: path.display().to_string(),
                rolling_window_secs: None,
            });
        }
        let handle = self.rolling_handle();
        if let Ok(guard) = handle.read()
            && let Ok(rolling) = guard.0.lock()
            && let Some(runtime) = rolling.as_ref()
            && let Some((id, path)) = runtime.active_capture_target()
        {
            targets.push(RecordingCaptureTarget {
                recording_id: id,
                path: path.display().to_string(),
                rolling_window_secs: runtime.rolling_window_secs(),
            });
        }

        targets
    }
    /// Announce a cut, then run it.
    fn announced_cut(
        &self,
        last_seconds: Option<u64>,
        name: Option<String>,
        start_epoch_ms: Option<u64>,
        end_epoch_ms: Option<u64>,
        without_input: bool,
    ) -> bmux_error::Result<RecordingSummary> {
        // Clients write what they drew before this moment, and the cut waits for it.
        let told_at_ns = switchy_time::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|now| u64::try_from(now.as_nanos()).ok())
            .unwrap_or(0);
        self.publish_recording_cut_started(
            last_seconds,
            name.clone(),
            start_epoch_ms,
            end_epoch_ms,
        );
        self.handle_cut(
            cut_window(last_seconds, start_epoch_ms, end_epoch_ms),
            name,
            without_input,
            told_at_ns,
        )
    }

    fn handle_cut(
        &self,
        window: bmux_error::Result<CutWindow>,
        name: Option<String>,
        without_input: bool,
        told_at_ns: u64,
    ) -> bmux_error::Result<RecordingSummary> {
        let window = window?;
        let config = self.config_handle();
        let cfg = config
            .read()
            .map_err(|_| bmux_error::err!("recording plugin config lock is poisoned"))?;
        let output_root = cfg.recordings_dir.clone();
        drop(cfg);

        let (mut plan, _accepted) = {
            let handle = self.rolling_handle();
            let guard = handle.read().map_err(|_| {
                bmux_error::err!("recording rolling runtime handle lock is poisoned")
            })?;
            let mut rolling = guard
                .0
                .lock()
                .map_err(|_| bmux_error::err!("recording rolling runtime lock is poisoned"))?;
            let runtime = rolling.as_mut().ok_or_else(|| {
                bmux_error::err!("recording cut requires rolling recording mode to be enabled")
            })?;
            let plan = runtime.prepare_cut(output_root, window, name, without_input)?;
            (plan, self.accepted_cuts.accept())
        };
        // Before the cut's turn: cuts that wait for each other wait for the writers together.
        plan.displays_told_at(told_at_ns);
        plan.wait_for_sources();

        let _cut_guard = self
            .cut_filesystem_lock()
            .lock()
            .map_err(|_| bmux_error::err!("recording cut filesystem lock is poisoned"))?;
        execute_recording_cut(plan)
    }
    /// Run `work` with the manual runtime locked.
    fn with_manual<T>(
        &self,
        work: impl FnOnce(&mut RecordingRuntime) -> bmux_error::Result<T>,
    ) -> bmux_error::Result<T> {
        let handle = self.manual_handle();
        let guard = handle
            .read()
            .map_err(|_| bmux_error::err!("recording runtime handle lock is poisoned"))?;
        let mut runtime = guard
            .0
            .lock()
            .map_err(|_| bmux_error::err!("recording runtime lock is poisoned"))?;
        work(&mut runtime)
    }
    // Deleting, listing and pruning hold the runtime's lock only for what the runtime knows.
    // Every output chunk takes that lock, so directories are read and removed without it.
    fn handle_delete(
        &self,
        recording_id: switchy_uuid::Uuid,
    ) -> bmux_error::Result<switchy_uuid::Uuid> {
        let root = self.with_manual(|runtime| {
            runtime.stop_before_delete(Some(recording_id))?;
            Ok(runtime.root_dir().to_path_buf())
        })?;
        let (summary, dir) = maintenance::set_aside_recording(&root, recording_id)?;
        maintenance::remove_set_aside(&dir, &*self.remove_tree)?;
        Ok(summary.id)
    }
    fn handle_delete_all(&self) -> bmux_error::Result<usize> {
        let root = self.with_manual(|runtime| {
            runtime.stop_before_delete(None)?;
            Ok(runtime.root_dir().to_path_buf())
        })?;
        maintenance::delete_all_recordings(&root, &*self.remove_tree)
    }
    fn handle_list(&self) -> bmux_error::Result<Vec<RecordingSummary>> {
        let (root, active) = self.with_manual(|runtime| {
            Ok((runtime.root_dir().to_path_buf(), runtime.status().active))
        })?;
        RecordingRuntime::list_with_active(&root, active)
    }
    fn handle_prune(&self, older_than_days: Option<u64>) -> bmux_error::Result<usize> {
        let (root, retention_days) = self.with_manual(|runtime| {
            Ok((runtime.root_dir().to_path_buf(), runtime.retention_days()))
        })?;
        maintenance::prune_recordings(
            &root,
            older_than_days.unwrap_or(retention_days),
            &*self.remove_tree,
        )
    }
    /// The answer of an operation that has no error to answer with.
    fn or_logged<T: Default>(operation: &str, result: bmux_error::Result<T>) -> T {
        result.unwrap_or_else(|error| {
            switchy_log::warn!(error = %format!("{error:#}"), "recording {operation} failed");
            T::default()
        })
    }
    fn handle_rolling_clear(&self, restart_if_active: bool) -> RecordingRollingClearReport {
        let config = self.config_handle();
        let Ok(cfg) = config.read() else {
            return empty_clear_report();
        };
        let root = cfg.rolling_recordings_dir.clone();
        let segment_mb = cfg.rolling_segment_mb;
        let defaults = cfg.rolling_defaults.clone();
        drop(cfg);

        let usage_before = collect_rolling_usage(&root).unwrap_or_default();

        // Stop the active rolling recording if any; capture enough state
        // to restart it after clearing.
        let (was_active, stopped_recording_id, restart_settings, restart_name) = {
            let handle = self.rolling_handle();
            let Ok(guard) = handle.read() else {
                return clear_report_response(&root, false, false, None, None, &usage_before);
            };
            let mut rolling = loop {
                let Ok(rolling) = guard.0.lock() else {
                    return clear_report_response(&root, false, false, None, None, &usage_before);
                };
                if !self.accepted_cuts.any() {
                    break rolling;
                }
                // Recording goes on while the cuts finish.
                drop(rolling);
                self.accepted_cuts.wait_until_done();
            };
            let Some(runtime) = rolling.as_mut() else {
                return clear_report_response(&root, false, false, None, None, &usage_before);
            };
            // One that failed is cleared and started again as well.
            let Some(active) = runtime.held_recording() else {
                return clear_report_response(&root, false, false, None, None, &usage_before);
            };
            let name = active.name.clone();
            let settings = RollingRecordingSettings {
                window_secs: runtime
                    .rolling_window_secs()
                    .unwrap_or(defaults.window_secs),
                event_kinds: active.event_kinds.clone(),
            };
            let stopped_id = runtime.stop(None).ok().map(|summary| summary.id);
            (true, stopped_id, Some(settings), name)
        };

        {
            let Ok(_cut_guard) = self.cut_filesystem_lock().lock() else {
                return empty_clear_report();
            };
            if clear_rolling_root(&root).is_err() {
                return empty_clear_report();
            }
        }

        let (restarted, restarted_recording) = if restart_if_active && was_active {
            let settings = restart_settings.unwrap_or_else(|| defaults.clone());
            if settings.is_available() {
                let recording =
                    self.try_restart_rolling(&root, segment_mb, &settings, restart_name);
                match recording {
                    Some(rec) => (true, Some(rec)),
                    None => (false, None),
                }
            } else {
                (false, None)
            }
        } else {
            (false, None)
        };

        clear_report_response(
            &root,
            was_active,
            restarted,
            stopped_recording_id,
            restarted_recording,
            &usage_before,
        )
    }
    fn handle_rolling_start(
        &self,
        options: RecordingRollingStartOptions,
    ) -> Option<RecordingSummary> {
        let config = self.config_handle();
        let Ok(cfg) = config.read() else {
            return None;
        };
        let resolved = apply_rolling_start_options(&cfg.rolling_defaults, &options);
        let rolling_dir = cfg.rolling_recordings_dir.clone();
        let segment_mb = cfg.rolling_segment_mb;
        drop(cfg);

        if !resolved.is_available() {
            return None;
        }

        let options_empty = rolling_start_options_is_empty(&options);
        let handle = self.rolling_handle();
        let Ok(guard) = handle.read() else {
            return None;
        };
        // A run that failed or was stopped goes first: it may fill the disk the new one needs.
        // Its files are removed without the lock every output chunk takes, and once the cuts
        // accepted before have what they need of it.
        loop {
            let Ok(mut rolling) = guard.0.lock() else {
                return None;
            };
            let Some(runtime) = rolling.as_mut() else {
                break;
            };
            if let Some(active) = runtime.status().active {
                return options_empty.then_some(active);
            }
            if self.accepted_cuts.any() {
                drop(rolling);
                self.accepted_cuts.wait_until_done();
                continue;
            }
            if runtime.failure().is_some() {
                // The failure was reported when it happened.
                drop(runtime.stop(None));
            }
            break;
        }
        maintenance::remove_ended_runs(&rolling_dir, &*self.remove_tree);

        let Ok(mut rolling) = guard.0.lock() else {
            return None;
        };
        let runtime = rolling.get_or_insert_with(|| {
            self.new_rolling_runtime(&rolling_dir, segment_mb, resolved.window_secs)
        });

        if let Some(active) = runtime.status().active {
            if options_empty {
                return Some(active);
            }
            return None;
        }

        runtime.set_rolling_window_secs(resolved.window_secs);

        let Ok(recording) = runtime.start(
            None,
            resolved.capture_input(),
            options.name,
            RecordingProfile::Full,
            resolved.event_kinds.clone(),
        ) else {
            return None;
        };

        Some(recording)
    }
    fn handle_rolling_status(&self) -> RecordingRollingStatus {
        let config = self.config_handle();
        let Ok(cfg) = config.read() else {
            return empty_rolling_status(String::new());
        };
        let root_path = cfg.rolling_recordings_dir.display().to_string();
        let defaults = cfg.rolling_defaults.clone();
        drop(cfg);

        let usage = collect_rolling_usage(Path::new(&root_path)).unwrap_or_default();

        let handle = self.rolling_handle();
        let (active, rolling_window_secs, event_kinds) = (|| {
            let guard = handle.read().ok()?;
            let rolling = guard.0.lock().ok()?;
            let runtime = rolling.as_ref()?;
            let status = runtime.status();
            let window = runtime.rolling_window_secs();
            let kinds = status.active.as_ref().map_or_else(
                || defaults.event_kinds.clone(),
                |summary| summary.event_kinds.clone(),
            );
            Some((status.active, window, kinds))
        })()
        .unwrap_or((None, None, defaults.event_kinds.clone()));

        RecordingRollingStatus {
            root_path,
            auto_start: defaults.is_available(),
            available: defaults.is_available(),
            active,
            rolling_window_secs: rolling_window_secs.or(Some(defaults.window_secs)),
            event_kinds,
            usage,
        }
    }
    fn handle_rolling_stop(&self) -> Result<switchy_uuid::Uuid, recording_types::RecordingError> {
        let handle = self.rolling_handle();
        let guard = handle
            .read()
            .map_err(|_| recording_types::RecordingError::Unavailable)?;
        let mut rolling = guard
            .0
            .lock()
            .map_err(|_| recording_types::RecordingError::Unavailable)?;
        let runtime = rolling
            .as_mut()
            .ok_or(recording_types::RecordingError::NoActive)?;
        stop_held_recording(runtime, None).map(|summary| summary.id)
    }
    /// The failed recordings the runtimes still hold.
    fn handle_failures(&self) -> Vec<recording_failure_events_v1::RecordingFailure> {
        let mut failures = Vec::new();
        if let Ok(guard) = self.manual_handle().read()
            && let Ok(runtime) = guard.0.lock()
        {
            failures.extend(runtime.failure().map(generated_failure));
        }
        if let Ok(guard) = self.rolling_handle().read()
            && let Ok(runtime) = guard.0.lock()
            && let Some(runtime) = runtime.as_ref()
        {
            failures.extend(runtime.failure().map(generated_failure));
        }
        failures
    }
    fn handle_start(
        &self,
        session_id: Option<switchy_uuid::Uuid>,
        capture_input: bool,
        name: Option<String>,
        profile: Option<RecordingProfile>,
        event_kinds: Option<Vec<RecordingEventKind>>,
    ) -> Option<RecordingSummary> {
        let handle = self.manual_handle();
        let guard = handle.read().ok()?;
        let mut runtime = guard.0.lock().ok()?;

        let profile = profile.unwrap_or(RecordingProfile::Full);
        let event_kinds = event_kinds.unwrap_or_else(default_event_kinds);
        runtime
            .start(session_id, capture_input, name, profile, event_kinds)
            .ok()
    }
    fn handle_status(&self) -> RecordingStatus {
        let handle = self.manual_handle();
        let Ok(guard) = handle.read() else {
            return empty_status();
        };
        let Ok(runtime) = guard.0.lock() else {
            return empty_status();
        };
        runtime.status()
    }
    fn handle_stop(
        &self,
        recording_id: Option<switchy_uuid::Uuid>,
    ) -> Result<RecordingSummary, recording_types::RecordingError> {
        let handle = self.manual_handle();
        let guard = handle
            .read()
            .map_err(|_| recording_types::RecordingError::Unavailable)?;
        let mut runtime = guard
            .0
            .lock()
            .map_err(|_| recording_types::RecordingError::Unavailable)?;
        stop_held_recording(&mut runtime, recording_id)
    }
    fn handle_write_custom_event(
        &self,
        session_id: Option<switchy_uuid::Uuid>,
        pane_id: Option<switchy_uuid::Uuid>,
        source: String,
        name: String,
        payload: Vec<u8>,
    ) -> bool {
        let payload = RecordingPayload::Custom {
            source,
            name,
            payload,
        };
        let meta = RecordMeta {
            session_id,
            pane_id,
            client_id: None,
        };

        let mut accepted = false;
        let handle = self.manual_handle();
        if let Ok(guard) = handle.read()
            && let Ok(runtime) = guard.0.lock()
            && let Ok(recorded) = runtime.record(RecordingEventKind::Custom, payload.clone(), meta)
        {
            accepted |= recorded;
        }
        let handle = self.rolling_handle();
        if let Ok(guard) = handle.read()
            && let Ok(rolling) = guard.0.lock()
            && let Some(runtime) = rolling.as_ref()
            && let Ok(recorded) = runtime.record(RecordingEventKind::Custom, payload, meta)
        {
            accepted |= recorded;
        }

        accepted
    }
    fn manual_handle(&self) -> Arc<RwLock<ManualRecordingRuntimeHandle>> {
        Arc::clone(&self.manual)
    }
    fn maybe_auto_export_stopped_recording(&self, summary: &RecordingSummary) {
        let export_settings = self.current_auto_export_settings(None);
        if !export_settings.enabled {
            switchy_log::info!(recording_id = %summary.id, "recording stop auto-export disabled");
            return;
        }

        let recording_dir = PathBuf::from(&summary.path);
        let output_path = auto_export_output_path(
            &recording_dir,
            export_settings.output_dir.as_deref(),
            summary.id,
            export_settings.export.format,
        );
        let output = output_path.to_string_lossy().to_string();
        switchy_log::info!(
            recording_id = %summary.id,
            output_path = %output,
            fps = export_settings.fps,
            "recording stop auto-export starting"
        );
        self.publish_recording_export_started(summary.id, output.clone());
        match export::export_recording(
            &recording_dir,
            summary.id,
            &output,
            export_settings.fps,
            export_settings.scale_percent,
            &export_settings.export,
        ) {
            Ok(written) => {
                let output = written.to_string_lossy().to_string();
                switchy_log::info!(
                    recording_id = %summary.id,
                    output_path = %output,
                    "recording stop auto-export completed"
                );
                self.publish_recording_export_completed(summary.id, output);
            }
            Err(error) => {
                let reason = error.to_string();
                switchy_log::warn!(
                    recording_id = %summary.id,
                    output_path = %output,
                    error = %reason,
                    "recording stop auto-export failed"
                );
                self.publish_recording_export_failed(summary.id, output, reason);
            }
        }
    }
    fn publish_recording_cut_completed(&self, summary: &RecordingSummary) {
        let _ = self
            .host
            .publish(recording_events::RecordingEvent::CutCompleted {
                summary: summary.clone().into(),
            });
    }
    fn publish_recording_cut_failed(&self, reason: String) {
        let _ = self
            .host
            .publish(recording_events::RecordingEvent::CutFailed { reason });
    }
    fn publish_recording_cut_started(
        &self,
        last_seconds: Option<u64>,
        name: Option<String>,
        start_epoch_ms: Option<u64>,
        end_epoch_ms: Option<u64>,
    ) {
        let _ = self
            .host
            .publish(recording_events::RecordingEvent::CutStarted {
                last_seconds,
                name,
                start_epoch_ms,
                end_epoch_ms,
            });
    }
    pub(crate) fn publish_recording_export_completed(
        &self,
        recording_id: switchy_uuid::Uuid,
        output_path: String,
    ) {
        let _ = self
            .host
            .publish(recording_events::RecordingEvent::ExportCompleted {
                recording_id,
                output_path,
            });
    }
    pub(crate) fn publish_recording_export_failed(
        &self,
        recording_id: switchy_uuid::Uuid,
        output_path: String,
        reason: String,
    ) {
        let _ = self
            .host
            .publish(recording_events::RecordingEvent::ExportFailed {
                recording_id,
                output_path,
                reason,
            });
    }
    pub(crate) fn publish_recording_export_started(
        &self,
        recording_id: switchy_uuid::Uuid,
        output_path: String,
    ) {
        let _ = self
            .host
            .publish(recording_events::RecordingEvent::ExportStarted {
                recording_id,
                output_path,
            });
    }
    fn publish_recording_job_updated(&self, job: &recording_types::RecordingJob) {
        let _ = self
            .host
            .publish(recording_events::RecordingEvent::JobUpdated { job: job.clone() });
    }
    fn publish_recording_started(
        &self,
        recording: &RecordingSummary,
        rolling_window_secs: Option<u64>,
    ) {
        let target = recording_types::RecordingCaptureTarget {
            recording_id: recording.id,
            path: recording.path.clone(),
            rolling_window_secs,
        };
        let _ = self
            .host
            .publish(recording_events::RecordingEvent::Started { target });
    }
    fn publish_recording_stopped(&self, recording_id: switchy_uuid::Uuid) {
        let _ = self
            .host
            .publish(recording_events::RecordingEvent::Stopped { recording_id });
    }
    fn recording_capture_targets_generated(&self) -> Vec<recording_types::RecordingCaptureTarget> {
        self.handle_capture_targets()
            .into_iter()
            .map(Into::into)
            .collect()
    }
    fn recording_cut_generated(
        &self,
        req: CutRequest,
    ) -> Result<recording_types::RecordingSummary, recording_types::RecordingError> {
        match self.announced_cut(
            req.last_seconds,
            req.name,
            req.start_epoch_ms,
            req.end_epoch_ms,
            req.without_input.unwrap_or(false),
        ) {
            Ok(summary) => {
                self.publish_recording_cut_completed(&summary);
                Ok(summary.into())
            }
            Err(error) => {
                let reason = error.to_string();
                self.publish_recording_cut_failed(reason.clone());
                Err(generated_failed(reason))
            }
        }
    }
    fn recording_delete_all_generated(&self) -> u64 {
        u64::try_from(Self::or_logged("delete-all", self.handle_delete_all())).unwrap_or(u64::MAX)
    }
    fn recording_delete_generated(
        &self,
        recording_id: switchy_uuid::Uuid,
    ) -> Result<switchy_uuid::Uuid, recording_types::RecordingError> {
        self.handle_delete(recording_id)
            .map_err(|error| generated_failed(format!("{error:#}")))
    }
    fn recording_job_status_generated(
        &self,
        job_id: switchy_uuid::Uuid,
    ) -> Result<recording_types::RecordingJob, String> {
        self.recording_jobs()
            .get(job_id, Instant::now())
            .ok_or_else(|| {
                format!(
                    "no recording job {job_id}: it finished a while ago and its outcome is no \
                     longer kept, or it never existed. `bmux recording list` shows the \
                     recordings that cuts made"
                )
            })
    }
    /// The jobs. Nothing that holds them can leave them half changed.
    fn recording_jobs(&self) -> switchy_thread::sync::MutexGuard<'_, jobs::JobBook> {
        self.jobs
            .lock()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
    }
    fn recording_list_generated(&self) -> Vec<recording_types::RecordingSummary> {
        Self::or_logged("list", self.handle_list())
            .into_iter()
            .map(Into::into)
            .collect()
    }
    fn recording_list_jobs_generated(&self) -> Vec<recording_types::RecordingJob> {
        self.recording_jobs().list(Instant::now())
    }
    fn recording_prune_generated(&self, older_than_days: Option<u64>) -> u64 {
        u64::try_from(Self::or_logged("prune", self.handle_prune(older_than_days)))
            .unwrap_or(u64::MAX)
    }
    fn recording_queue_cut_generated(
        &self,
        req: QueueCutRequest,
    ) -> Result<recording_types::RecordingJob, recording_types::RecordingError> {
        // Validate preconditions synchronously so the caller gets fast failure when
        // the plugin state is unavailable.
        let config_handle = Some(Arc::clone(&self.config))
            .ok_or_else(|| generated_failed("recording plugin config is unavailable"))?;
        if config_handle.read().is_err() {
            return Err(generated_failed("recording plugin config lock is poisoned"));
        }

        let rolling_handle = self.rolling_handle();
        let guard = rolling_handle
            .read()
            .map_err(|_| generated_failed("recording rolling runtime handle lock is poisoned"))?;
        let rolling = guard
            .0
            .lock()
            .map_err(|_| generated_failed("recording rolling runtime lock is poisoned"))?;
        let runtime = rolling.as_ref().ok_or_else(|| {
            generated_failed("recording cut requires rolling recording mode to be enabled")
        })?;
        // What a rolling recording that failed wrote before can still be cut.
        let has_active = runtime.held_recording().is_some();
        // Counted from here on, so that nothing clears the recording before the job cuts it.
        let accepted = self.accepted_cuts.accept();
        let _ = runtime;
        drop(rolling);
        drop(guard);
        drop(rolling_handle);

        if !has_active {
            return Err(generated_failed(
                "no active rolling recording available for cut",
            ));
        }

        if self
            .task_panicked
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
        {
            return Err(generated_failed("prior recording task panicked"));
        }
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| generated_failed("recording tasks poisoned"))?;
        tasks.retain(|task| !task.is_finished());
        if tasks.len() >= MAX_RECORDING_TASKS {
            return Err(generated_failed("recording task limit reached"));
        }
        let job = new_recording_job(recording_types::RecordingJobKind::Cut);
        self.upsert_recording_job(job.clone());
        self.publish_recording_job_updated(&job);
        let job_id = job.id;
        let owner = self.clone();
        // Cutting and exporting are file and CPU work: the host's blocking
        // pool runs them, owned by this activation.
        tasks.push(rt::spawn_blocking_named("recording-cut-job", move || {
            let run =
                std::panic::AssertUnwindSafe(|| owner.run_queued_cut_job(job_id, req, accepted));
            if std::panic::catch_unwind(run).is_err() {
                owner
                    .task_panicked
                    .store(true, switchy_thread::sync::atomic::Ordering::Release);
            }
        }));

        Ok(job)
    }
    fn recording_rolling_clear_generated(
        &self,
        restart_if_active: bool,
    ) -> recording_types::RecordingRollingClearReport {
        let report = self.handle_rolling_clear(restart_if_active);
        if let Some(recording_id) = report.stopped_recording_id {
            self.publish_recording_stopped(recording_id);
        }
        if let Some(recording) = report.restarted_recording.as_ref() {
            self.publish_recording_started(
                recording,
                self.handle_rolling_status().rolling_window_secs,
            );
        }
        report.into()
    }
    fn recording_rolling_start_generated(
        &self,
        options: recording_types::RecordingRollingStartOptions,
    ) -> Result<recording_types::RecordingSummary, recording_types::RecordingError> {
        refuse_request_kinds(options.event_kinds.as_deref())?;
        let recording = self
            .handle_rolling_start(options.into())
            .ok_or(recording_types::RecordingError::Unavailable)?;
        self.publish_recording_started(
            &recording,
            self.handle_rolling_status().rolling_window_secs,
        );
        Ok(recording.into())
    }
    fn recording_rolling_status_generated(&self) -> recording_types::RecordingRollingStatus {
        self.handle_rolling_status().into()
    }
    fn recording_rolling_stop_generated(
        &self,
    ) -> Result<switchy_uuid::Uuid, recording_types::RecordingError> {
        let recording_id = self.handle_rolling_stop()?;
        self.publish_recording_stopped(recording_id);
        Ok(recording_id)
    }
    fn recording_start_generated(
        &self,
        req: StartRequest,
    ) -> Result<recording_types::RecordingSummary, recording_types::RecordingError> {
        refuse_request_kinds(req.event_kinds.as_deref())?;
        let recording = self
            .handle_start(
                req.session_id,
                req.capture_input,
                req.name,
                req.profile.map(Into::into),
                req.event_kinds
                    .map(|kinds| kinds.into_iter().map(Into::into).collect()),
            )
            .ok_or_else(|| generated_failed("recording start failed"))?;
        self.publish_recording_started(&recording, None);
        Ok(recording.into())
    }
    fn recording_status_generated(&self) -> recording_types::RecordingStatus {
        self.handle_status().into()
    }
    fn recording_stop_generated(
        &self,
        recording_id: Option<switchy_uuid::Uuid>,
    ) -> Result<switchy_uuid::Uuid, recording_types::RecordingError> {
        let summary = self.handle_stop(recording_id)?;
        let recording_id = summary.id;
        self.publish_recording_stopped(recording_id);
        self.maybe_auto_export_stopped_recording(&summary);
        Ok(recording_id)
    }
    fn recording_write_custom_event_generated(
        &self,
        req: WriteCustomEventRequest,
    ) -> Result<(), recording_types::RecordingError> {
        if self.handle_write_custom_event(
            req.session_id,
            req.pane_id,
            req.source,
            req.name,
            req.payload,
        ) {
            Ok(())
        } else {
            Err(generated_failed("custom recording event was not accepted"))
        }
    }
    pub(crate) fn recordings_root_for_command(
        &self,
        _context: &NativeCommandContext,
    ) -> std::result::Result<PathBuf, PluginCommandError> {
        Ok(self
            .config
            .read()
            .map_err(|_| PluginCommandError::failed("recording plugin config lock is poisoned"))?
            .recordings_dir
            .clone())
    }
    fn rolling_handle(&self) -> Arc<RwLock<RollingRecordingRuntimeHandle>> {
        Arc::clone(&self.rolling)
    }
    fn run_queued_cut_job(
        &self,
        job_id: switchy_uuid::Uuid,
        req: QueueCutRequest,
        accepted: AcceptedCut,
    ) {
        let cutting = self.update_recording_job(job_id, |job| {
            job.status = recording_types::RecordingJobStatus::Cutting;
        });
        self.publish_recording_job_updated(&cutting);

        let cut = self.announced_cut(
            req.last_seconds,
            req.name,
            req.start_epoch_ms,
            req.end_epoch_ms,
            req.without_input.unwrap_or(false),
        );
        // Exporting reads the cut, and not the rolling recording.
        drop(accepted);
        let summary = match cut {
            Ok(summary) => summary,
            Err(error) => {
                let reason = error.to_string();
                let failed = self.update_recording_job(job_id, |job| {
                    job.status = recording_types::RecordingJobStatus::Failed;
                    job.error = Some(reason.clone());
                });
                self.publish_recording_job_updated(&failed);
                self.publish_recording_cut_failed(reason);
                return;
            }
        };

        self.publish_recording_cut_completed(&summary);
        let cut_completed = self.update_recording_job(job_id, |job| {
            job.status = recording_types::RecordingJobStatus::CutCompleted;
            job.recording_id = Some(summary.id);
            job.recording_path = Some(summary.path.clone());
        });
        self.publish_recording_job_updated(&cut_completed);

        self.export_queued_cut(job_id, &summary, req.export_fps);
    }
    fn export_queued_cut(
        &self,
        job_id: switchy_uuid::Uuid,
        summary: &RecordingSummary,
        fps: Option<u32>,
    ) {
        let export_settings = self.current_auto_export_settings(fps);
        if !export_settings.enabled {
            switchy_log::info!(
                job_id = %job_id,
                recording_id = %summary.id,
                "recording cut auto-export disabled"
            );
            let completed = self.update_recording_job(job_id, |job| {
                job.status = recording_types::RecordingJobStatus::Completed;
            });
            self.publish_recording_job_updated(&completed);
            return;
        }

        let recording_dir = PathBuf::from(&summary.path);
        let output_path = auto_export_output_path(
            &recording_dir,
            export_settings.output_dir.as_deref(),
            summary.id,
            export_settings.export.format,
        );
        let output = output_path.to_string_lossy().to_string();
        switchy_log::info!(
            job_id = %job_id,
            recording_id = %summary.id,
            output_path = %output,
            fps = export_settings.fps,
            "recording cut auto-export starting"
        );
        self.publish_recording_export_started(summary.id, output.clone());
        let exporting = self.update_recording_job(job_id, |job| {
            job.status = recording_types::RecordingJobStatus::Exporting;
            job.export_output_path = Some(output.clone());
        });
        self.publish_recording_job_updated(&exporting);

        match export::export_recording(
            &recording_dir,
            summary.id,
            &output,
            export_settings.fps,
            export_settings.scale_percent,
            &export_settings.export,
        ) {
            Ok(written) => {
                let output = written.to_string_lossy().to_string();
                switchy_log::info!(
                    job_id = %job_id,
                    recording_id = %summary.id,
                    output_path = %output,
                    "recording cut auto-export completed"
                );
                self.publish_recording_export_completed(summary.id, output.clone());
                let completed = self.update_recording_job(job_id, |job| {
                    job.status = recording_types::RecordingJobStatus::Completed;
                    // A GIF where a video could not be encoded.
                    job.export_output_path = Some(output);
                });
                self.publish_recording_job_updated(&completed);
            }
            Err(error) => {
                let reason = error.to_string();
                switchy_log::warn!(
                    job_id = %job_id,
                    recording_id = %summary.id,
                    output_path = %output,
                    error = %reason,
                    "recording cut auto-export failed"
                );
                self.publish_recording_export_failed(summary.id, output, reason.clone());
                let failed = self.update_recording_job(job_id, |job| {
                    job.status = recording_types::RecordingJobStatus::Failed;
                    job.error = Some(reason);
                });
                self.publish_recording_job_updated(&failed);
            }
        }
    }
    fn run_recording_cut_command_queued(
        &self,
        cx: &Call,
        context: &NativeCommandContext,
    ) -> std::result::Result<i32, PluginCommandError> {
        let last_seconds = parse_u64_option(&context.arguments, "last-seconds");
        let start_epoch_ms = parse_u64_option(&context.arguments, "start-epoch-ms");
        let end_epoch_ms = parse_u64_option(&context.arguments, "end-epoch-ms");
        let export_fps = parse_u32_option(&context.arguments, "export-fps");
        let name = parse_string_option(&context.arguments, "name");
        switchy_log::info!(
            invocation_source = ?context.invocation_source,
            ?last_seconds,
            ?export_fps,
            name = ?name,
            "recording cut enqueue requested"
        );

        let job = self
            .recording_queue_cut_generated(QueueCutRequest {
                last_seconds,
                name,
                export_fps,
                start_epoch_ms,
                end_epoch_ms,
                without_input: Some(context.arguments.iter().any(|arg| arg == "--without-input")),
            })
            .map_err(|error| {
                switchy_log::warn!(?error, "recording cut queue failed");
                PluginCommandError::failed(format!("failed queueing recording cut: {error:?}"))
            })?;

        switchy_log::info!(job_id = %job.id, status = ?job.status, "recording cut queued");
        cx.set_status_message(format!("recording cut queued: {}", job.id));
        Ok(0)
    }
    async fn run_recording_export_command(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> std::result::Result<i32, PluginCommandError> {
        let recording_id = first_positional_argument(&context.arguments).ok_or_else(|| {
            PluginCommandError::failed("recording export requires a recording id")
        })?;
        let format = parse_string_option(&context.arguments, "format")
            .map(|format| parse_export_format(&format))
            .transpose()?;
        let output = parse_string_option(&context.arguments, "output").ok_or_else(|| {
            PluginCommandError::failed("recording export requires --output <PATH>")
        })?;
        let fps = parse_u32_option(&context.arguments, "fps")
            .unwrap_or(24)
            .max(1);
        let recordings_root = self.recordings_root_for_command(&context)?;
        let AutoExportSettings {
            scale_percent,
            export: mut settings,
            ..
        } = self.current_auto_export_settings(None);
        // What was asked for here goes before the configured default.
        if let Some(format) = format.or_else(|| export::named_format(&output)) {
            settings.format = format;
        }
        let written = author::blocking("recording-export", move || {
            export::export_recording_from_root(
                &recordings_root,
                &recording_id,
                &output,
                fps,
                scale_percent,
                &settings,
            )
        })
        .await?
        .map_err(|error| PluginCommandError::failed(format!("recording export failed: {error}")))?;
        cx.set_status_message(format!("recording export complete: {}", written.display()));
        Ok(0)
    }
    /// A rolling runtime for one started while this activation runs: its failures are reported,
    /// and a dynamic activation's host learns what it keeps.
    fn new_rolling_runtime(
        &self,
        root: &Path,
        segment_mb: usize,
        window_secs: u64,
    ) -> RecordingRuntime {
        let mut runtime = Self::rolling_runtime(&self.host, root, segment_mb, window_secs);
        if let Some(capture) = &self.capture
            && let Err(error) = runtime.report_interest(capture.reporter(host_capture::ROLLING))
        {
            switchy_log::warn!("{error:#}");
        }
        runtime
    }
    fn try_restart_rolling(
        &self,
        root: &Path,
        segment_mb: usize,
        settings: &RollingRecordingSettings,
        name: Option<String>,
    ) -> Option<RecordingSummary> {
        let handle = self.rolling_handle();
        let guard = handle.read().ok()?;
        let mut rolling = guard.0.lock().ok()?;
        let runtime = rolling.get_or_insert_with(|| {
            self.new_rolling_runtime(root, segment_mb, settings.window_secs)
        });
        runtime.set_rolling_window_secs(settings.window_secs);
        runtime
            .start(
                None,
                settings.capture_input(),
                name,
                RecordingProfile::Full,
                settings.event_kinds.clone(),
            )
            .ok()
    }
    fn update_recording_job(
        &self,
        job_id: switchy_uuid::Uuid,
        update: impl FnOnce(&mut recording_types::RecordingJob),
    ) -> recording_types::RecordingJob {
        let now = Instant::now();
        let mut jobs = self.recording_jobs();
        let mut job = jobs.get(job_id, now).unwrap_or_else(|| {
            let mut job = new_recording_job(recording_types::RecordingJobKind::Cut);
            job.id = job_id;
            job
        });
        update(&mut job);
        jobs.put(job.clone(), now);
        job
    }
    fn upsert_recording_job(&self, job: recording_types::RecordingJob) {
        self.recording_jobs().put(job, Instant::now());
    }
}
fn should_queue_recording_cut_for_non_cli(context: &NativeCommandContext) -> bool {
    context.command == "recording-cut" && !context.invocation_source.is_cli()
}

fn parse_export_format(
    format: &str,
) -> std::result::Result<RecordingExportFormat, PluginCommandError> {
    match format {
        "auto" => Ok(RecordingExportFormat::Auto),
        "gif" => Ok(RecordingExportFormat::Gif),
        "mp4" => Ok(RecordingExportFormat::Mp4),
        "webm" => Ok(RecordingExportFormat::Webm),
        "asciicast" => Ok(RecordingExportFormat::Asciicast),
        _ => Err(PluginCommandError::failed(format!(
            "unsupported recording export format '{format}'; use auto, gif, mp4, webm or asciicast"
        ))),
    }
}

fn reject_unsupported_recording_export_args(
    arguments: &[String],
    asciicast: bool,
) -> std::result::Result<(), PluginCommandError> {
    let supported: &[&str] = if asciicast {
        &["format", "output", "pane", "size", "view-client"]
    } else {
        &["format", "output", "fps"]
    };
    for argument in arguments {
        let Some(flag) = argument.strip_prefix("--") else {
            continue;
        };
        let name = flag.split_once('=').map_or(flag, |(name, _)| name);
        if !supported.contains(&name) {
            return Err(PluginCommandError::failed(format!(
                "unsupported recording export option '--{name}'; bmux.recording currently supports --format auto|gif|mp4|webm|asciicast and --output, with --fps for images and video, and --pane, --size and --view-client for asciicast"
            )));
        }
    }
    Ok(())
}

fn first_positional_argument(arguments: &[String]) -> Option<String> {
    let mut iter = arguments.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            return iter.next().cloned();
        }
        if arg.starts_with("--") {
            let _ = iter.next();
            continue;
        }
        return Some(arg.clone());
    }
    None
}

fn parse_u64_option(arguments: &[String], long_name: &str) -> Option<u64> {
    let long_flag = format!("--{long_name}");
    let mut iter = arguments.iter();
    while let Some(arg) = iter.next() {
        if arg == &long_flag
            && let Some(value) = iter.next()
            && let Ok(value) = value.parse::<u64>()
        {
            return Some(value);
        }
    }
    None
}

fn parse_u32_option(arguments: &[String], long_name: &str) -> Option<u32> {
    parse_u64_option(arguments, long_name).and_then(|value| u32::try_from(value).ok())
}

fn parse_string_option(arguments: &[String], long_name: &str) -> Option<String> {
    let long_flag = format!("--{long_name}");
    let mut iter = arguments.iter();
    while let Some(arg) = iter.next() {
        if arg == &long_flag {
            return iter.next().cloned();
        }
    }
    None
}

/// Publish a recording's failure, and that it stopped.
fn failure_reporter(host: &Arc<dyn RecordingHost>) -> FailureReporter {
    let host = Arc::clone(host);
    FailureReporter::new(move |failure| {
        let failed = recording_failure_events_v1::FailureEvent::Failed {
            failure: generated_failure(failure),
        };
        let stopped = recording_events::RecordingEvent::Stopped {
            recording_id: failure.recording_id,
        };
        if let Err(error) = host
            .publish_failure(failed)
            .and_then(|()| host.publish(stopped))
        {
            switchy_log::warn!(%error, "failed publishing a recording failure");
        }
    })
}

fn generated_failure(failure: &RecordingFailure) -> recording_failure_events_v1::RecordingFailure {
    recording_failure_events_v1::RecordingFailure {
        recording_id: failure.recording_id,
        path: failure.path.display().to_string(),
        rolling: failure.rolling,
        reason: failure.reason.clone(),
        failed_epoch_ms: failure.failed_epoch_ms,
    }
}

/// Stop the recording `runtime` holds. One that failed answers with why, once.
fn stop_held_recording(
    runtime: &mut RecordingRuntime,
    recording_id: Option<switchy_uuid::Uuid>,
) -> Result<RecordingSummary, recording_types::RecordingError> {
    if runtime
        .held_recording()
        .is_none_or(|held| recording_id.is_some_and(|id| id != held.id))
    {
        return Err(recording_types::RecordingError::NoActive);
    }
    runtime
        .stop(recording_id)
        .map_err(|error| generated_failed(format!("{error:#}")))
}

fn auto_start_manual(
    manual_runtime: &Arc<Mutex<RecordingRuntime>>,
    options: &ManualRecordingStartOptions,
) -> Result<(), PluginCommandError> {
    let mut runtime = manual_runtime
        .lock()
        .map_err(|_| PluginCommandError::failed("manual recording runtime poisoned"))?;
    if runtime.status().active.is_some() {
        return Err(PluginCommandError::failed(
            "manual recording already active",
        ));
    }
    runtime
        .start(
            None,
            options.capture_input,
            options.name.clone(),
            options.profile.unwrap_or(RecordingProfile::Full),
            options
                .event_kinds
                .clone()
                .unwrap_or_else(default_event_kinds),
        )
        .map_err(|error| PluginCommandError::failed(format!("{error:#}")))?;
    Ok(())
}
fn auto_start_rolling(
    rolling_runtime: &Arc<Mutex<Option<RecordingRuntime>>>,
    settings: &RollingRecordingSettings,
) -> Result<(), PluginCommandError> {
    let mut guard = rolling_runtime
        .lock()
        .map_err(|_| PluginCommandError::failed("rolling recording runtime poisoned"))?;
    let runtime = guard.as_mut().ok_or_else(|| {
        PluginCommandError::unavailable(
            "rolling recording requested without available capture settings",
        )
    })?;
    if runtime.status().active.is_some() {
        return Err(PluginCommandError::failed(
            "rolling recording already active",
        ));
    }
    runtime
        .start(
            None,
            settings.capture_input(),
            None,
            RecordingProfile::Full,
            settings.event_kinds.clone(),
        )
        .map_err(|error| PluginCommandError::failed(format!("{error:#}")))?;
    Ok(())
}

fn generated_failed(reason: impl Into<String>) -> recording_types::RecordingError {
    recording_types::RecordingError::Failed {
        reason: reason.into(),
    }
}

pub(crate) fn recording_error_message(error: &recording_types::RecordingError) -> String {
    match error {
        recording_types::RecordingError::NoActive => "no active recording".to_string(),
        recording_types::RecordingError::Unavailable => "recording unavailable".to_string(),
        recording_types::RecordingError::Failed { reason } => reason.clone(),
    }
}

fn new_recording_job(kind: recording_types::RecordingJobKind) -> recording_types::RecordingJob {
    recording_types::RecordingJob {
        id: durable::new_id(),
        kind,
        status: recording_types::RecordingJobStatus::Queued,
        recording_id: None,
        recording_path: None,
        export_output_path: None,
        error: None,
    }
}

pub(crate) struct AutoExportSettings {
    pub(crate) enabled: bool,
    pub(crate) output_dir: Option<PathBuf>,
    pub(crate) fps: u32,
    /// Exported pixel size, percent of the recorded logical pixels.
    pub(crate) scale_percent: u16,
    pub(crate) export: RecordingExportSettings,
}

pub(crate) fn auto_export_output_path(
    recording_dir: &Path,
    explicit_output_dir: Option<&Path>,
    recording_id: switchy_uuid::Uuid,
    format: RecordingExportFormat,
) -> PathBuf {
    let output_dir = explicit_output_dir.map_or_else(
        || {
            recording_dir
                .parent()
                .map_or_else(|| recording_dir.to_path_buf(), Path::to_path_buf)
        },
        Path::to_path_buf,
    );
    let extension = export::format_extension(format);
    output_dir.join(format!("recording-{recording_id}.{extension}"))
}

// ────────────────────────────────────────────────────────────────────
// Registry lookup helpers
// ────────────────────────────────────────────────────────────────────

// ────────────────────────────────────────────────────────────────────
// Simple operations against the manual runtime
// ────────────────────────────────────────────────────────────────────

fn empty_status() -> RecordingStatus {
    RecordingStatus {
        active: None,
        queue_len: 0,
    }
}

// ────────────────────────────────────────────────────────────────────
// Custom event writes (both manual + rolling runtimes)
// ────────────────────────────────────────────────────────────────────

// ────────────────────────────────────────────────────────────────────
// Capture-targets query
// ────────────────────────────────────────────────────────────────────

// ────────────────────────────────────────────────────────────────────
// Rolling-recording operations
// ────────────────────────────────────────────────────────────────────

fn empty_rolling_status(root_path: String) -> RecordingRollingStatus {
    RecordingRollingStatus {
        root_path,
        auto_start: false,
        available: false,
        active: None,
        rolling_window_secs: None,
        event_kinds: Vec::new(),
        usage: RecordingRollingUsage::default(),
    }
}

// ────────────────────────────────────────────────────────────────────
// Helpers
// ────────────────────────────────────────────────────────────────────

/// Why a recording that asks for request events does not start.
const REQUEST_KINDS_REFUSED: &str = "nothing records request-start, request-done and request-error events any more; server-event holds how layouts, focus and sizes changed";

fn refuse_request_kinds(
    kinds: Option<&[recording_types::RecordingEventKind]>,
) -> Result<(), recording_types::RecordingError> {
    let refused = kinds
        .into_iter()
        .flatten()
        .any(|kind| !RecordingEventKind::from(*kind).is_recorded());
    if refused {
        return Err(generated_failed(REQUEST_KINDS_REFUSED));
    }
    Ok(())
}

fn default_event_kinds() -> Vec<RecordingEventKind> {
    use RecordingEventKind::{
        PaneImage, PaneInputRaw, PaneOutputRaw, ProtocolReplyRaw, ServerEvent,
    };
    vec![
        PaneInputRaw,
        PaneOutputRaw,
        ProtocolReplyRaw,
        PaneImage,
        ServerEvent,
    ]
}

fn apply_rolling_start_options(
    defaults: &RollingRecordingSettings,
    options: &RecordingRollingStartOptions,
) -> RollingRecordingSettings {
    let window_secs = options.window_secs.unwrap_or(defaults.window_secs);
    let event_kinds = options
        .event_kinds
        .clone()
        .unwrap_or_else(|| defaults.event_kinds.clone());
    RollingRecordingSettings {
        window_secs,
        event_kinds,
    }
}

fn rolling_start_options_is_empty(options: &RecordingRollingStartOptions) -> bool {
    options.window_secs.is_none() && options.event_kinds.is_none() && options.name.is_none()
}

fn collect_rolling_usage(root: &Path) -> std::io::Result<RecordingRollingUsage> {
    let mut bytes = 0_u64;
    let mut files = 0_u64;
    let mut directories = 0_u64;
    if !switchy_fs::exists(root) {
        return Ok(RecordingRollingUsage {
            bytes,
            files,
            directories,
            recording_dirs: 0,
        });
    }
    collect_rolling_usage_recursive(root, &mut bytes, &mut files, &mut directories)?;
    Ok(RecordingRollingUsage {
        bytes,
        files,
        directories,
        recording_dirs: 0,
    })
}

fn collect_rolling_usage_recursive(
    dir: &Path,
    bytes: &mut u64,
    files: &mut u64,
    directories: &mut u64,
) -> std::io::Result<()> {
    for entry in switchy_fs::sync::read_dir_sorted(dir)? {
        let path = entry.path();
        // Follows symbolic links; one that leads nowhere counts for nothing.
        let Ok(meta) = switchy_fs::sync::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            *directories += 1;
            collect_rolling_usage_recursive(&path, bytes, files, directories)?;
        } else if meta.is_file() {
            *bytes += meta.len();
            *files += 1;
        }
    }
    Ok(())
}

fn clear_rolling_root(root: &Path) -> std::io::Result<()> {
    if !switchy_fs::exists(root) {
        return Ok(());
    }
    for entry in switchy_fs::sync::read_dir_sorted(root)? {
        let path = entry.path();
        let Ok(meta) = switchy_fs::sync::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            switchy_fs::sync::remove_dir_all(&path)?;
        } else if meta.is_file() {
            switchy_fs::sync::remove_file(&path)?;
        }
    }
    Ok(())
}

fn clear_report_response(
    root: &Path,
    was_active: bool,
    restarted: bool,
    stopped_recording_id: Option<switchy_uuid::Uuid>,
    restarted_recording: Option<RecordingSummary>,
    usage_before: &RecordingRollingUsage,
) -> RecordingRollingClearReport {
    let usage_after = collect_rolling_usage(root).unwrap_or_default();
    RecordingRollingClearReport {
        root_path: root.display().to_string(),
        was_active,
        restarted,
        stopped_recording_id,
        restarted_recording,
        usage_before: usage_before.clone(),
        usage_after,
    }
}

fn empty_clear_report() -> RecordingRollingClearReport {
    RecordingRollingClearReport {
        root_path: String::new(),
        was_active: false,
        restarted: false,
        stopped_recording_id: None,
        restarted_recording: None,
        usage_before: RecordingRollingUsage::default(),
        usage_after: RecordingRollingUsage::default(),
    }
}

/// Default composition, bundled: the sink goes into the host's slot through
/// the recording bridge its host port offered, and events are published on the
/// bus this activation received (dropped without one, never routed to a
/// process-wide bus).
struct LocalBridgeHost {
    bridge: bmux_recording_bridge::RecordingBridge,
    events: Option<Arc<bmux_plugin::EventBus>>,
}
impl RecordingHost for LocalBridgeHost {
    fn install_sink(&self, sink: RecordingSinkHandle) -> Result<(), String> {
        if let Some(events) = &self.events {
            events
                .register_channel::<recording_events::RecordingEvent>(recording_events::EVENT_KIND);
            events.register_channel::<recording_failure_events_v1::FailureEvent>(
                recording_failure_events_v1::EVENT_KIND,
            );
        }
        self.bridge.install_local(sink)
    }
    fn remove_sink(&self) -> Result<(), String> {
        self.bridge.remove_local()
    }
    fn publish(&self, event: recording_events::RecordingEvent) -> Result<(), String> {
        let Some(events) = &self.events else {
            return Ok(());
        };
        events
            .emit(&recording_events::EVENT_KIND, event)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
    fn publish_failure(
        &self,
        event: recording_failure_events_v1::FailureEvent,
    ) -> Result<(), String> {
        let Some(events) = &self.events else {
            return Ok(());
        };
        events
            .emit(&recording_failure_events_v1::EVENT_KIND, event)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// Default composition, dynamic: the sink is fed from the host bridge this
/// activation attached to, and events are published through the
/// activation's host services.
struct RemoteRecordingHost {
    capture: Arc<host_capture::HostCapture>,
    events: Option<bmux_plugin_sdk::PluginHostServices>,
}
impl RecordingHost for RemoteRecordingHost {
    fn install_sink(&self, sink: RecordingSinkHandle) -> Result<(), String> {
        if let Some(events) = &self.events {
            for kind in [
                recording_events::EVENT_KIND.as_str(),
                recording_failure_events_v1::EVENT_KIND.as_str(),
            ] {
                if let Err(error) = events.register_event_channel(kind, false) {
                    switchy_log::warn!(%error, kind, "recording events channel unavailable");
                }
            }
        }
        self.capture.attach(sink)
    }
    fn remove_sink(&self) -> Result<(), String> {
        self.capture.detach()
    }
    fn publish(&self, event: recording_events::RecordingEvent) -> Result<(), String> {
        self.publish_on(recording_events::EVENT_KIND.as_str(), &event)
    }
    fn publish_failure(
        &self,
        event: recording_failure_events_v1::FailureEvent,
    ) -> Result<(), String> {
        self.publish_on(recording_failure_events_v1::EVENT_KIND.as_str(), &event)
    }
}
impl RemoteRecordingHost {
    fn publish_on(&self, kind: &str, event: &impl serde::Serialize) -> Result<(), String> {
        let Some(events) = &self.events else {
            return Ok(());
        };
        let payload = serde_json::to_vec(event).map_err(|error| error.to_string())?;
        events
            .publish_event(kind, &payload)
            .map_err(|error| error.to_string())
    }
}

// The one definition both bundling and generated dynamic packaging use:
// fresh default author state per created instance.
bmux_plugin_sdk::plugin!(RecordingPlugin);

#[cfg(test)]
mod tests {
    use super::{RecordingPlugin, auto_export_output_path};
    use bmux_plugin_sdk::{
        CURRENT_PLUGIN_ABI_VERSION, CURRENT_PLUGIN_API_VERSION, HostConnectionInfo, HostMetadata,
        NativeCommandContext, NativeCommandInvocationSource,
    };
    use std::collections::BTreeMap;
    use std::path::Path;

    /// Keeps what is published.
    #[derive(Default)]
    struct Host {
        events: std::sync::Mutex<Vec<super::recording_events::RecordingEvent>>,
        failures: std::sync::Mutex<Vec<super::recording_failure_events_v1::FailureEvent>>,
    }
    impl super::RecordingHost for Host {
        fn install_sink(&self, _sink: super::RecordingSinkHandle) -> Result<(), String> {
            Ok(())
        }
        fn remove_sink(&self) -> Result<(), String> {
            Ok(())
        }
        fn publish(&self, event: super::recording_events::RecordingEvent) -> Result<(), String> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }
        fn publish_failure(
            &self,
            event: super::recording_failure_events_v1::FailureEvent,
        ) -> Result<(), String> {
            self.failures.lock().unwrap().push(event);
            Ok(())
        }
    }
    fn owner(root: &Path) -> super::RecordingOwner {
        owner_with(root, std::sync::Arc::new(Host::default()))
    }
    fn owner_with(root: &Path, host: std::sync::Arc<Host>) -> super::RecordingOwner {
        super::RecordingOwner::new(
            host,
            super::RecordingPluginConfig {
                recordings_dir: root.join("manual"),
                rolling_recordings_dir: root.join("rolling"),
                rolling_segment_mb: 8,
                retention_days: 7,
                rolling_defaults: super::RollingRecordingSettings {
                    window_secs: 0,
                    event_kinds: Vec::new(),
                },
                rolling_auto_start: false,
                auto_export: false,
                auto_export_dir: None,
                auto_export_fps: 24,
                auto_export_scale_percent: 100,
                export: super::RecordingExportSettings::default(),
                startup_recording: None,
            },
        )
    }
    #[test]
    fn recording_owner_has_separate_writers_jobs_and_cut_lock() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let first = owner(&root.path().join("first"));
        let second = owner(&root.path().join("second"));
        assert!(!std::sync::Arc::ptr_eq(&first.manual, &second.manual));
        assert!(!std::sync::Arc::ptr_eq(&first.cut_lock, &second.cut_lock));
        first.upsert_recording_job(super::new_recording_job(
            super::recording_types::RecordingJobKind::Cut,
        ));
        assert_eq!(first.recording_list_jobs_generated().len(), 1);
        assert_eq!(second.recording_list_jobs_generated(), []);
    }

    /// Cuts go on however many were made before, and one whose outcome is gone says so.
    #[switchy_async::test]
    async fn three_hundred_cuts_are_accepted() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let owner = owner(root.path());
        *owner.rolling.read().unwrap().0.lock().unwrap() =
            Some(owner.new_rolling_runtime(&root.path().join("rolling"), 8, 300));
        {
            let handle = owner.rolling_handle();
            let handle = handle.read().unwrap();
            let mut rolling = handle.0.lock().unwrap();
            let runtime = rolling.as_mut().unwrap();
            runtime
                .start(
                    None,
                    false,
                    None,
                    super::RecordingProfile::Functional,
                    vec![super::RecordingEventKind::PaneOutputRaw],
                )
                .unwrap();
            runtime
                .record(
                    super::RecordingEventKind::PaneOutputRaw,
                    bmux_recording_protocol::RecordingPayload::Bytes {
                        data: b"text".to_vec(),
                    },
                    super::RecordMeta::default(),
                )
                .unwrap();
        }
        let mut jobs = Vec::new();
        for _ in 0..300 {
            // As many run at once as are let in; the next is asked for again.
            let job = loop {
                let queued = owner.recording_queue_cut_generated(super::QueueCutRequest {
                    last_seconds: None,
                    name: None,
                    export_fps: None,
                    start_epoch_ms: None,
                    end_epoch_ms: None,
                    without_input: None,
                });
                match queued {
                    Ok(job) => break job.id,
                    Err(super::recording_types::RecordingError::Failed { reason })
                        if reason == "recording task limit reached" =>
                    {
                        super::rt::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                    Err(error) => panic!("cut {} is refused: {error:?}", jobs.len()),
                }
            };
            jobs.push(job);
        }
        owner.drain_tasks().await.unwrap();
        let last = owner.recording_job_status_generated(jobs[299]).unwrap();
        assert_eq!(
            last.status,
            super::recording_types::RecordingJobStatus::Completed
        );
        let gone = owner.recording_job_status_generated(jobs[0]).unwrap_err();
        assert!(gone.contains("no longer kept"), "{gone}");
        assert_eq!(
            owner.handle_list().unwrap().len(),
            300,
            "every cut is there"
        );
        super::author::blocking("stop", move || owner.handle_rolling_stop().unwrap())
            .await
            .unwrap();
    }
    fn start_rolling(owner: &super::RecordingOwner) -> super::RecordingSummary {
        owner
            .handle_rolling_start(super::RecordingRollingStartOptions {
                window_secs: Some(300),
                name: None,
                event_kinds: Some(vec![super::RecordingEventKind::PaneOutputRaw]),
                capture_input: None,
                capture_output: None,
                capture_events: None,
                capture_protocol_replies: None,
                capture_images: None,
            })
            .expect("rolling recording starts")
    }

    fn queue_cut(owner: &super::RecordingOwner) -> super::recording_types::RecordingJob {
        owner
            .recording_queue_cut_generated(super::QueueCutRequest {
                last_seconds: None,
                name: None,
                export_fps: None,
                start_epoch_ms: None,
                end_epoch_ms: None,
                without_input: None,
            })
            .unwrap()
    }

    /// Record until the rolling recording in `run` fails, as on a full disk.
    fn fail_rolling(owner: &super::RecordingOwner, run: &super::RecordingSummary) {
        std::fs::create_dir(Path::new(&run.path).join("events_1.bin")).unwrap();
        for _ in 0..8 {
            record_output(owner, &vec![b'x'; 1024 * 1024]);
        }
        bmux_test_support::wait::until("the failure", || !owner.handle_failures().is_empty());
    }

    /// A cut that was accepted has its source, also when clearing is asked for right after.
    #[switchy_async::test]
    async fn clearing_waits_for_accepted_cuts() {
        use bmux_recording_protocol::live_files::display_lock_file_name;
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let owner = owner(root.path());
        let run = start_rolling(&owner);
        record_output(&owner, b"kept");
        // An attached client that does not answer: the cut waits for it.
        let slow = display_lock_file_name(switchy_uuid::Uuid::new_v4());
        let slow = std::fs::File::create(Path::new(&run.path).join(slow)).unwrap();
        slow.lock().unwrap();
        let job = queue_cut(&owner);
        let clearing = owner.clone();
        let report = super::author::blocking("clear", move || clearing.handle_rolling_clear(true))
            .await
            .unwrap();
        assert!(report.was_active && report.restarted);
        assert!(!Path::new(&run.path).exists());
        owner.drain_tasks().await.unwrap();
        let job = owner.recording_job_status_generated(job.id).unwrap();
        assert_eq!(job.error, None);
        let cut = owner.handle_list().unwrap().remove(0);
        assert_eq!(Some(cut.id), job.recording_id);
        assert_eq!(cut.event_count, 1);
        super::author::blocking("stop", move || owner.handle_rolling_stop().unwrap())
            .await
            .unwrap();
    }

    /// A cut of a failed recording that was accepted has its source, also when its job did not
    /// begin before rolling recording is started again.
    #[switchy_async::test]
    async fn starting_rolling_again_waits_for_accepted_cuts() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let owner = owner(root.path());
        let failed = start_rolling(&owner);
        record_output(&owner, b"last words");
        fail_rolling(&owner, &failed);
        // Accepted, with a job that has not begun: nothing holds the segments yet.
        let accepted = owner.accepted_cuts.accept();
        let starting = owner.clone();
        let start = std::thread::spawn(move || start_rolling(&starting));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!start.is_finished(), "it waits for the cut");
        assert_eq!(owner.handle_failures()[0].recording_id, failed.id);
        let job = queue_cut(&owner);
        drop(accepted);
        let next = super::author::blocking("start", move || start.join().unwrap())
            .await
            .unwrap();
        assert_ne!(next.id, failed.id);
        assert!(!Path::new(&failed.path).exists());
        owner.drain_tasks().await.unwrap();
        let job = owner.recording_job_status_generated(job.id).unwrap();
        assert_eq!(job.error, None);
        let cut = owner.handle_list().unwrap().remove(0);
        assert_eq!(Some(cut.id), job.recording_id);
        assert_eq!(cut.event_count, 9, "everything the failed one wrote");
        super::author::blocking("stop", move || owner.handle_rolling_stop().unwrap())
            .await
            .unwrap();
    }

    /// A disk filled by a rolling recording has room for the next one.
    #[test]
    fn starting_rolling_again_removes_the_run_that_failed() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let owner = owner(root.path());
        let failed = start_rolling(&owner);
        fail_rolling(&owner, &failed);
        let next = start_rolling(&owner);
        let left = std::fs::read_dir(root.path().join("rolling"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(left, [Path::new(&next.path)]);
        owner.handle_rolling_stop().unwrap();
    }

    #[switchy_async::test]
    async fn standalone_activation_preserves_enabled_preference_without_capture_runtime() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let owner = owner(root.path());
        {
            let mut config = owner.config.write().unwrap();
            config.rolling_auto_start = true;
            assert!(!config.rolling_defaults.is_available());
        }
        owner.activate_owner().await.unwrap();
        assert!(owner.config.read().unwrap().rolling_auto_start);
        assert!(owner.rolling.read().unwrap().0.lock().unwrap().is_none());
        assert!(owner.prune.lock().unwrap().is_some());
        // An explicit request still rejects unavailable capture; only automatic
        // activation is conditional on the actual runtime's availability.
        let rolling = owner.rolling.read().unwrap().0.clone();
        let settings = owner.config.read().unwrap().rolling_defaults.clone();
        assert!(super::auto_start_rolling(&rolling, &settings).is_err());
        owner.deactivate_owner().await.unwrap();
    }

    #[switchy_async::test]
    async fn prune_producer_is_retained_until_deactivation() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let owner = owner(root.path());
        owner.activate_owner().await.unwrap();
        assert!(owner.activate_owner().await.is_err());
        owner.deactivate_owner().await.unwrap();
        assert!(owner.prune.lock().unwrap().is_none());
    }
    fn record_output(owner: &super::RecordingOwner, data: &[u8]) {
        use super::RecordingSink as _;
        super::DualRuntimeSink {
            manual: owner.manual.read().unwrap().0.clone(),
            rolling: owner.rolling.read().unwrap().0.clone(),
        }
        .record(
            super::RecordingEventKind::PaneOutputRaw,
            super::RecordingPayload::Bytes {
                data: data.to_vec(),
            },
            super::RecordMeta::default(),
        );
    }

    #[switchy_async::test]
    async fn a_failed_writer_tells_clients_once_and_reaches_stop() {
        use super::recording_events::RecordingEvent;
        use super::recording_failure_events_v1::FailureEvent;
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let host = std::sync::Arc::new(Host::default());
        let owner = owner_with(root.path(), host.clone());
        let started = owner.handle_start(None, false, None, None, None).unwrap();
        // The next segment cannot be opened, as on a full disk.
        std::fs::create_dir(Path::new(&started.path).join("events_1.bin")).unwrap();
        for _ in 0..8 {
            record_output(&owner, &vec![b'x'; 1024 * 1024]);
        }
        bmux_test_support::wait::until("clients to be told", || {
            !host.events.lock().unwrap().is_empty()
        });
        assert!(owner.recording_status_generated().active.is_none());
        assert_eq!(owner.recording_capture_targets_generated(), []);
        let failure = owner.handle_failures().remove(0);
        assert_eq!(failure.recording_id, started.id);
        assert!(!failure.rolling);

        let stopped = owner.recording_stop_generated(None).unwrap_err();
        let super::recording_types::RecordingError::Failed { reason } = stopped else {
            panic!("stop says why the recording failed, not {stopped:?}");
        };
        assert!(reason.contains(&failure.reason), "{reason}");
        assert_eq!(owner.handle_failures(), []);
        assert!(matches!(
            owner.recording_stop_generated(None),
            Err(super::recording_types::RecordingError::NoActive)
        ));
        assert_eq!(
            *host.failures.lock().unwrap(),
            [FailureEvent::Failed { failure }]
        );
        assert_eq!(
            *host.events.lock().unwrap(),
            [RecordingEvent::Stopped {
                recording_id: started.id
            }]
        );
        // A failed recording does not keep its plugin from being retired.
        let started = owner.handle_start(None, false, None, None, None).unwrap();
        std::fs::remove_dir_all(&started.path).unwrap();
        owner.activate_owner().await.unwrap();
        owner.deactivate_owner().await.unwrap();
    }

    #[test]
    fn output_is_recorded_while_a_delete_is_blocked() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mut owner = owner(root.path());
        let (blocked, removing) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        owner.remove_tree = std::sync::Arc::new(move |path: &Path| {
            blocked.send(()).unwrap();
            released.lock().unwrap().recv().unwrap();
            super::maintenance::remove_tree(path)
        });
        let start = || {
            owner
                .handle_start(None, false, None, None, None)
                .expect("recording starts")
        };
        let old = start();
        owner.handle_stop(None).expect("recording stops");
        start();

        std::thread::scope(|scope| {
            let delete = scope.spawn(|| owner.handle_delete(old.id));
            removing.recv().unwrap();
            record_output(&owner, b"while the delete waits");
            let listed = owner.handle_list().unwrap();
            assert_eq!(listed.len(), 1, "a recording being removed is gone");
            assert!(!delete.is_finished());
            release.send(()).unwrap();
            assert_eq!(delete.join().unwrap().unwrap(), old.id);
        });
        let stopped = owner.handle_stop(None).expect("recording stops");
        assert_eq!(stopped.event_count, 1);
        assert!(!Path::new(&old.path).exists());
    }

    #[test]
    fn auto_export_output_path_uses_configured_directory() {
        let recording_id = switchy_uuid::Uuid::parse_str("11111111-1111-4111-8111-111111111111")
            .expect("valid uuid");
        let output = auto_export_output_path(
            Path::new("/raw/recordings/22222222-2222-4222-8222-222222222222"),
            Some(Path::new("/exports")),
            recording_id,
            super::RecordingExportFormat::Mp4,
        );

        assert_eq!(
            output,
            Path::new("/exports/recording-11111111-1111-4111-8111-111111111111.mp4")
        );
    }

    #[test]
    fn auto_export_output_path_defaults_next_to_recordings_root() {
        let recording_id = switchy_uuid::Uuid::parse_str("11111111-1111-4111-8111-111111111111")
            .expect("valid uuid");
        let output = auto_export_output_path(
            Path::new("/raw/recordings/22222222-2222-4222-8222-222222222222"),
            None,
            recording_id,
            super::RecordingExportFormat::Auto,
        );

        assert_eq!(
            output,
            Path::new("/raw/recordings/recording-11111111-1111-4111-8111-111111111111.gif")
        );
    }

    #[test]
    fn recording_plugin_export_does_not_shell_out_to_bmux_cli() {
        let export_source = include_str!("export.rs");
        let plugin_source = include_str!("lib.rs");

        for forbidden in [
            concat!("std::process", "::Command"),
            concat!("current", "_exe"),
            concat!("run_core", "_gif_export"),
            concat!("recording export", " subprocess"),
        ] {
            assert!(
                !export_source.contains(forbidden),
                "export module must not contain {forbidden}"
            );
            assert!(
                !plugin_source.contains(forbidden),
                "plugin module must not contain {forbidden}"
            );
        }
    }

    #[switchy_async::test]
    async fn non_cli_recording_cut_reports_queue_precondition_without_self_dispatch_deadlock() {
        let plugin = RecordingPlugin::default();
        let error = plugin
            .run_command(
                &bmux_plugin_sdk::author::Call::detached(),
                command_context(
                    "recording-cut",
                    &["--last-seconds", "30", "--export-fps", "12"],
                    NativeCommandInvocationSource::AttachKeybinding,
                ),
            )
            .await
            .expect_err("recording cut should report missing queue precondition");

        assert!(
            error.to_string().contains("recording inactive"),
            "unexpected error: {error}"
        );
    }

    pub(crate) fn command_context(
        command: &str,
        arguments: &[&str],
        invocation_source: NativeCommandInvocationSource,
    ) -> NativeCommandContext {
        NativeCommandContext {
            plugin_id: "bmux.recording".to_string(),
            command: command.to_string(),
            arguments: arguments.iter().map(ToString::to_string).collect(),
            required_capabilities: Vec::new(),
            provided_capabilities: vec!["bmux.recording.write".to_string()],
            services: Vec::new(),
            available_capabilities: Vec::new(),
            enabled_plugins: Vec::new(),
            plugin_search_roots: Vec::new(),
            registered_plugins: Vec::new(),
            active_keybindings: Vec::new(),
            host: HostMetadata {
                product_name: "bmux-test".to_string(),
                product_version: "0.0.0".to_string(),
                plugin_api_version: CURRENT_PLUGIN_API_VERSION,
                plugin_abi_version: CURRENT_PLUGIN_ABI_VERSION,
            },
            connection: HostConnectionInfo {
                config_dir: String::new(),
                config_dir_candidates: Vec::new(),
                runtime_dir: String::new(),
                data_dir: String::new(),
                state_dir: String::new(),
            },
            settings: None,
            plugin_settings_map: BTreeMap::new(),
            caller_client_id: None,
            invocation_source,
            host_service_port: None,
            host_kernel_bridge: None,
        }
    }
}

#[cfg(test)]
mod canonical_metadata_tests {
    #[test]
    fn embedded_manifest_matches_definition_metadata() {
        let definition = super::plugin_definition();
        definition
            .validate()
            .expect("canonical embedded identity must validate");
    }
}

#[cfg(test)]
mod cut_window_tests {
    use super::{CutWindow, cut_window};

    #[test]
    fn wire_fields_select_exactly_one_window() {
        assert_eq!(
            cut_window(Some(30), None, None).unwrap(),
            CutWindow::LastSeconds(Some(30))
        );
        assert_eq!(
            cut_window(None, None, None).unwrap(),
            CutWindow::LastSeconds(None)
        );
        assert_eq!(
            cut_window(None, Some(10), Some(20)).unwrap(),
            CutWindow::Range {
                start_epoch_ms: 10,
                end_epoch_ms: Some(20)
            }
        );
        assert!(cut_window(Some(30), Some(10), None).is_err());
        assert!(cut_window(None, None, Some(20)).is_err());
    }
}
