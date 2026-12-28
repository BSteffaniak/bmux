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
mod process_scope;

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_performance_plugin_api::export_schema,
            crate_path: ::bmux_performance_plugin_api,
        },
        imports: {
            theme_settings: {
                schema: ::bmux_theme_plugin_api::export_schema,
                crate_path: ::bmux_theme_plugin_api,
            },
        },
    }
}

use bmux_performance_plugin_api::{
    CpuPercentMode, EVENT_KIND, METRIC_EVENT_KIND, METRICS_STATE_KIND, MetricAccuracy,
    MetricCapability, MetricEvent, MetricTarget, MetricTargetKind, MetricWatch, MetricsSnapshot,
    PaneMetricsSnapshot, PerformanceEvent, ProcessMetricsSnapshot, SystemMetricsSnapshot,
    THEME_HEADER_STATE_KIND, ThemeHeaderMetric, ThemeHeaderSettings, performance_types,
};
use bmux_performance_state::{
    PerformanceCaptureSettings, PerformanceRuntimeSettings, PerformanceSettingsHandle,
};
use bmux_plugin::EventBus;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::prelude::*;
use bmux_theme_plugin_api::{FormValue, SettingsForm};
use declaration::provides::performance_commands::v1::PerformanceCommands;
use declaration::provides::performance_state::v1::PerformanceState;
use declaration::provides::theme_settings_commands::v1::ThemeSettingsCommands;
use declaration::provides::theme_settings_form::v1::ThemeSettingsForm;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

const DEFAULT_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
/// Upper bound on the sampling period, matching the settings form's maximum.
const MAX_SAMPLE_INTERVAL_MS: u64 = 60_000;
/// Over how long the CPU use of the first sample, and of the first one after a
/// pause, is measured: a little more than the shortest time sysinfo measures.
const FIRST_CPU_WINDOW: Duration = Duration::from_millis(250);
/// After how many sample intervals without a sample there was a pause. More
/// than [`adaptive_sample_interval`] stretches an interval.
const PAUSE_INTERVALS: u32 = 5;
/// Global CPU usage (%) above which metrics sampling backs off 2x.
const HIGH_CPU_LOAD_THRESHOLD: f32 = 80.0;
/// Global CPU usage (%) above which metrics sampling backs off 4x.
const EXTREME_CPU_LOAD_THRESHOLD: f32 = 92.0;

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

/// Adaptively stretch the next sampling sleep interval under heavy system CPU
/// load so background metrics polling yields CPU to interactive work.
fn adaptive_sample_interval(base: Duration, global_cpu_usage: f32) -> Duration {
    let multiplier: u32 = if global_cpu_usage >= EXTREME_CPU_LOAD_THRESHOLD {
        4
    } else if global_cpu_usage >= HIGH_CPU_LOAD_THRESHOLD {
        2
    } else {
        1
    };
    let max_interval = Duration::from_millis(MAX_SAMPLE_INTERVAL_MS);
    base.saturating_mul(multiplier).min(max_interval)
}

/// What one sample reads with: the system handle and which processes it reads.
struct Sampler {
    system: System,
    processes: process_scope::ProcessScope,
    refreshed_at: Instant,
}

impl Sampler {
    /// A sampler with one refresh: the CPU use of its next one is what was
    /// used since.
    fn primed(roots: Option<&BTreeSet<u32>>) -> Result<Self, String> {
        let system = System::new_with_specifics(RefreshKind::nothing())
            .map_err(|error| format!("failed initializing system metrics: {error}"))?;
        let mut sampler = Self {
            system,
            processes: process_scope::ProcessScope::default(),
            refreshed_at: Instant::now(),
        };
        let _ = sampler.refresh(roots);
        Ok(sampler)
    }

    /// Refresh exactly what a snapshot reads: global CPU usage, RAM, and—only
    /// when there are `roots`—the CPU and memory of the processes in their
    /// trees (parent links come with every process refresh; see
    /// [`process_scope`]). Command lines, environments, executables, disk and
    /// GPU usage are never read. Returns the processes whose figures are
    /// current, or `None` when every process's are.
    fn refresh(&mut self, roots: Option<&BTreeSet<u32>>) -> Option<BTreeSet<u32>> {
        self.refreshed_at = Instant::now();
        self.system
            .refresh_cpu_specifics(CpuRefreshKind::nothing().with_usage());
        self.system
            .refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
        roots.and_then(|roots| self.processes.refresh(&mut self.system, roots))
    }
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
    fn activate_channels(
        &self,
        initial: MetricsSnapshot,
        theme_header: ThemeHeaderSettings,
    ) -> Result<(), String>;
    /// # Errors
    /// Rejects unavailable or corrupt selected settings.
    fn settings(&self) -> Result<PerformanceRuntimeSettings, String>;
    /// # Errors
    /// Rejects invalid settings or failure to commit the configuration.
    fn set_settings(
        &self,
        settings: &PerformanceRuntimeSettings,
    ) -> Result<PerformanceRuntimeSettings, String>;
    /// The processes of the host's panes. Resolves to an error when the
    /// selected pane-process observations are unavailable.
    fn pane_processes(&self) -> PaneProcesses<'_>;
    /// # Errors
    /// Reports rejected or unavailable retained metrics publication.
    fn publish_metrics(&self, snapshot: &MetricsSnapshot) -> Result<(), String>;
    /// # Errors
    /// Reports rejected or unavailable retained theme header publication.
    fn publish_theme_header(&self, settings: &ThemeHeaderSettings) -> Result<(), String>;
    /// The bus that tells which clients are attached. Without one, samples
    /// are taken as if some always were.
    fn events(&self) -> Option<Arc<EventBus>> {
        None
    }
}

