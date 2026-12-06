//! bmux performance plugin — owns `PerformanceCaptureSettings` and
//! serves typed performance settings queries/mutations.
//!
//! The plugin implements BPDL-generated `performance-state` and
//! `performance-commands` operations for the
//! `bmux_performance_plugin_api` surface. Server constructs the settings handle at `BmuxServer::new`
//! time (seeded from config) and registers it as a
//! `PerformanceSettingsHandle`; this plugin's handlers read/write that
//! handle and emit `PerformanceEvent::SettingsUpdated` on the plugin
//! event bus when settings change.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

mod cli;

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_performance_plugin_api::export_schema,
            crate_path: ::bmux_performance_plugin_api,
        },
    }
}

use bmux_performance_plugin_api::{
    CpuPercentMode, EVENT_KIND, METRIC_EVENT_KIND, METRICS_STATE_KIND, MetricAccuracy,
    MetricCapability, MetricEvent, MetricTarget, MetricTargetKind, MetricWatch, MetricsSnapshot,
    PaneMetricsSnapshot, PerformanceEvent, ProcessMetricsSnapshot, SystemMetricsSnapshot,
    ThemeHeaderMetric, ThemeHeaderSettings, performance_types,
};
use bmux_performance_state::{
    PerformanceCaptureSettings, PerformanceRuntimeSettings, PerformanceSettingsHandle,
};
use bmux_plugin::{EventBus, PluginStateRegistry};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::prelude::*;
use bmux_presentation_state::{
    PresentationEntityRef, PresentationFact, PresentationFactHostService, PresentationFactRole,
    PresentationFactSnapshot,
};
use declaration::provides::performance_commands::v1::PerformanceCommands;
use declaration::provides::performance_state::v1::PerformanceState;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use sysinfo::{
    CpuRefreshKind, MemoryRefreshKind, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System,
};

const DEFAULT_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
/// Upper bound on the sampling period, matching the settings form's maximum.
const MAX_SAMPLE_INTERVAL_MS: u64 = 60_000;

/// The sampling period: the most frequent active watch, bounded to
/// `MIN_METRICS_INTERVAL_MS..=MAX_SAMPLE_INTERVAL_MS`, or one second with no
/// watches.
fn sample_interval<'a>(watches: impl IntoIterator<Item = &'a MetricWatch>) -> Duration {
    watches
        .into_iter()
        .map(|watch| watch.interval_ms)
        .min()
        .map_or(DEFAULT_SAMPLE_INTERVAL, |interval_ms| {
            Duration::from_millis(interval_ms.clamp(
                bmux_performance_plugin_api::MIN_METRICS_INTERVAL_MS,
                MAX_SAMPLE_INTERVAL_MS,
            ))
        })
}

/// Refresh exactly what a snapshot reads: global CPU usage, RAM, and each
/// process's CPU and memory (parent links come with every process refresh).
/// Command lines, environments, executables, disk and GPU usage are never
/// read, so one sample stays a small fraction of a full `refresh_all`.
fn refresh_sampled_metrics(system: &mut System) {
    system.refresh_cpu_specifics(CpuRefreshKind::nothing().with_usage());
    system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cpu().with_memory(),
    );
}

/// A system handle primed with one refresh, so the first published sample
/// already carries CPU deltas rather than zeros.
fn primed_system() -> Result<System, String> {
    let mut system = System::new_with_specifics(RefreshKind::nothing())
        .map_err(|error| format!("failed initializing system metrics: {error}"))?;
    refresh_sampled_metrics(&mut system);
    Ok(system)
}

#[derive(Debug, Clone)]
struct MetricsState {
    watches: BTreeMap<String, MetricWatch>,
    snapshot: MetricsSnapshot,
    theme_header_settings: ThemeHeaderSettings,
}

impl Default for MetricsState {
    fn default() -> Self {
        let watch = MetricWatch::default().normalized();
        let watches = BTreeMap::from([(watch.id.clone(), watch.clone())]);
        Self {
            watches,
            snapshot: MetricsSnapshot {
                watches: vec![watch],
                ..MetricsSnapshot::default()
            },
            theme_header_settings: ThemeHeaderSettings::default(),
        }
    }
}

/// Host mechanisms are explicitly supplied by the selected host adapter. Errors
/// are not converted to a healthy default installation. This trait belongs to
/// the implementation, never to the plugin API or shared ABI.
pub trait PerformanceHost: Send + Sync {
    /// # Errors
    /// Rejects unavailable or conflicting host channel registration.
    fn activate_channels(&self, initial: MetricsSnapshot) -> Result<(), String>;
    /// # Errors
    /// Rejects unavailable or corrupt selected settings.
    fn settings(&self) -> Result<PerformanceRuntimeSettings, String>;
    /// # Errors
    /// Rejects invalid settings or failure to commit the configuration.
    fn set_settings(
        &self,
        settings: &PerformanceRuntimeSettings,
    ) -> Result<PerformanceRuntimeSettings, String>;
    /// # Errors
    /// Reports unavailable selected pane-process observations.
    fn pane_processes(&self) -> Result<Vec<bmux_pane_runtime_state::PaneProcessIdentity>, String>;
    /// # Errors
    /// Reports rejected or unavailable retained metrics publication.
    fn publish_metrics(&self, snapshot: &MetricsSnapshot) -> Result<(), String>;
    /// # Errors
    /// Reports rejected or unavailable presentation-fact publication.
    fn publish_facts(&self, snapshot: PresentationFactSnapshot) -> Result<(), String>;
}

pub struct PerformancePlugin {
    host: Arc<dyn PerformanceHost>,
    metrics: Arc<Mutex<MetricsState>>,
    fact_revision: Arc<std::sync::atomic::AtomicU64>,
    worker_error: Arc<Mutex<Option<String>>>,
    worker: Arc<Mutex<Option<MetricsWorker>>>,
    cleanup_pending: Arc<std::sync::atomic::AtomicBool>,
    /// Set for the default composition: it receives the activation's bus.
    activation_host: Option<Arc<ActivationPerformanceHost>>,
    /// Client-side maintenance a standalone CLI host runs before `perf` talks
    /// to the server (stale pid cleanup, stale build policy).
    client_preflight: Option<fn() -> Result<(), PluginCommandError>>,
}
struct MetricsWorker {
    stop: Arc<std::sync::atomic::AtomicBool>,
    task: std::thread::JoinHandle<()>,
}
impl Default for PerformancePlugin {
    fn default() -> Self {
        let host = Arc::new(ActivationPerformanceHost::default());
        let mut plugin = Self::with_host(host.clone());
        plugin.activation_host = Some(host);
        plugin
    }
}
impl PerformancePlugin {
    pub fn with_host(host: Arc<dyn PerformanceHost>) -> Self {
        Self {
            host,
            metrics: Arc::new(Mutex::new(MetricsState::default())),
            fact_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            worker_error: Arc::new(Mutex::new(None)),
            worker: Arc::new(Mutex::new(None)),
            cleanup_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            activation_host: None,
            client_preflight: None,
        }
    }

    fn adopt_activation_bus(&self, take: impl FnOnce() -> Option<Arc<EventBus>>) {
        if let Some(host) = &self.activation_host
            && let Ok(mut events) = host.events.write()
        {
            *events = take();
        }
    }