/// Whether periodic samples are for anybody: a client is attached and
/// something subscribes to the figures to show them (a theme's header, a
/// decoration), or somebody asked for a watch of their own.
struct SampleDemand {
    /// Who subscribes to the figures; empty while that is not known.
    observers: Mutex<Vec<bmux_plugin::Observers>>,
    /// No client is attached. Unset while nobody tells.
    unattended: std::sync::atomic::AtomicBool,
    /// Samples taken; a reader waits on it for a figure newer than a pause.
    samples: switchy_async::sync::watch::Sender<u64>,
}

impl Default for SampleDemand {
    fn default() -> Self {
        Self {
            observers: Mutex::default(),
            unattended: std::sync::atomic::AtomicBool::new(false),
            samples: switchy_async::sync::watch::Sender::new(0),
        }
    }
}

impl SampleDemand {
    /// Whether sampling goes on by itself. The watches that are always there
    /// (the default, and the theme header's in its place) ask for nothing.
    fn periodic(&self, metrics: &Mutex<MetricsState>) -> bool {
        (!self.unattended.load(std::sync::atomic::Ordering::Acquire) && self.observed())
            || metrics.lock().is_ok_and(|state| {
                state.watches.keys().any(|id| {
                    id != bmux_performance_plugin_api::DEFAULT_METRICS_WATCH_ID
                        && id != THEME_HEADER_WATCH_ID
                })
            })
    }

    /// Whether anybody subscribes to the figures, or may.
    fn observed(&self) -> bool {
        self.observers.lock().map_or(true, |observers| {
            observers.is_empty() || observers.iter().any(bmux_plugin::Observers::any)
        })
    }

    /// Follow who subscribes to the figures published on `events`, and wake
    /// the sampler for each new one: what is retained may be old.
    async fn follow_observers(&self, events: &EventBus, wake: &switchy_async::sync::Notify) {
        let (states, updates) = (METRICS_STATE_KIND, METRIC_EVENT_KIND);
        let of = |kind| events.observers(kind).ok().flatten();
        let on_both = || Some((of(&states)?, of(&updates)?));
        let (Some((states, updates)), Some((mut state, mut update))) = (on_both(), on_both())
        else {
            return std::future::pending().await;
        };
        if let Ok(mut observers) = self.observers.lock() {
            *observers = vec![states, updates];
        }
        loop {
            switchy_async::select! {
                () = state.joined() => {}
                () = update.joined() => {}
            }
            wake.notify_one();
        }
    }

    /// Follow which clients are attached (`clients-watching-v1`), each time
    /// the clients plugin registers it, and wake the sampler when the first
    /// one attaches. While that plugin is not running, somebody may be.
    async fn follow_clients(&self, events: Arc<EventBus>, wake: &switchy_async::sync::Notify) {
        use bmux_clients_plugin_api::clients_watching_v1::{STATE_KIND, Watching};
        let record = |unattended| {
            if self
                .unattended
                .swap(unattended, std::sync::atomic::Ordering::AcqRel)
                && !unattended
            {
                wake.notify_one();
            }
        };
        let none =
            |watching: &Watching| watching.watched.is_empty() && watching.unwatched.is_empty();
        while let Ok((initial, mut changes)) = events
            .subscribe_state_when_registered::<Watching>(&STATE_KIND)
            .await
        {
            record(none(&initial));
            while changes.changed().await.is_ok() {
                let watching = changes.borrow_and_update().clone();
                record(none(&watching));
            }
            record(false);
        }
        record(false);
        std::future::pending::<()>().await;
    }
}

/// The pane processes a [`PerformanceHost`] observes, once resolved.
pub type PaneProcesses<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<Vec<bmux_pane_runtime_state::PaneProcessIdentity>, String>,
            > + Send
            + 'a,
    >,
>;

pub struct PerformancePlugin {
    host: Arc<dyn PerformanceHost>,
    metrics: Arc<Mutex<MetricsState>>,
    worker_error: Arc<Mutex<Option<String>>>,
    worker: Arc<Mutex<Option<MetricsWorker>>>,
    demand: Arc<SampleDemand>,
    cleanup_pending: Arc<std::sync::atomic::AtomicBool>,
    /// Set for the default composition: it receives the activation's bus.
    activation_host: Option<Arc<ActivationPerformanceHost>>,
    /// Client-side maintenance a standalone CLI host runs before `perf` talks
    /// to the server (stale pid cleanup, stale build policy).
    client_preflight: Option<fn() -> Result<(), PluginCommandError>>,
}
struct MetricsWorker {
    stop: Arc<std::sync::atomic::AtomicBool>,
    wake: Arc<switchy_async::sync::Notify>,
    task: bmux_plugin_sdk::rt::JoinHandle<()>,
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
            worker_error: Arc::new(Mutex::new(None)),
            worker: Arc::new(Mutex::new(None)),
            demand: Arc::default(),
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