    fn adopt_activation_states(&self, take: impl FnOnce() -> Option<Arc<PluginStateRegistry>>) {
        if let Some(host) = &self.activation_host
            && let Some(states) = take()
            && let Ok(mut slot) = host.states.write()
        {
            *slot = states;
        }
    }
    fn activate_owner(&self) -> Result<(), PluginCommandError> {
        if self
            .cleanup_pending
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(PluginCommandError::unavailable(
                "metrics cleanup pending or failed; recovery required",
            ));
        }
        let snapshot = self
            .metrics
            .lock()
            .map_err(|_| PluginCommandError::failed("metrics lock poisoned"))?
            .snapshot
            .clone();
        self.host
            .activate_channels(snapshot)
            .map_err(PluginCommandError::failed)?;
        self.ensure_metrics_worker()
    }
    /// Mark sampler cleanup as begun; a second cleanup while one is pending
    /// (or after one failed) is refused.
    fn begin_cleanup(&self) -> Result<(), PluginCommandError> {
        if self
            .cleanup_pending
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return Err(PluginCommandError::unavailable(
                "metrics cleanup pending or failed; recovery required",
            ));
        }
        Ok(())
    }

    fn end_cleanup(&self) {
        self.cleanup_pending
            .store(false, std::sync::atomic::Ordering::Release);
    }

    fn stop_worker(&self) -> Result<(), PluginCommandError> {
        self.begin_cleanup()?;
        join_metrics_worker(take_metrics_worker(&self.worker)?)?;
        self.end_cleanup();
        Ok(())
    }
}

/// Signal the sampler to stop and take its thread for joining.
fn take_metrics_worker(
    slot: &Mutex<Option<MetricsWorker>>,
) -> Result<Option<MetricsWorker>, PluginCommandError> {
    let worker = slot
        .lock()
        .map_err(|_| PluginCommandError::failed("metrics worker lock poisoned"))?
        .take();
    if let Some(worker) = &worker {
        worker
            .stop
            .store(true, std::sync::atomic::Ordering::Release);
        worker.task.thread().unpark();
    }
    Ok(worker)
}

fn join_metrics_worker(worker: Option<MetricsWorker>) -> Result<(), PluginCommandError> {
    if let Some(worker) = worker {
        worker
            .task
            .join()
            .map_err(|_| PluginCommandError::failed("metrics worker panicked"))?;
    }
    Ok(())
}

impl Plugin for PerformancePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn PerformanceState>()
            .provide::<dyn PerformanceCommands>()
            .commands::<dyn declaration::Commands>()
            // `performance-theme-settings` is opaque: its one wire id serves a
            // query and commands, which a BPDL interface (one service kind)
            // cannot model, so it stays a hand-routed body.
            .blocking_services(Self::invoke_theme_settings, None);
    }

    // `Plugin::activate` is async by signature; activation binds host
    // mechanisms and starts the sampler thread, with nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        let context = cx.native_with_capabilities();
        self.adopt_activation_bus(|| bmux_plugin::activation_event_bus(&context));
        self.adopt_activation_states(|| Some(bmux_plugin::activation_state_registry(&context)));
        self.activate_owner()
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        self.begin_cleanup()?;
        let worker = take_metrics_worker(&self.worker)?;
        author::blocking("performance-stop-metrics", move || {
            join_metrics_worker(worker)
        })
        .await??;
        self.end_cleanup();
        Ok(())
    }
}