    /// Adopt the activation's host services and settings port (the default
    /// composition only).
    fn adopt_activation_host(
        &self,
        host: Option<bmux_plugin_sdk::PluginHostServices>,
        capabilities: &bmux_plugin_sdk::definition::ActivationCapabilities,
    ) {
        if let Some(activation) = &self.activation_host {
            if let Ok(mut slot) = activation.host.write() {
                *slot = host;
            }
            if let Ok(mut slot) = activation.settings.write() {
                *slot = bmux_plugin::host_ports::take::<PerformanceSettingsHandle>(
                    capabilities,
                    bmux_performance_state::PERFORMANCE_SETTINGS_SERVICE,
                );
            }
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
        let (snapshot, theme_header) = {
            let state = self
                .metrics
                .lock()
                .map_err(|_| PluginCommandError::failed("metrics lock poisoned"))?;
            (state.snapshot.clone(), state.theme_header_settings.clone())
        };
        self.host
            .activate_channels(snapshot, theme_header)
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

    /// Stop the sampler without waiting for it (it ends at its next
    /// suspension point).
    fn stop_worker(&self) -> Result<(), PluginCommandError> {
        self.begin_cleanup()?;
        if let Some(worker) = take_metrics_worker(&self.worker)? {
            worker.task.abort();
        }
        self.end_cleanup();
        Ok(())
    }
}

/// Signal the sampler to stop and take its task for joining.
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
        worker.wake.notify_one();
    }
    Ok(worker)
}

/// Wait for the sampler to end. A sampler the host already ended (its
/// activation's background tasks drain before deactivation) ended cleanly.
async fn join_metrics_worker(worker: Option<MetricsWorker>) -> Result<(), PluginCommandError> {
    if let Some(worker) = worker
        && let Err(error) = worker.task.await
        && error.is_panic()
    {
        return Err(PluginCommandError::failed(format!(
            "metrics worker panicked: {error}"
        )));
    }
    Ok(())
}

impl Plugin for PerformancePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn PerformanceState>()
            .provide::<dyn PerformanceCommands>()
            .provide::<dyn ThemeSettingsForm>()
            .provide::<dyn ThemeSettingsCommands>()
            .commands::<dyn declaration::Commands>();
    }

    // `Plugin::activate` is async by signature; activation binds host
    // mechanisms and starts the sampler thread, with nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        let context = cx.native_with_capabilities();
        self.adopt_activation_bus(|| bmux_plugin::activation_event_bus(&context));
        self.adopt_activation_host(cx.host().ok(), &context.capabilities);
        self.activate_owner()
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        self.begin_cleanup()?;
        let worker = take_metrics_worker(&self.worker)?;
        join_metrics_worker(worker).await?;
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

    async fn get_snapshot(&self, _cx: &Call) -> author::Result<MetricsSnapshot> {
        self.sample_if_paused().await;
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
}

// The performance theme's header settings, served through the theme plugin's
// settings-provider protocol. Settings travel as the header settings' JSON.
impl ThemeSettingsForm for PerformancePlugin {
    // Provider methods are `async fn` by signature; these read and update
    // plugin-owned state synchronously and await nothing.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn build_form(&self, _cx: &Call, defaults: Vec<u8>) -> author::Result<SettingsForm> {
        let form = self.handle_build_theme_header_settings_form_with_defaults(&defaults);
        SettingsForm::try_from(&form)
            .map_err(|error| PluginCommandError::failed(format!("settings form: {error}")))
    }
}