impl PerformanceState for PerformancePlugin {
    // Provider methods are `async fn` by signature; these read plugin-owned
    // state synchronously and await nothing.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn get_settings(
        &self,
        _cx: &Call,
    ) -> author::Result<performance_types::PerformanceRuntimeSettings> {
        self.handle_get_settings().map(Into::into)
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn list_watches(&self, _cx: &Call) -> author::Result<Vec<MetricWatch>> {
        Ok(self.handle_list_watches())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn get_snapshot(&self, _cx: &Call) -> author::Result<MetricsSnapshot> {
        self.handle_get_snapshot()
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn get_metric_capabilities(&self, _cx: &Call) -> author::Result<Vec<MetricCapability>> {
        Ok(Self::handle_get_metric_capabilities())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn get_theme_header_settings(&self, _cx: &Call) -> author::Result<ThemeHeaderSettings> {
        Ok(self.handle_get_theme_header_settings())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn build_theme_header_settings_form(
        &self,
        _cx: &Call,
    ) -> author::Result<performance_types::PromptForm> {
        Ok(self.handle_build_theme_header_settings_form().into())
    }
}

impl PerformanceCommands for PerformancePlugin {
    // Provider methods are `async fn` by signature; these update plugin-owned
    // state synchronously and await nothing.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn reset_theme_header_settings(&self, _cx: &Call) -> author::Result<()> {
        self.handle_set_theme_header_settings(ThemeHeaderSettings::default());
        Ok(())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn set_settings(
        &self,
        _cx: &Call,
        settings: performance_types::PerformanceRuntimeSettings,
    ) -> author::Result<performance_types::PerformanceRuntimeSettings> {
        self.handle_set_settings(&settings.into()).map(Into::into)
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn start_watch(
        &self,
        _cx: &Call,
        watch: MetricWatch,
    ) -> author::Result<Vec<MetricWatch>> {
        Ok(self.handle_start_watch(watch))
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn stop_watch(&self, _cx: &Call, watch_id: String) -> author::Result<()> {
        self.handle_stop_watch(&watch_id);
        Ok(())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn set_theme_header_settings(
        &self,
        _cx: &Call,
        settings: ThemeHeaderSettings,
    ) -> author::Result<ThemeHeaderSettings> {
        Ok(self.handle_set_theme_header_settings(settings))
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn apply_theme_header_settings_form(
        &self,
        _cx: &Call,
        values: BTreeMap<String, performance_types::PromptFormValue>,
    ) -> author::Result<ThemeHeaderSettings> {
        let values = values
            .into_iter()
            .map(|(key, value)| (key, value.into()))
            .collect();
        Ok(self.handle_apply_theme_header_settings_form(&values))
    }
}

// The `perf` leaves run on this instance. They need no callback entry.
impl declaration::Commands for PerformancePlugin {
    async fn perf_status(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run_command(cx, &context).await
    }

    async fn perf_on(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run_command(cx, &context).await
    }

    async fn perf_off(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run_command(cx, &context).await
    }
}

impl PerformancePlugin {
    async fn run_command(&self, cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
        if context.invocation_source.is_cli()
            && let Some(preflight) = self.client_preflight
        {
            // Client-side maintenance (file system work) on the blocking pool.
            author::blocking("perf-preflight", preflight).await??;
        }
        cli::run(cx, context).await
    }

    /// Serve the opaque `performance-theme-settings` routes (synchronous body).
    fn invoke_theme_settings(&self, context: &NativeServiceContext) -> ServiceResponse {
        bmux_plugin_sdk::route_service!(context, {
            "performance-theme-settings", "build-form" => |defaults: ThemeSettingsPayload, _ctx| {
                Ok::<bmux_plugin_sdk::PromptRequest, ServiceResponse>(self.handle_build_theme_header_settings_form_with_defaults(defaults))
            },
            "performance-theme-settings", "apply-form" => |values: BTreeMap<String, bmux_plugin_sdk::PromptFormValue>, _ctx| {
                Ok::<ThemeSettingsPayload, ServiceResponse>(self.handle_apply_theme_header_settings_form_payload(&values))
            },
            "performance-theme-settings", "set-settings" => |settings: ThemeSettingsPayload, _ctx| {
                Ok::<ThemeSettingsPayload, ServiceResponse>(self.handle_set_theme_header_settings_payload(settings))
            },
        })
    }
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
struct ThemeSettingsPayload {
    json: Vec<u8>,
}

impl ThemeSettingsPayload {
    fn from_settings(settings: &ThemeHeaderSettings) -> Self {
        Self {
            json: serde_json::to_vec(settings).unwrap_or_default(),
        }
    }

    fn into_value(self) -> serde_json::Value {
        serde_json::from_slice(&self.json).unwrap_or(serde_json::Value::Null)
    }
}

impl PerformancePlugin {
    fn handle_list_watches(&self) -> Vec<MetricWatch> {
        self.metrics.lock().map_or_else(
            |_| Vec::new(),
            |state| state.watches.values().cloned().collect(),
        )
    }

    fn handle_start_watch(&self, watch: MetricWatch) -> Vec<MetricWatch> {
        if watch.id.trim().is_empty() {
            return self.handle_list_watches();
        }
        if let Ok(mut state) = self.metrics.lock() {
            let watch = watch.normalized();
            state.watches.insert(watch.id.clone(), watch);
            state.snapshot.watches = state.watches.values().cloned().collect();
        }
        self.handle_list_watches()
    }

    fn handle_stop_watch(&self, watch_id: &str) {
        if let Ok(mut state) = self.metrics.lock() {
            state.watches.remove(watch_id);
            state.snapshot.watches = state.watches.values().cloned().collect();
        }
    }

    fn handle_get_snapshot(&self) -> Result<MetricsSnapshot, PluginCommandError> {
        let error = self
            .worker_error
            .lock()
            .map_err(|_| PluginCommandError::unavailable("worker error lock poisoned"))?;
        if let Some(error) = error.as_ref() {
            return Err(PluginCommandError::unavailable(error.clone()));
        }
        self.metrics
            .lock()
            .map(|state| state.snapshot.clone())
            .map_err(|_| PluginCommandError::unavailable("metrics lock poisoned"))
    }

    fn handle_get_metric_capabilities() -> Vec<MetricCapability> {
        metric_capabilities()
    }

    fn handle_get_theme_header_settings(&self) -> ThemeHeaderSettings {
        self.metrics.lock().map_or_else(
            |_| ThemeHeaderSettings::default(),
            |state| state.theme_header_settings.clone(),
        )
    }

    fn handle_set_theme_header_settings(
        &self,
        settings: ThemeHeaderSettings,
    ) -> ThemeHeaderSettings {
        let normalized = normalize_theme_header_settings(settings);
        if let Ok(mut state) = self.metrics.lock() {
            state.theme_header_settings = normalized.clone();
            let watch = watch_from_theme_header_settings(&normalized);
            state.watches.insert(watch.id.clone(), watch);
            state.snapshot.watches = state.watches.values().cloned().collect();
        }
        normalized
    }

    fn handle_build_theme_header_settings_form(&self) -> bmux_plugin_sdk::PromptRequest {
        let settings = self.metrics.lock().map_or_else(
            |_| ThemeHeaderSettings::default(),
            |state| state.theme_header_settings.clone(),
        );
        theme_header_settings_form(&settings)
    }

    fn handle_build_theme_header_settings_form_with_defaults(
        &self,
        defaults: ThemeSettingsPayload,
    ) -> bmux_plugin_sdk::PromptRequest {
        let settings =
            theme_header_settings_from_value(&defaults.into_value()).unwrap_or_else(|| {
                self.metrics.lock().map_or_else(
                    |_| ThemeHeaderSettings::default(),
                    |state| state.theme_header_settings.clone(),
                )
            });
        theme_header_settings_form(&normalize_theme_header_settings(settings))
    }

    fn handle_apply_theme_header_settings_form(
        &self,
        values: &BTreeMap<String, bmux_plugin_sdk::PromptFormValue>,
    ) -> ThemeHeaderSettings {
        self.handle_set_theme_header_settings(settings_from_form_values(values))
    }

    fn handle_apply_theme_header_settings_form_payload(
        &self,
        values: &BTreeMap<String, bmux_plugin_sdk::PromptFormValue>,
    ) -> ThemeSettingsPayload {
        ThemeSettingsPayload::from_settings(&self.handle_apply_theme_header_settings_form(values))
    }

    fn handle_set_theme_header_settings_payload(
        &self,
        settings: ThemeSettingsPayload,
    ) -> ThemeSettingsPayload {
        let settings_value = settings.into_value();
        let settings = theme_header_settings_from_value(&settings_value).unwrap_or_default();
        ThemeSettingsPayload::from_settings(&self.handle_set_theme_header_settings(settings))
    }
}

fn theme_header_settings_from_value(value: &serde_json::Value) -> Option<ThemeHeaderSettings> {
    serde_json::from_value(value.clone()).ok().or_else(|| {
        let object = value.as_object()?;
        let mut settings = ThemeHeaderSettings::default();
        if let Some(value) = object.get("enabled").and_then(serde_json::Value::as_bool) {
            settings.enabled = value;
        }
        if let Some(value) = object
            .get("sample_interval_ms")
            .or_else(|| object.get("sample-interval-ms"))
            .and_then(serde_json::Value::as_u64)
        {
            settings.sample_interval_ms = value;
        }
        if let Some(value) = object.get("scope").and_then(serde_json::Value::as_str) {
            settings.scope = match value {
                "system" => performance_types::ThemeHeaderScope::System,
                "both" => performance_types::ThemeHeaderScope::Both,
                _ => performance_types::ThemeHeaderScope::Pane,
            };
        }
        if let Some(value) = object.get("style").and_then(serde_json::Value::as_str) {
            settings.style = match value {
                "detailed" => performance_types::ThemeHeaderStyle::Detailed,
                "heat-only" | "heat_only" => performance_types::ThemeHeaderStyle::HeatOnly,
                _ => performance_types::ThemeHeaderStyle::Compact,
            };
        }
        if let Some(value) = object
            .get("cpu_percent_mode")
            .or_else(|| object.get("cpu-percent-mode"))
            .and_then(serde_json::Value::as_str)
        {
            settings.cpu_percent_mode = match value {
                "raw-core-sum" | "raw_core_sum" => performance_types::CpuPercentMode::RawCoreSum,
                _ => performance_types::CpuPercentMode::Normalized,
            };
        }
        if let Some(metrics) = object.get("metrics").and_then(serde_json::Value::as_array) {
            settings.metrics = metrics
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter_map(theme_header_metric_from_str)
                .collect();
        }
        Some(settings)
    })
}

fn theme_header_metric_from_str(value: &str) -> Option<ThemeHeaderMetric> {
    match value {
        "cpu" => Some(ThemeHeaderMetric::Cpu),
        "memory" => Some(ThemeHeaderMetric::Memory),
        "process-count" | "process_count" => Some(ThemeHeaderMetric::ProcessCount),
        "disk-read" | "disk_read" => Some(ThemeHeaderMetric::DiskRead),
        "disk-write" | "disk_write" => Some(ThemeHeaderMetric::DiskWrite),
        "network-rx" | "network_rx" => Some(ThemeHeaderMetric::NetworkRx),
        "network-tx" | "network_tx" => Some(ThemeHeaderMetric::NetworkTx),
        _ => None,
    }
}

fn metric_capabilities() -> Vec<MetricCapability> {
    use ThemeHeaderMetric::{Cpu, DiskRead, DiskWrite, Memory, NetworkRx, NetworkTx, ProcessCount};
    [
        (Cpu, true, None),
        (Memory, true, None),
        (ProcessCount, true, None),
        (
            DiskRead,
            false,
            Some("pane disk throughput is not available with reliable per-pane attribution yet"),
        ),
        (
            DiskWrite,
            false,
            Some("pane disk throughput is not available with reliable per-pane attribution yet"),
        ),
        (
            NetworkRx,
            false,
            Some("pane network throughput is not available with reliable per-pane attribution yet"),
        ),
        (
            NetworkTx,
            false,
            Some("pane network throughput is not available with reliable per-pane attribution yet"),
        ),
    ]
    .into_iter()
    .map(|(metric, supported, reason)| MetricCapability {
        metric,
        target: MetricTargetKind::Pane,
        supported,
        disabled_reason: reason.map(str::to_string),
        accuracy: supported.then_some(MetricAccuracy::Estimated),
    })
    .collect()
}

fn normalize_theme_header_settings(mut settings: ThemeHeaderSettings) -> ThemeHeaderSettings {
    settings.sample_interval_ms = settings.sample_interval_ms.max(500);
    let supported = metric_capabilities()
        .into_iter()
        .filter(|capability| capability.supported)
        .map(|capability| capability.metric)
        .collect::<BTreeSet<_>>();
    settings.metrics.retain(|metric| supported.contains(metric));
    if settings.metrics.is_empty() {
        settings.metrics = ThemeHeaderSettings::default().metrics;
    }
    settings
}

fn watch_from_theme_header_settings(settings: &ThemeHeaderSettings) -> MetricWatch {
    MetricWatch {
        id: "theme-header".to_string(),
        target: MetricTarget::System,
        metrics: settings
            .metrics
            .iter()
            .map(|metric| match metric {
                ThemeHeaderMetric::Cpu => bmux_performance_plugin_api::MetricName::CpuPercent,
                ThemeHeaderMetric::Memory => bmux_performance_plugin_api::MetricName::MemoryBytes,
                ThemeHeaderMetric::ProcessCount => {
                    bmux_performance_plugin_api::MetricName::ProcessCount
                }
                ThemeHeaderMetric::DiskRead => {
                    bmux_performance_plugin_api::MetricName::DiskReadBytesPerSec
                }
                ThemeHeaderMetric::DiskWrite => {
                    bmux_performance_plugin_api::MetricName::DiskWriteBytesPerSec
                }
                ThemeHeaderMetric::NetworkRx => {
                    bmux_performance_plugin_api::MetricName::NetworkRxBytesPerSec
                }
                ThemeHeaderMetric::NetworkTx => {
                    bmux_performance_plugin_api::MetricName::NetworkTxBytesPerSec
                }
            })
            .collect(),
        interval_ms: settings.sample_interval_ms,
        cpu_percent_mode: settings.cpu_percent_mode,
    }
    .normalized()
}

fn theme_header_settings_form(settings: &ThemeHeaderSettings) -> bmux_plugin_sdk::PromptRequest {
    let capabilities = metric_capabilities();
    let supported = capabilities
        .iter()
        .filter(|capability| capability.supported)
        .collect::<Vec<_>>();
    let metric_options = supported
        .iter()
        .map(|capability| {
            bmux_plugin_sdk::PromptOption::new(
                metric_form_value(capability.metric),
                metric_label(capability.metric),
            )
        })
        .collect::<Vec<_>>();
    let default_indices = metric_options
        .iter()
        .enumerate()
        .filter_map(|(index, option)| {
            settings
                .metrics
                .iter()
                .any(|metric| metric_form_value(*metric) == option.value)
                .then_some(index)
        })
        .collect::<Vec<_>>();

    let mut fields = vec![
        bmux_plugin_sdk::PromptFormField::new(
            "enabled",
            "Enabled",
            bmux_plugin_sdk::PromptFormFieldKind::Bool {
                default: settings.enabled,
            },
        ),
        bmux_plugin_sdk::PromptFormField::new(
            "metrics",
            "Metrics",
            bmux_plugin_sdk::PromptFormFieldKind::MultiToggle {
                options: metric_options,
                default_indices,
                min_selected: 1,
            },
        ),
        bmux_plugin_sdk::PromptFormField::new(
            "cpu_percent_mode",
            "CPU mode",
            bmux_plugin_sdk::PromptFormFieldKind::SingleSelect {
                options: vec![
                    bmux_plugin_sdk::PromptOption::new("normalized", "Normalized 0-100"),
                    bmux_plugin_sdk::PromptOption::new("raw_core_sum", "Raw core sum"),
                ],
                default_index: usize::from(settings.cpu_percent_mode == CpuPercentMode::RawCoreSum),
            },
        ),
        bmux_plugin_sdk::PromptFormField::new(
            "sample_interval_ms",
            "Sample interval ms",
            bmux_plugin_sdk::PromptFormFieldKind::Integer {
                initial_value: i64::try_from(settings.sample_interval_ms).unwrap_or(1_000),
                min: Some(500),
                max: Some(60_000),
            },
        ),
    ];
    for capability in capabilities
        .iter()
        .filter(|capability| !capability.supported)
    {
        fields.push(
            bmux_plugin_sdk::PromptFormField::new(
                format!("unsupported_{}", metric_form_value(capability.metric)),
                metric_label(capability.metric),
                bmux_plugin_sdk::PromptFormFieldKind::Bool { default: false },
            )
            .disabled(
                capability
                    .disabled_reason
                    .clone()
                    .unwrap_or_else(|| "not supported on this platform".to_string()),
            ),
        );
    }

    bmux_plugin_sdk::PromptRequest::form(
        "Performance Header Settings",
        vec![bmux_plugin_sdk::PromptFormSection::new(
            "performance-header",
            "Performance Header",
            fields,
        )],
    )
    .owner_plugin_id("bmux.performance")
    .modal_id("theme-header-settings")
    .width_range(56, 100)
}

fn settings_from_form_values(
    values: &BTreeMap<String, bmux_plugin_sdk::PromptFormValue>,
) -> ThemeHeaderSettings {
    let mut settings = ThemeHeaderSettings::default();
    if let Some(bmux_plugin_sdk::PromptFormValue::Bool(value)) = values.get("enabled") {
        settings.enabled = *value;
    }
    if let Some(bmux_plugin_sdk::PromptFormValue::Multi(metrics)) = values.get("metrics") {
        settings.metrics = metrics
            .iter()
            .filter_map(|value| metric_from_form_value(value))
            .collect();
    }
    if let Some(bmux_plugin_sdk::PromptFormValue::Single(value)) = values.get("cpu_percent_mode") {
        settings.cpu_percent_mode = if value == "raw_core_sum" {
            CpuPercentMode::RawCoreSum
        } else {
            CpuPercentMode::Normalized
        };
    }
    if let Some(bmux_plugin_sdk::PromptFormValue::Integer(value)) = values.get("sample_interval_ms")
        && let Ok(value) = u64::try_from(*value)
    {
        settings.sample_interval_ms = value;
    }
    normalize_theme_header_settings(settings)
}

fn metric_form_value(metric: ThemeHeaderMetric) -> &'static str {
    match metric {
        ThemeHeaderMetric::Cpu => "cpu",
        ThemeHeaderMetric::Memory => "memory",
        ThemeHeaderMetric::ProcessCount => "process_count",
        ThemeHeaderMetric::DiskRead => "disk_read",
        ThemeHeaderMetric::DiskWrite => "disk_write",
        ThemeHeaderMetric::NetworkRx => "network_rx",
        ThemeHeaderMetric::NetworkTx => "network_tx",
    }
}

fn metric_label(metric: ThemeHeaderMetric) -> &'static str {
    match metric {
        ThemeHeaderMetric::Cpu => "CPU",
        ThemeHeaderMetric::Memory => "Memory",
        ThemeHeaderMetric::ProcessCount => "Process count",
        ThemeHeaderMetric::DiskRead => "Disk read",
        ThemeHeaderMetric::DiskWrite => "Disk write",
        ThemeHeaderMetric::NetworkRx => "Network receive",
        ThemeHeaderMetric::NetworkTx => "Network transmit",
    }
}

fn metric_from_form_value(value: &str) -> Option<ThemeHeaderMetric> {
    match value {
        "cpu" => Some(ThemeHeaderMetric::Cpu),
        "memory" => Some(ThemeHeaderMetric::Memory),
        "process_count" => Some(ThemeHeaderMetric::ProcessCount),
        "disk_read" => Some(ThemeHeaderMetric::DiskRead),
        "disk_write" => Some(ThemeHeaderMetric::DiskWrite),
        "network_rx" => Some(ThemeHeaderMetric::NetworkRx),
        "network_tx" => Some(ThemeHeaderMetric::NetworkTx),
        _ => None,
    }
}

impl PerformancePlugin {
    fn handle_get_settings(&self) -> Result<PerformanceRuntimeSettings, PluginCommandError> {
        self.host
            .settings()
            .map_err(PluginCommandError::unavailable)
    }
    fn handle_set_settings(
        &self,
        requested: &PerformanceRuntimeSettings,
    ) -> Result<PerformanceRuntimeSettings, PluginCommandError> {
        self.host
            .set_settings(requested)
            .map_err(PluginCommandError::failed)
    }
    fn ensure_metrics_worker(&self) -> Result<(), PluginCommandError> {
        if self
            .cleanup_pending
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(PluginCommandError::unavailable(
                "metrics cleanup pending or failed; recovery required",
            ));
        }
        let mut worker = self
            .worker
            .lock()
            .map_err(|_| PluginCommandError::failed("metrics worker lock poisoned"))?;
        if worker.is_some() {
            return Err(PluginCommandError::failed("metrics sampler already active"));
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let host = Arc::clone(&self.host);
        let metrics = Arc::clone(&self.metrics);
        let revision = Arc::clone(&self.fact_revision);
        let errors = Arc::clone(&self.worker_error);
        let task = thread::Builder::new()
            .name("bmux-performance-metrics".into())
            .spawn(move || {
                let mut system = match primed_system() {
                    Ok(system) => system,
                    Err(error) => {
                        if let Ok(mut slot) = errors.lock() {
                            *slot = Some(error);
                        }
                        return;
                    }
                };
                while !stopped.load(std::sync::atomic::Ordering::Acquire) {
                    let interval = metrics.lock().map_or(DEFAULT_SAMPLE_INTERVAL, |state| {
                        sample_interval(state.watches.values())
                    });
                    thread::park_timeout(interval);
                    if stopped.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    // A panic while sampling must not end sampling for the
                    // rest of the server's life with the last snapshot still
                    // served as current: report it and try again next period.
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        sample_and_publish(host.as_ref(), &metrics, &revision, &mut system)
                    }))
                    .unwrap_or_else(|_| Err("metrics sampling panicked".to_string()));
                    if let Ok(mut error) = errors.lock() {
                        *error = outcome.err();
                    }
                }
            })
            .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        *worker = Some(MetricsWorker { stop, task });
        Ok(())
    }
}
/// Take one sample and publish it. The retained metrics state is published
/// before presentation facts so a fact rejection cannot freeze the readout.
fn sample_and_publish(
    host: &dyn PerformanceHost,
    metrics: &Mutex<MetricsState>,
    revision: &std::sync::atomic::AtomicU64,
    system: &mut System,
) -> Result<(), String> {
    let watches = metrics
        .lock()
        .map_err(|_| "metrics lock poisoned")?
        .watches
        .values()
        .cloned()
        .collect();
    let panes = host.pane_processes()?;
    let snapshot = sample_metrics(system, watches, panes);
    metrics
        .lock()
        .map_err(|_| "metrics lock poisoned")?
        .snapshot = snapshot.clone();
    host.publish_metrics(&snapshot)?;
    host.publish_facts(performance_facts(
        &snapshot,
        revision
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1),
    ))
}

impl Drop for PerformancePlugin {
    fn drop(&mut self) {
        // Sampler owns no execution authority. Join before releasing host ports.
        if let Err(error) = self.stop_worker() {
            switchy_log::warn!(%error, "metrics sampler cleanup failed");
        }
    }
}

fn performance_facts(snapshot: &MetricsSnapshot, revision: u64) -> PresentationFactSnapshot {
    let facts = snapshot
        .panes
        .values()
        .filter(|pane| pane.available)
        .map(|pane| PresentationFact {
            entity: PresentationEntityRef::new("bmux.panes", pane.pane_id.to_string()),
            key: "resource-usage".to_string(),
            role: if pane.cpu_percent >= 90.0 {
                PresentationFactRole::Warning
            } else if pane.cpu_percent > 0.0 {
                PresentationFactRole::Active
            } else {
                PresentationFactRole::Idle
            },
            short_text: format!("cpu {:.0}%", pane.cpu_percent),
            detail_text: Some(format!(
                "memory {} bytes; {} process(es)",
                pane.memory_bytes, pane.process_count
            )),
            icon_id: Some("metrics.cpu".to_string()),
            priority: 10,
        })
        .collect();
    PresentationFactSnapshot { revision, facts }
}

fn sample_metrics(
    system: &mut System,
    watches: Vec<MetricWatch>,
    pane_identities: Vec<bmux_pane_runtime_state::PaneProcessIdentity>,
) -> MetricsSnapshot {
    refresh_sampled_metrics(system);

    let mut process_roots = BTreeSet::new();
    for watch in &watches {
        if let MetricTarget::Process { pid } = watch.target {
            process_roots.insert(pid);
        }
    }
    for identity in &pane_identities {
        if let Some(pid) = identity.pid {
            process_roots.insert(pid);
        }
    }

    let cpu_count = thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let cpu_percent_mode = effective_cpu_percent_mode(&watches);
    let process_tree = ProcessTree::from_system(system, cpu_count, cpu_percent_mode);
    let processes = process_roots
        .into_iter()
        .map(|pid| (pid, process_tree.snapshot_for_root(pid)))
        .collect::<BTreeMap<_, _>>();

    let panes = pane_identities
        .into_iter()
        .map(|identity| {
            let snapshot = identity
                .pid
                .and_then(|pid| processes.get(&pid))
                // A pid no longer in the process table measured nothing.
                .filter(|process| process.process_count > 0)
                .map_or_else(
                    || PaneMetricsSnapshot {
                        pane_id: identity.pane_id,
                        session_id: Some(identity.session_id.0),
                        pid: identity.pid,
                        process_group_id: identity.process_group_id,
                        available: false,
                        ..PaneMetricsSnapshot::default()
                    },
                    |process| PaneMetricsSnapshot {
                        pane_id: identity.pane_id,
                        session_id: Some(identity.session_id.0),
                        pid: identity.pid,
                        process_group_id: identity.process_group_id,
                        cpu_percent: process.cpu_percent,
                        cpu_raw_percent: process.cpu_raw_percent,
                        cpu_normalized_percent: process.cpu_normalized_percent,
                        memory_bytes: process.memory_bytes,
                        process_count: process.process_count,
                        available: true,
                    },
                );
            (identity.pane_id, snapshot)
        })
        .collect();

    MetricsSnapshot {
        sampled_at_epoch_ms: epoch_millis_now(),
        watches,
        system: SystemMetricsSnapshot {
            cpu_percent: system.global_cpu_usage(),
            cpu_raw_percent: system.global_cpu_usage(),
            cpu_normalized_percent: system.global_cpu_usage().clamp(0.0, 100.0),
            memory_used_bytes: system.used_memory(),
            memory_total_bytes: system.total_memory(),
        },
        processes,
        panes,
    }
}

fn effective_cpu_percent_mode(watches: &[MetricWatch]) -> CpuPercentMode {
    if watches
        .iter()
        .any(|watch| watch.cpu_percent_mode == CpuPercentMode::RawCoreSum)
    {
        CpuPercentMode::RawCoreSum
    } else {
        CpuPercentMode::Normalized
    }
}

fn normalize_cpu_percent(raw_percent: f32, cpu_count: usize) -> f32 {
    let bounded_cpu_count = u16::try_from(cpu_count.max(1)).unwrap_or(u16::MAX);
    (raw_percent / f32::from(bounded_cpu_count)).clamp(0.0, 100.0)
}

fn display_cpu_percent(raw_percent: f32, normalized_percent: f32, mode: CpuPercentMode) -> f32 {
    match mode {
        CpuPercentMode::Normalized => normalized_percent,
        CpuPercentMode::RawCoreSum => raw_percent,
    }
}

#[allow(clippy::cast_possible_truncation)]
fn epoch_millis_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

struct ProcessTree {
    processes: BTreeMap<u32, ProcessMetricsSnapshot>,
    children_by_parent: BTreeMap<u32, Vec<u32>>,
    cpu_count: usize,
    cpu_percent_mode: CpuPercentMode,
}

impl ProcessTree {
    fn from_system(system: &System, cpu_count: usize, cpu_percent_mode: CpuPercentMode) -> Self {
        let mut processes = BTreeMap::new();
        let mut children_by_parent: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (pid, process) in system.processes() {
            let pid = pid.as_u32();
            let raw_cpu_percent = process.cpu_usage();
            let normalized_cpu_percent = normalize_cpu_percent(raw_cpu_percent, cpu_count);
            processes.insert(
                pid,
                ProcessMetricsSnapshot {
                    pid,
                    cpu_percent: display_cpu_percent(
                        raw_cpu_percent,
                        normalized_cpu_percent,
                        cpu_percent_mode,
                    ),
                    cpu_raw_percent: raw_cpu_percent,
                    cpu_normalized_percent: normalized_cpu_percent,
                    memory_bytes: process.memory(),
                    process_count: 1,
                },
            );
            if let Some(parent) = process.parent() {
                children_by_parent
                    .entry(parent.as_u32())
                    .or_default()
                    .push(pid);
            }
        }
        Self {
            processes,
            children_by_parent,
            cpu_count,
            cpu_percent_mode,
        }
    }

    fn snapshot_for_root(&self, root_pid: u32) -> ProcessMetricsSnapshot {
        let mut aggregate = ProcessMetricsSnapshot {
            pid: root_pid,
            ..ProcessMetricsSnapshot::default()
        };
        let mut stack = vec![root_pid];
        let mut seen = BTreeSet::new();
        while let Some(pid) = stack.pop() {
            if !seen.insert(pid) {
                continue;
            }
            if let Some(process) = self.processes.get(&pid) {
                aggregate.cpu_raw_percent += process.cpu_raw_percent;
                aggregate.memory_bytes =
                    aggregate.memory_bytes.saturating_add(process.memory_bytes);
                aggregate.process_count = aggregate.process_count.saturating_add(1);
            }
            if let Some(children) = self.children_by_parent.get(&pid) {
                stack.extend(children.iter().copied());
            }
        }
        aggregate.cpu_normalized_percent =
            normalize_cpu_percent(aggregate.cpu_raw_percent, self.cpu_count);
        aggregate.cpu_percent = display_cpu_percent(
            aggregate.cpu_raw_percent,
            aggregate.cpu_normalized_percent,
            self.cpu_percent_mode,
        );
        aggregate
    }
}

/// Default composition: events go to the bus the current activation
/// received. Without one (for example a dynamic artifact) events are dropped,
/// never routed to a process-wide bus.
struct ActivationPerformanceHost {
    events: std::sync::RwLock<Option<Arc<EventBus>>>,
    /// The activation's view of the host state registry; an empty private
    /// one before activation, never a process-wide one.
    states: std::sync::RwLock<Arc<PluginStateRegistry>>,
}
impl Default for ActivationPerformanceHost {
    fn default() -> Self {
        Self {
            events: std::sync::RwLock::new(None),
            states: std::sync::RwLock::new(Arc::new(PluginStateRegistry::new())),
        }
    }
}
impl ActivationPerformanceHost {
    fn events(&self) -> Option<Arc<EventBus>> {
        self.events.read().ok().and_then(|events| events.clone())
    }
    fn states(&self) -> Arc<PluginStateRegistry> {
        self.states.read().map_or_else(
            |_| Arc::new(PluginStateRegistry::new()),
            |states| Arc::clone(&states),
        )
    }
}
impl PerformanceHost for ActivationPerformanceHost {
    fn activate_channels(&self, initial: MetricsSnapshot) -> Result<(), String> {
        let Some(events) = self.events() else {
            return Ok(());
        };
        events.register_channel::<PerformanceEvent>(EVENT_KIND);
        events.register_channel::<MetricEvent>(METRIC_EVENT_KIND);
        events.register_state_channel::<MetricsSnapshot>(METRICS_STATE_KIND, initial);
        Ok(())
    }
    fn settings(&self) -> Result<PerformanceRuntimeSettings, String> {
        let handle = self
            .states()
            .get::<PerformanceSettingsHandle>()
            .ok_or("performance settings missing")?;
        let settings = handle
            .read()
            .map_err(|_| "performance settings poisoned")?
            .0
            .current()
            .to_runtime_settings();
        Ok(settings)
    }
    fn set_settings(
        &self,
        requested: &PerformanceRuntimeSettings,
    ) -> Result<PerformanceRuntimeSettings, String> {
        let capture = PerformanceCaptureSettings::from_runtime_settings(requested);
        let settings = capture.to_runtime_settings();
        let handle = self
            .states()
            .get::<PerformanceSettingsHandle>()
            .ok_or("performance settings missing")?;
        handle
            .read()
            .map_err(|_| "performance settings poisoned")?
            .0
            .set(capture);
        if let Some(events) = self.events() {
            let _ = events.emit(
                &EVENT_KIND,
                PerformanceEvent::SettingsUpdated {
                    settings: settings.clone().into(),
                },
            );
        }
        Ok(settings)
    }
    fn pane_processes(&self) -> Result<Vec<bmux_pane_runtime_state::PaneProcessIdentity>, String> {
        let handle = self
            .states()
            .get::<bmux_pane_runtime_state::SessionRuntimeManagerHandle>()
            .ok_or("pane process source missing")?;
        let processes = handle
            .read()
            .map_err(|_| "pane process source poisoned")?
            .0
            .list_pane_processes();
        Ok(processes)
    }
    fn publish_metrics(&self, snapshot: &MetricsSnapshot) -> Result<(), String> {
        let Some(events) = self.events() else {
            return Ok(());
        };
        events
            .publish_state(&METRICS_STATE_KIND, snapshot.clone())
            .map_err(|error| error.to_string())?;
        let _ = events.emit(
            &METRIC_EVENT_KIND,
            MetricEvent::SnapshotUpdated {
                sampled_at_epoch_ms: snapshot.sampled_at_epoch_ms,
            },
        );
        Ok(())
    }
    fn publish_facts(&self, snapshot: PresentationFactSnapshot) -> Result<(), String> {
        // Facts are communal per host: every producer and consumer of this
        // host shares one service on its registry.
        let facts = self
            .states()
            .get_or_insert_with(PresentationFactHostService::new);
        let facts = facts.read().map_err(|_| "presentation facts poisoned")?;
        facts
            .registry()
            .publish_authorized("bmux.performance", "bmux.performance", snapshot)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

// The one definition both bundling and generated dynamic packaging use:
// fresh default author state per created instance.
bmux_plugin_sdk::plugin!(PerformancePlugin);

/// # Panics
/// Panics if the embedded plugin declaration is rejected.
pub fn plugin_definition_with_host(
    host: Arc<dyn PerformanceHost>,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_plugin_sdk::author::definition::<PerformancePlugin>(
        crate::declaration::PLUGIN_MANIFEST,
        crate::declaration::SERVICE_CONTRACTS,
        move |_| Ok(PerformancePlugin::with_host(Arc::clone(&host))),
    )
    .expect("embedded performance declaration must be valid")
}

/// A one-command CLI client for the `perf` leaves. It runs `preflight` before
/// contacting the server and never starts the metrics worker.
///
/// # Panics
/// Panics if the embedded plugin declaration is rejected.
#[must_use]
pub fn client_definition(
    preflight: fn() -> Result<(), PluginCommandError>,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_plugin_sdk::author::definition::<PerformancePlugin>(
        crate::declaration::PLUGIN_MANIFEST,
        crate::declaration::SERVICE_CONTRACTS,
        move |_| {
            let mut plugin = PerformancePlugin::default();
            plugin.client_preflight = Some(preflight);
            Ok(plugin)
        },
    )
    .expect("embedded performance declaration must be valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Host;
    impl PerformanceHost for Host {
        fn activate_channels(&self, _initial: MetricsSnapshot) -> Result<(), String> {
            Ok(())
        }
        fn settings(&self) -> Result<PerformanceRuntimeSettings, String> {
            Err("selected settings unavailable".into())
        }
        fn set_settings(
            &self,
            _settings: &PerformanceRuntimeSettings,
        ) -> Result<PerformanceRuntimeSettings, String> {
            Err("selected settings unavailable".into())
        }
        fn pane_processes(
            &self,
        ) -> Result<Vec<bmux_pane_runtime_state::PaneProcessIdentity>, String> {
            Ok(Vec::new())
        }
        fn publish_metrics(&self, _snapshot: &MetricsSnapshot) -> Result<(), String> {
            Ok(())
        }
        fn publish_facts(&self, _snapshot: PresentationFactSnapshot) -> Result<(), String> {
            Ok(())
        }
    }
    // The interfaces' generated providers, called the way the generated
    // dispatchers call them. (`TestHost` routes one service kind per
    // interface id, so the opaque `performance-theme-settings` query and
    // command routes keep the plugin out of a both-modes host test.)
    #[switchy_async::test]
    async fn generated_providers_serve_plugin_owned_state() {
        let plugin = PerformancePlugin::with_host(Arc::new(Host));
        let cx = Call::detached();
        assert!(plugin.get_settings(&cx).await.is_err());
        assert_eq!(plugin.list_watches(&cx).await.unwrap().len(), 1);
        assert_eq!(
            plugin.get_metric_capabilities(&cx).await.unwrap(),
            metric_capabilities()
        );
        let applied = plugin
            .set_theme_header_settings(
                &cx,
                ThemeHeaderSettings {
                    sample_interval_ms: 1,
                    ..ThemeHeaderSettings::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(applied.sample_interval_ms, 500);
        assert_eq!(
            plugin.get_theme_header_settings(&cx).await.unwrap(),
            applied
        );
        let watch = MetricWatch::default().normalized().id;
        plugin.stop_watch(&cx, watch.clone()).await.unwrap();
        assert!(
            !plugin
                .list_watches(&cx)
                .await
                .unwrap()
                .iter()
                .any(|listed| listed.id == watch)
        );
    }

    #[test]
    fn selected_host_failure_is_not_default_settings() {
        let plugin = PerformancePlugin::with_host(Arc::new(Host));
        assert!(plugin.handle_get_settings().is_err());
    }
    #[test]
    fn metrics_state_and_worker_are_instance_owned() {
        let first = PerformancePlugin::with_host(Arc::new(Host));
        let second = PerformancePlugin::with_host(Arc::new(Host));
        first.handle_stop_watch(&MetricWatch::default().normalized().id);
        assert_eq!(first.handle_list_watches().len(), 0);
        assert_eq!(second.handle_list_watches().len(), 1);
        first.activate_owner().unwrap();
        assert!(first.activate_owner().is_err());
        assert!(second.worker.lock().unwrap().is_none());
        first.stop_worker().unwrap();
        assert!(first.worker.lock().unwrap().is_none());
    }
    #[test]
    fn performance_snapshot_projects_bounded_pane_facts() {
        let pane_id = switchy_uuid::Uuid::from_u128(42);
        let snapshot = MetricsSnapshot {
            sampled_at_epoch_ms: 1,
            panes: BTreeMap::from([(
                pane_id,
                PaneMetricsSnapshot {
                    pane_id,
                    session_id: None,
                    pid: None,
                    process_group_id: None,
                    cpu_percent: 95.0,
                    cpu_raw_percent: 95.0,
                    cpu_normalized_percent: 95.0,
                    memory_bytes: 4096,
                    process_count: 2,
                    available: true,
                },
            )]),
            ..MetricsSnapshot::default()
        };
        let facts = performance_facts(&snapshot, 1);
        assert_eq!(facts.facts.len(), 1);
        assert_eq!(facts.facts[0].role, PresentationFactRole::Warning);
        assert_eq!(facts.facts[0].short_text, "cpu 95%");
    }

    #[test]
    fn process_tree_aggregates_descendants() {
        let tree = ProcessTree {
            processes: BTreeMap::from([
                (
                    10,
                    ProcessMetricsSnapshot {
                        pid: 10,
                        cpu_percent: 5.0,
                        cpu_raw_percent: 5.0,
                        cpu_normalized_percent: 2.5,
                        memory_bytes: 100,
                        process_count: 1,
                    },
                ),
                (
                    11,
                    ProcessMetricsSnapshot {
                        pid: 11,
                        cpu_percent: 7.0,
                        cpu_raw_percent: 7.0,
                        cpu_normalized_percent: 3.5,
                        memory_bytes: 200,
                        process_count: 1,
                    },
                ),
                (
                    12,
                    ProcessMetricsSnapshot {
                        pid: 12,
                        cpu_percent: 9.0,
                        cpu_raw_percent: 9.0,
                        cpu_normalized_percent: 4.5,
                        memory_bytes: 300,
                        process_count: 1,
                    },
                ),
            ]),
            children_by_parent: BTreeMap::from([(10, vec![11]), (11, vec![12])]),
            cpu_count: 2,
            cpu_percent_mode: CpuPercentMode::Normalized,
        };

        let snapshot = tree.snapshot_for_root(10);
        assert_eq!(snapshot.pid, 10);
        assert!((snapshot.cpu_raw_percent - 21.0).abs() < f32::EPSILON);
        assert!((snapshot.cpu_normalized_percent - 10.5).abs() < f32::EPSILON);
        assert!((snapshot.cpu_percent - 10.5).abs() < f32::EPSILON);
        assert_eq!(snapshot.memory_bytes, 600);
        assert_eq!(snapshot.process_count, 3);
    }

    #[test]
    fn sample_interval_follows_most_frequent_watch_within_bounds() {
        let watch = |interval_ms| MetricWatch {
            interval_ms,
            ..MetricWatch::default()
        };
        assert_eq!(
            sample_interval(std::iter::empty::<&MetricWatch>()),
            DEFAULT_SAMPLE_INTERVAL
        );
        assert_eq!(
            sample_interval(&[watch(5_000), watch(2_000)]),
            Duration::from_secs(2)
        );
        assert_eq!(sample_interval(&[watch(1)]), Duration::from_millis(500));
        assert_eq!(sample_interval(&[watch(u64::MAX)]), Duration::from_secs(60));
    }

    /// Kills and reaps the spawned tree when a test ends. The child leads its
    /// own process group, so the whole group is killed, not only the leader.
    #[cfg(unix)]
    struct ChildGuard(std::process::Child);
    #[cfg(unix)]
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            // The shell's built-in `kill`: not every system has `/bin/kill`
            // (NixOS), and a missing one would leak the group silently.
            let _ = std::process::Command::new("/bin/sh")
                .args(["-c", &format!("kill -KILL -- -{}", self.0.id())])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn identity(pane: u128, pid: Option<u32>) -> bmux_pane_runtime_state::PaneProcessIdentity {
        bmux_pane_runtime_state::PaneProcessIdentity {
            session_id: bmux_session_models::SessionId(switchy_uuid::Uuid::from_u128(1)),
            pane_id: switchy_uuid::Uuid::from_u128(pane),
            pid,
            process_group_id: None,
        }
    }

    /// Consecutive samples measure the pane's live process tree: a busy
    /// descendant shows CPU, every descendant is counted, and a pane without a
    /// live process is reported unavailable rather than idle.
    ///
    /// The busy descendant only has to show some CPU: how large a share it gets
    /// depends on how loaded the machine is, and the rest of the tree (a shell
    /// waiting and a `sleep`) shows none, so any measured CPU is the
    /// descendant's.
    #[cfg(unix)]
    #[test]
    fn consecutive_samples_measure_live_pane_process_tree() {
        use std::os::unix::process::CommandExt as _;
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30 & (while :; do :; done) & wait"])
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn process tree");
        let child = ChildGuard(child);
        let root = child.0.id();
        let mut system = primed_system().expect("system metrics");
        let panes = || {
            vec![
                identity(10, Some(root)),
                identity(11, None),
                identity(12, Some(u32::MAX - 1)),
            ]
        };
        let mut latest = sample_metrics(&mut system, Vec::new(), panes());
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(250));
            latest = sample_metrics(&mut system, Vec::new(), panes());
            let pane = &latest.panes[&switchy_uuid::Uuid::from_u128(10)];
            if pane.process_count >= 3 && pane.cpu_raw_percent > 0.0 {
                break;
            }
        }
        let pane = &latest.panes[&switchy_uuid::Uuid::from_u128(10)];
        assert!(pane.available);
        assert!(pane.process_count >= 3, "tree counted: {pane:?}");
        assert!(pane.cpu_raw_percent > 0.0, "busy loop measured: {pane:?}");
        assert!(pane.memory_bytes > 0);
        assert!(latest.system.memory_total_bytes >= pane.memory_bytes);
        for missing in [11, 12] {
            assert!(!latest.panes[&switchy_uuid::Uuid::from_u128(missing)].available);
        }
    }

    /// A failed fact publication must not keep the metrics readout frozen.
    #[test]
    fn metrics_publish_even_when_fact_publication_fails() {
        struct FactsRejected(Mutex<Vec<u64>>);
        impl PerformanceHost for FactsRejected {
            fn activate_channels(&self, _initial: MetricsSnapshot) -> Result<(), String> {
                Ok(())
            }
            fn settings(&self) -> Result<PerformanceRuntimeSettings, String> {
                Err("unused".into())
            }
            fn set_settings(
                &self,
                _settings: &PerformanceRuntimeSettings,
            ) -> Result<PerformanceRuntimeSettings, String> {
                Err("unused".into())
            }
            fn pane_processes(
                &self,
            ) -> Result<Vec<bmux_pane_runtime_state::PaneProcessIdentity>, String> {
                Ok(Vec::new())
            }
            fn publish_metrics(&self, snapshot: &MetricsSnapshot) -> Result<(), String> {
                self.0.lock().unwrap().push(snapshot.sampled_at_epoch_ms);
                Ok(())
            }
            fn publish_facts(&self, _snapshot: PresentationFactSnapshot) -> Result<(), String> {
                Err("facts rejected".into())
            }
        }
        let host = FactsRejected(Mutex::new(Vec::new()));
        let metrics = Mutex::new(MetricsState::default());
        let revision = std::sync::atomic::AtomicU64::new(0);
        let mut system = primed_system().expect("system metrics");
        for _ in 0..2 {
            assert!(sample_and_publish(&host, &metrics, &revision, &mut system).is_err());
        }
        assert_eq!(host.0.lock().unwrap().len(), 2);
        assert_ne!(metrics.lock().unwrap().snapshot.sampled_at_epoch_ms, 0);
    }

    #[test]
    fn start_watch_clamps_and_stores_watch() {
        let plugin = PerformancePlugin::default();
        let watches = plugin.handle_start_watch(MetricWatch {
            id: "test-watch".to_string(),
            target: MetricTarget::System,
            metrics: Vec::new(),
            interval_ms: 1,
            cpu_percent_mode: CpuPercentMode::Normalized,
        });
        let watch = watches
            .into_iter()
            .find(|watch| watch.id == "test-watch")
            .expect("watch stored");
        assert_eq!(
            watch.interval_ms,
            bmux_performance_plugin_api::MIN_METRICS_INTERVAL_MS
        );

        plugin.handle_stop_watch("test-watch");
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