impl ThemeSettingsCommands for PerformancePlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn apply_form(
        &self,
        _cx: &Call,
        values: BTreeMap<String, FormValue>,
    ) -> author::Result<Vec<u8>> {
        let values = values
            .into_iter()
            .map(|(key, value)| (key, value.into()))
            .collect();
        theme_header_settings_json(&self.handle_apply_theme_header_settings_form(&values))
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn set_settings(&self, _cx: &Call, settings: Vec<u8>) -> author::Result<Vec<u8>> {
        let settings = theme_header_settings_from_json(&settings).unwrap_or_default();
        theme_header_settings_json(&self.handle_set_theme_header_settings(settings))
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn reset_settings(&self, _cx: &Call) -> author::Result<()> {
        self.handle_set_theme_header_settings(ThemeHeaderSettings::default());
        Ok(())
    }
}

/// Header settings as the JSON object the settings-provider protocol carries.
fn theme_header_settings_json(settings: &ThemeHeaderSettings) -> author::Result<Vec<u8>> {
    serde_json::to_vec(settings)
        .map_err(|error| PluginCommandError::failed(format!("settings encode: {error}")))
}

/// Header settings from a protocol settings JSON object, if it holds any.
fn theme_header_settings_from_json(json: &[u8]) -> Option<ThemeHeaderSettings> {
    let value = serde_json::from_slice(json).unwrap_or(serde_json::Value::Null);
    theme_header_settings_from_value(&value)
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
        self.wake_sampler();
        self.handle_list_watches()
    }

    fn handle_stop_watch(&self, watch_id: &str) {
        if let Ok(mut state) = self.metrics.lock() {
            state.watches.remove(watch_id);
            state.snapshot.watches = state.watches.values().cloned().collect();
        }
        self.wake_sampler();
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
            // The header's watch stands in for the default one: the header's
            // sample interval paces sampling, slower than the default too.
            state
                .watches
                .remove(bmux_performance_plugin_api::DEFAULT_METRICS_WATCH_ID);
            let watch = watch_from_theme_header_settings(&normalized);
            state.watches.insert(watch.id.clone(), watch);
            state.snapshot.watches = state.watches.values().cloned().collect();
            // Published under the lock, so concurrent submissions retain the
            // settings stored last.
            if let Err(error) = self.host.publish_theme_header(&normalized) {
                switchy_log::warn!(%error, "publishing the theme header settings failed");
            }
        }
        self.wake_sampler();
        normalized
    }

    /// Have a sample taken when none are taken periodically, or were until just
    /// now, so a snapshot read then is not one from before the pause.
    async fn sample_if_paused(&self) {
        let current = self.metrics.lock().is_ok_and(|state| {
            let age = epoch_millis_now().saturating_sub(state.snapshot.sampled_at_epoch_ms);
            Duration::from_millis(age) <= sample_interval(state.watches.values()) * PAUSE_INTERVALS
        });
        if current && self.demand.periodic(&self.metrics) {
            return;
        }
        let mut samples = self.demand.samples.subscribe();
        self.wake_sampler();
        let _ = bmux_plugin_sdk::rt::time::timeout(Duration::from_secs(2), samples.changed()).await;
    }

    /// Sample now rather than at the end of the current period, so changed
    /// watches (interval, metrics, CPU mode) show without waiting it out.
    fn wake_sampler(&self) {
        if let Ok(worker) = self.worker.lock()
            && let Some(worker) = worker.as_ref()
        {
            worker.wake.notify_one();
        }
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
        defaults: &[u8],
    ) -> bmux_plugin_sdk::PromptRequest {
        let settings = theme_header_settings_from_json(defaults).unwrap_or_else(|| {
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

/// The watch the theme header's settings install.
const THEME_HEADER_WATCH_ID: &str = "theme-header";

fn watch_from_theme_header_settings(settings: &ThemeHeaderSettings) -> MetricWatch {
    MetricWatch {
        id: THEME_HEADER_WATCH_ID.to_string(),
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
        let wake = Arc::new(switchy_async::sync::Notify::new());
        let woken = Arc::clone(&wake);
        let host = Arc::clone(&self.host);
        let metrics = Arc::clone(&self.metrics);
        let demand = Arc::clone(&self.demand);
        let events = self.host.events();
        let errors = Arc::clone(&self.worker_error);
        let report = move |outcome: Result<(), String>| {
            if let Ok(mut error) = errors.lock() {
                *error = outcome.err();
            }
        };
        // Sampling reads the host's pane processes through a typed service,
        // so the sampler is a plug-rt task (sysinfo's blocking refresh runs
        // on the blocking pool).
        let task = bmux_plugin_sdk::rt::spawn_named("bmux-performance-metrics", async move {
            let mut sampler = None;
            let mut last_global_cpu_usage = 0.0_f32;
            let clients = async {
                match &events {
                    Some(events) => demand.follow_clients(Arc::clone(events), &woken).await,
                    None => std::future::pending().await,
                }
            };
            let observers = async {
                match &events {
                    Some(events) => demand.follow_observers(events, &woken).await,
                    None => std::future::pending().await,
                }
            };
            let sampling = async {
                while !stopped.load(std::sync::atomic::Ordering::Acquire) {
                    let base_interval = metrics.lock().map_or(DEFAULT_SAMPLE_INTERVAL, |state| {
                        sample_interval(state.watches.values())
                    });
                    let interval = adaptive_sample_interval(base_interval, last_global_cpu_usage);
                    let periodic = demand.periodic(&metrics);
                    switchy_async::select! {
                        () = bmux_plugin_sdk::rt::time::sleep(interval), if periodic => {}
                        () = woken.notified() => {}
                    }
                    if stopped.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    // A panic while sampling must not end sampling for the rest
                    // of the server's life with the last snapshot still served as
                    // current: report it and try again next period (with a newly
                    // primed system).
                    let (next, outcome) =
                        sample_and_publish(host.as_ref(), &metrics, sampler.take()).await;
                    last_global_cpu_usage = next
                        .as_ref()
                        .map_or(0.0, |next: &Sampler| next.system.global_cpu_usage());
                    sampler = next;
                    report(outcome);
                    demand.samples.send_modify(|taken| *taken += 1);
                }
            };
            switchy_async::select! {
                () = sampling => {}
                () = clients => {}
                () = observers => {}
            }
        });
        *worker = Some(MetricsWorker { stop, wake, task });
        Ok(())
    }
}
/// Take one sample and publish it. The retained metrics state is published
/// before presentation facts so a fact rejection cannot freeze the readout.
/// Sample once with `sampler` and publish the snapshot; returns the sampler to
/// use next time (none after a failed sample). Without one, or after a pause,
/// a sample tells the CPU use of the [`FIRST_CPU_WINDOW`] before it, not of
/// the whole time nobody asked.
async fn sample_and_publish(
    host: &dyn PerformanceHost,
    metrics: &Mutex<MetricsState>,
    sampler: Option<Sampler>,
) -> (Option<Sampler>, Result<(), String>) {
    let watches = match metrics.lock() {
        Ok(state) => state.watches.values().cloned().collect::<Vec<_>>(),
        Err(_) => return (sampler, Err("metrics lock poisoned".into())),
    };
    let include_processes = !watches.is_empty();
    let panes = if include_processes {
        match host.pane_processes().await {
            Ok(panes) => panes,
            Err(error) => return (sampler, Err(error)),
        }
    } else {
        Vec::new()
    };
    let pause = sample_interval(&watches) * PAUSE_INTERVALS;
    let roots = include_processes.then(|| process_roots(&watches, &panes));
    let sampler = match sampler {
        Some(sampler) if sampler.refreshed_at.elapsed() <= pause => sampler,
        old => {
            let primed = bmux_plugin_sdk::rt::spawn_blocking(move || match old {
                Some(mut sampler) => {
                    let _ = sampler.refresh(roots.as_ref());
                    Ok(sampler)
                }
                None => Sampler::primed(roots.as_ref()),
            })
            .await;
            bmux_plugin_sdk::rt::time::sleep(FIRST_CPU_WINDOW).await;
            match primed {
                Ok(Ok(sampler)) => sampler,
                Ok(Err(error)) => return (None, Err(error)),
                Err(_) => return (None, Err("metrics sampling panicked".to_string())),
            }
        }
    };
    let result = bmux_plugin_sdk::rt::spawn_blocking(move || {
        let mut sampler = sampler;
        let snapshot = sample_metrics(&mut sampler, watches, panes);
        (sampler, snapshot)
    })
    .await;
    let Ok((sampler, snapshot)) = result else {
        return (None, Err("metrics sampling panicked".to_string()));
    };
    let stored = metrics
        .lock()
        .map(|mut state| state.snapshot = snapshot.clone())
        .map_err(|_| "metrics lock poisoned".to_string());
    (
        Some(sampler),
        stored.and_then(|()| host.publish_metrics(&snapshot)),
    )
}

impl Drop for PerformancePlugin {
    fn drop(&mut self) {
        // Sampler owns no execution authority. Join before releasing host ports.
        if let Err(error) = self.stop_worker() {
            switchy_log::warn!(%error, "metrics sampler cleanup failed");
        }
    }
}

/// The processes whose trees a sample measures: watched processes and each
/// pane's process.
fn process_roots(
    watches: &[MetricWatch],
    pane_identities: &[bmux_pane_runtime_state::PaneProcessIdentity],
) -> BTreeSet<u32> {
    let mut roots = BTreeSet::new();
    for watch in watches {
        if let MetricTarget::Process { pid } = watch.target {
            roots.insert(pid);
        }
    }
    for identity in pane_identities {
        if let Some(pid) = identity.pid {
            roots.insert(pid);
        }
    }
    roots
}

fn sample_metrics(
    sampler: &mut Sampler,
    watches: Vec<MetricWatch>,
    pane_identities: Vec<bmux_pane_runtime_state::PaneProcessIdentity>,
) -> MetricsSnapshot {
    let include_processes = !watches.is_empty() || !pane_identities.is_empty();
    let process_roots = process_roots(&watches, &pane_identities);
    let current = sampler.refresh(include_processes.then_some(&process_roots));
    let system = &sampler.system;

    let (processes, panes) = if include_processes {
        let cpu_count = thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let cpu_percent_mode = effective_cpu_percent_mode(&watches);
        let process_tree =
            ProcessTree::from_system(system, current.as_ref(), cpu_count, cpu_percent_mode);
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
        (processes, panes)
    } else {
        (BTreeMap::new(), BTreeMap::new())
    };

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
    /// The tree of the processes in `system`, or of only `current` when
    /// only those were read this sample (the rest's figures are stale).
    fn from_system(
        system: &System,
        current: Option<&BTreeSet<u32>>,
        cpu_count: usize,
        cpu_percent_mode: CpuPercentMode,
    ) -> Self {
        let mut processes = BTreeMap::new();
        let mut children_by_parent: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (pid, process) in system.processes() {
            let pid = pid.as_u32();
            if current.is_some_and(|current| !current.contains(&pid)) {
                continue;
            }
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
/// received, settings to the host's settings port, and pane processes come
/// from the pane runtime's typed service, through the activation's host
/// services. Without a bus events are dropped, never routed to a
/// process-wide bus.
#[derive(Default)]
struct ActivationPerformanceHost {
    events: std::sync::RwLock<Option<Arc<EventBus>>>,
    host: std::sync::RwLock<Option<bmux_plugin_sdk::PluginHostServices>>,
    settings: std::sync::RwLock<Option<bmux_plugin::host_ports::Route<PerformanceSettingsHandle>>>,
}
impl ActivationPerformanceHost {
    fn events(&self) -> Option<Arc<EventBus>> {
        self.events.read().ok().and_then(|events| events.clone())
    }

    /// Ask the host's settings port; `request` sets new settings first.
    fn settings_port(
        &self,
        request: &bmux_performance_state::PerformanceSettingsRequest,
    ) -> Result<PerformanceRuntimeSettings, String> {
        use bmux_performance_state::PerformanceSettingsRequest;
        use bmux_plugin::host_ports::Route;
        let port = self
            .settings
            .read()
            .map_err(|_| "performance settings poisoned")?
            .clone()
            .ok_or("performance settings missing")?;
        match port {
            Route::Local(handle) => {
                if let PerformanceSettingsRequest::Set(settings) = request {
                    handle
                        .0
                        .set(PerformanceCaptureSettings::from_runtime_settings(settings));
                }
                Ok(handle.0.current().to_runtime_settings())
            }
            Route::Remote { scope } => {
                let request = bmux_plugin_sdk::encode_service_message(request)
                    .map_err(|error| error.to_string())?;
                let answer = bmux_plugin::host_ports::query(
                    scope,
                    bmux_performance_state::PERFORMANCE_SETTINGS_SERVICE,
                    &request,
                )
                .ok_or("performance settings missing")?;
                bmux_plugin_sdk::decode_service_message(&answer).map_err(|error| error.to_string())
            }
        }
    }
}
impl PerformanceHost for ActivationPerformanceHost {
    fn activate_channels(
        &self,
        initial: MetricsSnapshot,
        theme_header: ThemeHeaderSettings,
    ) -> Result<(), String> {
        let Some(events) = self.events() else {
            return Ok(());
        };
        events.register_channel::<PerformanceEvent>(EVENT_KIND);
        events.register_channel::<MetricEvent>(METRIC_EVENT_KIND);
        events.register_state_channel::<MetricsSnapshot>(METRICS_STATE_KIND, initial);
        events.register_state_channel::<ThemeHeaderSettings>(THEME_HEADER_STATE_KIND, theme_header);
        Ok(())
    }
    fn settings(&self) -> Result<PerformanceRuntimeSettings, String> {
        self.settings_port(&bmux_performance_state::PerformanceSettingsRequest::Get)
    }
    fn set_settings(
        &self,
        requested: &PerformanceRuntimeSettings,
    ) -> Result<PerformanceRuntimeSettings, String> {
        let capture = PerformanceCaptureSettings::from_runtime_settings(requested);
        let settings = self.settings_port(
            &bmux_performance_state::PerformanceSettingsRequest::Set(capture.to_runtime_settings()),
        )?;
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
    fn pane_processes(&self) -> PaneProcesses<'_> {
        let host = self.host.read().ok().and_then(|host| host.clone());
        Box::pin(async move {
            let host = host.ok_or("pane process source missing")?;
            let processes =
                bmux_pane_runtime_plugin_api::pane_runtime_state::v1::Client::remote(host)
                    .list_pane_processes()
                    .await
                    .map_err(|error| error.to_string())?
                    .map_err(|error| format!("pane process source unavailable: {error:?}"))?;
            Ok(processes
                .panes
                .into_iter()
                .map(|pane| bmux_pane_runtime_state::PaneProcessIdentity {
                    session_id: bmux_session_models::SessionId(pane.session_id),
                    pane_id: pane.pane_id,
                    pid: pane.pid,
                    process_group_id: pane.process_group_id,
                })
                .collect())
        })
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
    fn events(&self) -> Option<Arc<EventBus>> {
        Self::events(self)
    }
    fn publish_theme_header(&self, settings: &ThemeHeaderSettings) -> Result<(), String> {
        let Some(events) = self.events() else {
            return Ok(());
        };
        events
            .publish_state(&THEME_HEADER_STATE_KIND, settings.clone())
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
        fn activate_channels(
            &self,
            _initial: MetricsSnapshot,
            _theme_header: ThemeHeaderSettings,
        ) -> Result<(), String> {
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
        fn pane_processes(&self) -> PaneProcesses<'_> {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }
        fn publish_metrics(&self, _snapshot: &MetricsSnapshot) -> Result<(), String> {
            Ok(())
        }
        fn publish_theme_header(&self, _settings: &ThemeHeaderSettings) -> Result<(), String> {
            Ok(())
        }
    }
    // The interfaces' generated providers, called the way the generated
    // dispatchers call them (`tests/both_modes.rs` runs them through a host).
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
    #[switchy_async::test]
    async fn metrics_state_and_worker_are_instance_owned() {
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

    #[test]
    fn adaptive_sample_interval_backs_off_under_high_cpu_and_caps_at_max() {
        let base = Duration::from_secs(1);
        assert_eq!(adaptive_sample_interval(base, 0.0), Duration::from_secs(1));
        assert_eq!(adaptive_sample_interval(base, 79.9), Duration::from_secs(1));
        assert_eq!(adaptive_sample_interval(base, 80.0), Duration::from_secs(2));
        assert_eq!(adaptive_sample_interval(base, 91.9), Duration::from_secs(2));
        assert_eq!(adaptive_sample_interval(base, 92.0), Duration::from_secs(4));
        assert_eq!(
            adaptive_sample_interval(base, 100.0),
            Duration::from_secs(4)
        );
        // Capped at MAX_SAMPLE_INTERVAL_MS even with large base interval.
        assert_eq!(
            adaptive_sample_interval(Duration::from_secs(30), 95.0),
            Duration::from_millis(MAX_SAMPLE_INTERVAL_MS)
        );
        // NaN does not trigger backoff.
        assert_eq!(
            adaptive_sample_interval(base, f32::NAN),
            Duration::from_secs(1)
        );
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sample_and_publish_skips_process_scan_when_no_watches_active() {
        struct CountingHost {
            pane_process_calls: std::sync::atomic::AtomicUsize,
        }
        impl PerformanceHost for CountingHost {
            fn activate_channels(
                &self,
                _initial: MetricsSnapshot,
                _theme_header: ThemeHeaderSettings,
            ) -> Result<(), String> {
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
            fn pane_processes(&self) -> PaneProcesses<'_> {
                self.pane_process_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(std::future::ready(Ok(Vec::new())))
            }
            fn publish_metrics(&self, _snapshot: &MetricsSnapshot) -> Result<(), String> {
                Ok(())
            }
            fn publish_theme_header(&self, _settings: &ThemeHeaderSettings) -> Result<(), String> {
                Ok(())
            }
        }
        let host = CountingHost {
            pane_process_calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let metrics = Mutex::new(MetricsState {
            watches: BTreeMap::new(),
            snapshot: MetricsSnapshot::default(),
            theme_header_settings: ThemeHeaderSettings::default(),
        });
        let (sampled, outcome) = sample_and_publish(&host, &metrics, None).await;
        outcome.unwrap();
        let system = sampled.expect("system returned").system;
        assert_eq!(
            host.pane_process_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "pane_processes should not be queried with no active watches"
        );
        assert!(
            system.processes().is_empty(),
            "process table should not be scanned when no watches are active"
        );
    }

    /// Samples are taken while a client is attached, or for a watch somebody
    /// asked for; the watch that is always there asks for none. A snapshot
    /// read in between is still a new one.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sampling_pauses_while_nobody_sees_the_figures() {
        use bmux_clients_plugin_api::clients_watching_v1::{STATE_KIND, Watching};
        struct BusHost(Arc<EventBus>);
        impl PerformanceHost for BusHost {
            fn activate_channels(
                &self,
                _: MetricsSnapshot,
                _: ThemeHeaderSettings,
            ) -> Result<(), String> {
                Ok(())
            }
            fn settings(&self) -> Result<PerformanceRuntimeSettings, String> {
                Err("unused".into())
            }
            fn set_settings(
                &self,
                _: &PerformanceRuntimeSettings,
            ) -> Result<PerformanceRuntimeSettings, String> {
                Err("unused".into())
            }
            fn pane_processes(&self) -> PaneProcesses<'_> {
                Box::pin(std::future::ready(Ok(Vec::new())))
            }
            fn publish_metrics(&self, _: &MetricsSnapshot) -> Result<(), String> {
                Ok(())
            }
            fn publish_theme_header(&self, _: &ThemeHeaderSettings) -> Result<(), String> {
                Ok(())
            }
            fn events(&self) -> Option<Arc<EventBus>> {
                Some(Arc::clone(&self.0))
            }
        }
        const GUARD: Duration = bmux_test_support::wait::HANG_GUARD;
        // Several of the header's intervals below.
        const PERIODS: Duration = Duration::from_millis(3_000);
        let watching =
            |watched: Vec<switchy_uuid::Uuid>, unwatched| Watching { watched, unwatched };
        let client = switchy_uuid::Uuid::from_u128(7);
        let bus = Arc::new(EventBus::new());
        bus.register_state_channel::<Watching>(STATE_KIND, watching(vec![], vec![]));
        bus.register_state_channel(METRICS_STATE_KIND, MetricsSnapshot::default());
        bus.register_channel::<MetricEvent>(METRIC_EVENT_KIND);
        let shown = bus
            .subscribe_state_json(&METRICS_STATE_KIND)
            .expect("something shows the figures");
        let plugin = PerformancePlugin::with_host(Arc::new(BusHost(Arc::clone(&bus))));
        plugin.activate_owner().unwrap();
        bmux_plugin_sdk::rt::time::timeout(GUARD, async {
            while plugin.demand.periodic(&plugin.metrics) {
                bmux_plugin_sdk::rt::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        plugin.handle_set_theme_header_settings(ThemeHeaderSettings {
            sample_interval_ms: 500,
            ..ThemeHeaderSettings::default()
        });
        let taken = || *plugin.demand.samples.borrow();
        let reached = async |count| {
            let mut samples = plugin.demand.samples.subscribe();
            bmux_plugin_sdk::rt::time::timeout(GUARD, samples.wait_for(|taken| *taken >= count))
                .await
                .unwrap()
                .unwrap();
        };
        // One sample may still be under way when the pause begins.
        let paused = taken();
        bmux_plugin_sdk::rt::time::sleep(PERIODS).await;
        assert!(taken() <= paused + 1, "nobody is attached");

        let paused = taken();
        let asked_at = epoch_millis_now();
        let asked = plugin.get_snapshot(&Call::detached()).await.unwrap();
        assert!(asked.sampled_at_epoch_ms >= asked_at, "a new sample");
        reached(paused + 1).await;

        // An unfocused client still shows the figures.
        bus.publish_state(&STATE_KIND, watching(vec![], vec![client]))
            .unwrap();
        reached(paused + 3).await;
        bus.publish_state(&STATE_KIND, watching(vec![], vec![]))
            .unwrap();
        while plugin.demand.periodic(&plugin.metrics) {
            bmux_plugin_sdk::rt::time::sleep(Duration::from_millis(5)).await;
        }
        let paused = taken();
        bmux_plugin_sdk::rt::time::sleep(PERIODS).await;
        assert!(taken() <= paused + 1, "the last client left");

        // A client is there again, but nothing shows the figures any more.
        drop(shown);
        bus.publish_state(&STATE_KIND, watching(vec![client], vec![]))
            .unwrap();
        bmux_plugin_sdk::rt::time::sleep(Duration::from_millis(200)).await;
        let paused = taken();
        bmux_plugin_sdk::rt::time::sleep(PERIODS).await;
        assert!(taken() <= paused + 1, "nothing shows the figures");
        // Whatever shows them next has new ones at once.
        let shown = bus.subscribe_state_json(&METRICS_STATE_KIND).unwrap();
        reached(paused + 1).await;
        reached(paused + 3).await;
        drop(shown);

        plugin.handle_start_watch(MetricWatch {
            id: "asked".into(),
            interval_ms: 500,
            ..MetricWatch::default()
        });
        reached(paused + 3).await;
        plugin.stop_worker().unwrap();
    }

    /// Kills and reaps the spawned tree when a test ends. The child leads its
    /// own process group, so the whole group is killed, not only the leader.
    #[cfg(unix)]
    struct ChildGuard(std::process::Child);
    #[cfg(unix)]
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            // The shell's built-in `kill`: not every system has `/bin/kill`
            // (NixOS), and a missing one would leak the group silently. No `--` before the group:
            // dash refuses it.
            let _ = std::process::Command::new("/bin/sh")
                .args(["-c", &format!("kill -KILL -{}", self.0.id())])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(unix)]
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
            // The group lives until `ChildGuard` kills it, however long sampling takes.
            .args(["-c", "sleep 100000 & (while :; do :; done) & wait"])
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn process tree");
        let child = ChildGuard(child);
        let root = child.0.id();
        let mut system = Sampler::primed(Some(&BTreeSet::from([root]))).expect("system metrics");
        let panes = || {
            vec![
                identity(10, Some(root)),
                identity(11, None),
                identity(12, Some(u32::MAX - 1)),
            ]
        };
        // The first sample only primes CPU accounting.
        let _ = sample_metrics(&mut system, Vec::new(), panes());
        // Sample until the tree is counted and its busy loop has run between
        // two samples; a loaded machine only delays that. CPU usage needs
        // time between samples, so this samples at a sampler's pace.
        let deadline = std::time::Instant::now() + bmux_test_support::wait::HANG_GUARD;
        let latest = loop {
            std::thread::sleep(Duration::from_millis(250));
            let latest = sample_metrics(&mut system, Vec::new(), panes());
            let pane = &latest.panes[&switchy_uuid::Uuid::from_u128(10)];
            if pane.process_count >= 3 && pane.cpu_raw_percent > 0.0 {
                break latest;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the process tree was never measured busy: {pane:?}"
            );
        };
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

    /// Each sample publishes metrics and keeps the system it sampled with.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn each_sample_publishes_metrics() {
        struct Published(Mutex<Vec<u64>>);
        impl PerformanceHost for Published {
            fn activate_channels(
                &self,
                _initial: MetricsSnapshot,
                _theme_header: ThemeHeaderSettings,
            ) -> Result<(), String> {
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
            fn pane_processes(&self) -> PaneProcesses<'_> {
                Box::pin(std::future::ready(Ok(Vec::new())))
            }
            fn publish_metrics(&self, snapshot: &MetricsSnapshot) -> Result<(), String> {
                self.0.lock().unwrap().push(snapshot.sampled_at_epoch_ms);
                Ok(())
            }
            fn publish_theme_header(&self, _settings: &ThemeHeaderSettings) -> Result<(), String> {
                Ok(())
            }
        }
        let host = Published(Mutex::new(Vec::new()));
        let metrics = Mutex::new(MetricsState::default());
        let mut system = None;
        for _ in 0..2 {
            let (sampled, outcome) = sample_and_publish(&host, &metrics, system.take()).await;
            outcome.unwrap();
            system = sampled;
            assert!(system.is_some());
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
