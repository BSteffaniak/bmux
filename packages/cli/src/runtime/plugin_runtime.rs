mod event_queue;
pub(super) mod installed;
mod kernel_policy;
mod live;
mod live_change;
mod owned_frontends;
pub(super) use event_queue::{
    STARTING_WAIT, STOP_EVENTS_LIMIT, dispatch_event, dispatch_stopping_event,
};
pub(super) use live::{LiveFacts, LivePlugin, LivePlugins, PluginSnapshot};
#[cfg(test)]
pub(super) use live_change::kept_document;
pub(super) use live_change::{
    ConfigChanges, PluginChanges, PluginHost, PluginProblems, SettingsRefusals, running_plugins,
};
pub(super) use owned_frontends::OwnedFrontends;
mod process_host;
#[cfg(feature = "bundled-plugin-recording")]
pub(super) mod recording_binding;
mod selected;
mod started;
pub(super) use selected::{HostSelection, ProductionPlugin};
pub(super) use started::Start;

use bmux_attach_input_protocol::extension_points::presentation_v1 as presentation_point;
use bmux_client::ServerEvent;
use bmux_config::{BmuxConfig, ConfigPaths, PluginSourceConfig};
use bmux_error::{Context, Result};
use bmux_plugin::{PluginManifest, PluginRegistry, PluginRuntime, load_process_plugin};
use bmux_plugin_runtime::run_shared::RunShared;
use bmux_plugin_sdk::{
    CURRENT_PLUGIN_ABI_VERSION, CURRENT_PLUGIN_API_VERSION, HostConnectionInfo, HostMetadata,
    HostScope, NativeCommandContext, NativeLifecycleContext, PluginCommandOutcome, PluginEvent,
    PluginEventKind, RegisteredService,
    perf_telemetry::{PhaseChannel, PhasePayload, emit as emit_phase_timing},
};
use bmux_server::HostEvent;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use switchy_log::warn;
use switchy_time::Instant;

use super::{
    KernelClientFactory, available_capability_providers, available_service_descriptors,
    core_provided_capabilities, enter_host_kernel_client_factory, enter_host_kernel_connection,
    host_kernel_bridge, plugin_commands::PluginCommandRegistry, plugin_host, server_event_name,
    service_descriptors_from_declarations,
};

/// One explicitly resolved command runtime. Its runtime owner is supplied by
/// whoever built it, never rediscovered from task-local or thread context.
///
/// A clone shares what was resolved: every event a plugin receives, and every
/// command, takes one along.
#[derive(Debug, Clone)]
pub struct RuntimeCommandState {
    /// Explicit CLI target, retained only for this standalone command invocation.
    connection_target: Option<String>,
    pub(super) runtime_owner: Option<crate::runtime_owner::WeakRuntimeOwner>,
    resolved: Arc<ResolvedCommandState>,
}

/// The configuration and the plugins a [`RuntimeCommandState`] resolves against.
#[derive(Debug)]
pub struct ResolvedCommandState {
    pub(super) config: BmuxConfig,
    pub(super) paths: ConfigPaths,
    pub(super) registry: Arc<PluginRegistry>,
    pub(super) enabled_plugins: Vec<String>,
    pub(super) available_capability_providers: BTreeMap<HostScope, bmux_plugin::CapabilityProvider>,
    pub(super) available_capability_names: Vec<String>,
    pub(super) available_services: Vec<RegisteredService>,
    pub(super) plugin_search_roots: Vec<String>,
    pub(super) registered_plugin_infos: Vec<bmux_plugin_sdk::RegisteredPluginInfo>,
}

impl std::ops::Deref for RuntimeCommandState {
    type Target = ResolvedCommandState;

    fn deref(&self) -> &Self::Target {
        &self.resolved
    }
}

impl RuntimeCommandState {
    /// Whether the plugin declares that `command` owns the terminal.
    pub(super) fn command_owns_terminal(&self, plugin_id: &str, command: &str) -> bool {
        self.registry.get(plugin_id).is_some_and(|plugin| {
            let mut commands = plugin.declaration.commands.iter();
            commands.any(|declared| declared.name == command && declared.owns_terminal)
        })
    }

    /// The explicit CLI target of this standalone command, if any.
    pub(super) fn connection_target(&self) -> Option<&str> {
        self.connection_target.as_deref()
    }

    /// This runtime with `config` and the plugins of `registry` instead of its own.
    pub(super) fn with(&self, config: BmuxConfig, registry: PluginRegistry) -> Result<Self> {
        let state = Self {
            connection_target: self.connection_target.clone(),
            runtime_owner: self.runtime_owner.clone(),
            ..compose_runtime_command_state(config, self.paths.clone(), Arc::new(registry), None)?
        };
        mark_runtime_command_state_remote(&state);
        Ok(state)
    }
}

// simulation-safe: a simulated thread is one of its own, and no thread serves two processes
thread_local! {
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static RUNTIME_COMMAND_STATE_CACHE: RefCell<Option<RuntimeCommandState>> = const { RefCell::new(None) };
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static LOADED_PLUGIN_CACHE: RefCell<BTreeMap<String, Rc<ProductionPlugin>>> = const { RefCell::new(BTreeMap::new()) };
}

// One plugin runtime scope, loader and host registrations per process, never per OS
// thread: nested plugin commands run on callback threads, and a thread-local
// scope made their instances a "different runtime" from their parent entry,
// so child callback binding was rejected.
static EXECUTION_LOADER: RunShared<bmux_plugin::NativePluginLoader> =
    RunShared::new(bmux_plugin::NativePluginLoader::new);
static EXECUTION_SCOPE: RunShared<bmux_plugin_runtime::PluginRuntimeScopeId> =
    RunShared::new(bmux_plugin_runtime::PluginRuntimeScopeId::new);
static COMMAND_REGISTRATIONS: RunShared<bmux_plugin::ActivationRegistrationRegistry> =
    RunShared::new(bmux_plugin::ActivationRegistrationRegistry::new);

/// The command host's recording ports, selected with the first command's
/// configuration (as a server selects its own once).
fn command_recording(
    state: &RuntimeCommandState,
) -> Option<super::recording_bridge::RecordingHostPorts> {
    // simulation-safe: one per run
    static PORTS: RunShared<
        switchy_thread::sync::OnceLock<Option<super::recording_bridge::RecordingHostPorts>>,
    > = RunShared::new(Default::default);
    let ports = PORTS.get();
    ports
        .get_or_init(|| {
            super::recording_bridge::RecordingHostPorts::new(
                &super::recording_bridge::command_configuration(&state.config, &state.paths),
            )
            .inspect_err(|error| {
                warn!(%error, "recording ports not offered to the command host");
            })
            .ok()
        })
        .clone()
}

/// The directories this host runs with, as plugins receive them.
pub(super) fn host_connection_info(paths: &ConfigPaths) -> HostConnectionInfo {
    HostConnectionInfo {
        config_dir: paths.config_dir.to_string_lossy().into_owned(),
        config_dir_candidates: paths
            .config_dir_candidates()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        runtime_dir: paths.runtime_dir.to_string_lossy().into_owned(),
        data_dir: paths.data_dir.to_string_lossy().into_owned(),
        state_dir: paths.state_dir.to_string_lossy().into_owned(),
    }
}

pub(super) fn plugin_host_metadata() -> HostMetadata {
    HostMetadata {
        product_name: "bmux".to_string(),
        product_version: env!("CARGO_PKG_VERSION").to_string(),
        plugin_api_version: CURRENT_PLUGIN_API_VERSION,
        plugin_abi_version: CURRENT_PLUGIN_ABI_VERSION,
    }
}

pub(super) fn plugin_host_for_declaration(
    declaration: &bmux_plugin::PluginDeclaration,
    paths: &ConfigPaths,
    config: &BmuxConfig,
    available_services: Vec<RegisteredService>,
) -> plugin_host::CliPluginHost {
    plugin_host::CliPluginHost::for_plugin(
        declaration.id.as_str(),
        plugin_host_metadata(),
        paths,
        config.clone(),
        declaration.required_capabilities.clone(),
        declaration.provided_capabilities.clone(),
        available_services,
    )
    .with_typed_services(typed_service_registry_snapshot())
}

#[cfg(test)]
pub(super) fn validate_configured_plugins(config: &BmuxConfig, paths: &ConfigPaths) -> Result<()> {
    let registry = scan_available_plugins(config, paths)?;
    validate_enabled_plugins(config, &registry)
}

/// Construct the enabled bundled command graph without discovering user plugins or running commands.
///
/// # Errors
/// Returns an error for inconsistent plugin declarations or command ownership.
#[cfg(feature = "docs-test")]
pub fn bundled_cli_command_for_docs() -> Result<bmux_cli_args::Command> {
    use bmux_cli_args::Parser as _;
    let mut registry = PluginRegistry::new();
    let mut config = BmuxConfig::default();
    register_selected_bundled_plugins(&mut registry, &config.plugins.sources)?;
    config.plugins.enabled = effective_enabled_plugins(&config, &registry);
    PluginCommandRegistry::build(&config, &registry)?
        .augment_command(bmux_cli_schema::Cli::command())
}

/// The bundled plugin registry and the default configuration that enables it,
/// as a fresh installation sees them, without discovering user plugins.
#[cfg(all(
    test,
    feature = "bundled-plugins",
    feature = "web",
    feature = "device-seal",
    not(feature = "bench")
))]
pub(super) fn bundled_command_inputs() -> Result<(BmuxConfig, PluginRegistry)> {
    let mut registry = PluginRegistry::new();
    let mut config = BmuxConfig::default();
    register_selected_bundled_plugins(&mut registry, &config.plugins.sources)?;
    config.plugins.enabled = effective_enabled_plugins(&config, &registry);
    Ok((config, registry))
}

/// Declare statically-linked bundled plugins from a single table.
///
/// Declares bundled implementations once for inert shared-definition registration
/// and bundled client-adapter discovery. Every entry names the plugin-owned
/// `plugin_definition()` that generated dynamic packaging also uses, so bundled
/// and dynamic builds share one implementation. Each declaration remains
/// feature-gated for no-plugin builds.
macro_rules! declare_bundled_plugins {
    ($(
        feature = $feature:literal,
        id = $plugin_id:literal,
        definition = $definition:expr
        $(, kernel_policy = $kernel_policy:expr)?;
    )*) => {
        /// Each bundled plugin and the feature that bundles it.
        #[cfg(all(test, feature = "bundled-plugins"))]
        const BUNDLED_PLUGIN_FEATURES: &[(&str, &str)] = &[$(($plugin_id, $feature)),*];

        #[cfg(test)]
        #[allow(unused_variables, clippy::missing_const_for_fn)]
        fn register_static_bundled_plugins(registry: &mut PluginRegistry) {
            register_selected_bundled_plugins(registry, &BTreeMap::new())
                .expect("bundled declarations must register");
        }

        #[allow(unused_variables, clippy::missing_const_for_fn)]
        fn register_selected_bundled_plugins(
            registry: &mut PluginRegistry,
            sources: &BTreeMap<String, PluginSourceConfig>,
        ) -> Result<()> {
            $(
                #[cfg(feature = $feature)]
                if !matches!(sources.get($plugin_id), Some(PluginSourceConfig::Dynamic { .. })) {
                    // Scans recur (keybinding merges, attach startup); build
                    // each definition once per process.
                    let manifest = match registered_bundled_manifest($plugin_id)? {
                        Some(manifest) => manifest,
                        None => register_bundled_definition($plugin_id, $definition)?,
                    };
                    registry.register_bundled_manifest(&manifest)
                        .with_context(|| format!("failed registering bundled plugin '{}'", $plugin_id))?;
                }
            )*
            Ok(())
        }

        #[allow(unused_variables, clippy::missing_const_for_fn)]
        fn trusted_bundled_kernel_policy(
            plugin: &bmux_plugin::RegisteredPlugin,
        ) -> bmux_plugin_sdk::Result<Option<kernel_policy::TrustedKernelPolicy>> {
            if !plugin.bundled_static {
                // A native override never inherits policy from its logical ID.
                // Explicit selected-artifact approval requires a separate entry.
                return Ok(None);
            }
            $(
                $(
                    #[cfg(feature = $feature)]
                    if plugin.manifest.id == $plugin_id {
                        let artifact = bmux_plugin::NativePluginLoader::registered_definition($plugin_id)?
                            .ok_or_else(|| bmux_plugin_sdk::PluginError::ServiceProtocol {
                                details: "trusted composition definition unavailable".into(),
                            })?;
                        return kernel_policy::TrustedKernelPolicy::bundled(artifact.metadata(), $kernel_policy).map(Some);
                    }
                )?
            )*
            Ok(None)
        }

    };
}

/// The marketplace, which publishes files without knowing what they are: this program does.
#[cfg(feature = "bundled-plugin-marketplace")]
fn marketplace_definition() -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_marketplace_plugin::set_resource_check(crate::shader_packs::check);
    bmux_marketplace_plugin::plugin_definition()
}

#[cfg_attr(
    not(feature = "bundled-plugins"),
    allow(dead_code, reason = "used once per compiled-in bundled plugin")
)]
/// The embedded manifest of a bundled definition this process already
/// registered. The static definition registry refuses a second definition for
/// an ID, so the first registration's identity check covers every later scan.
pub(super) fn registered_bundled_manifest(plugin_id: &str) -> Result<Option<String>> {
    bmux_plugin::NativePluginLoader::registered_definition(plugin_id)?
        .map(|existing| {
            existing
                .metadata()
                .manifest_toml
                .clone()
                .context("bundled definition has no embedded manifest")
        })
        .transpose()
}

#[cfg_attr(
    not(any(test, feature = "bundled-plugins")),
    allow(dead_code, reason = "used once per compiled-in bundled plugin")
)]
fn register_bundled_definition(
    plugin_id: &str,
    definition: bmux_plugin_sdk::definition::PluginDefinition,
) -> Result<String> {
    // simulation-safe: one per run
    static REGISTERING: RunShared<switchy_thread::sync::Mutex<()>> =
        RunShared::new(Default::default);
    bmux_error::ensure!(
        definition.metadata.plugin_id == plugin_id,
        "bundled definition identity differs from declaration '{plugin_id}'"
    );
    let embedded = definition
        .metadata
        .manifest_toml
        .as_deref()
        .context("bundled definition has no embedded manifest")?;
    // The embedded manifest is generated from the plugin's BPDL world; the
    // application registers it verbatim and never repairs contract metadata.
    let embedded = embedded.to_owned();
    // The registry refuses a second definition, so of two threads that both found
    // none, the later one must see the first one's.
    let registering = REGISTERING.get();
    let registering = registering
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = bmux_plugin::NativePluginLoader::registered_definition(plugin_id)? {
        bmux_error::ensure!(
            existing.metadata() == &definition.metadata,
            "conflicting bundled definition for '{plugin_id}'"
        );
    } else {
        bmux_plugin::NativePluginLoader::register_definition(definition)?;
    }
    drop(registering);
    Ok(embedded)
}

/// Register the client-side adapters of the enabled bundled plugins.
fn install_static_bundled_client_adapters(enabled: &[String]) {
    for plugin_id in enabled {
        install_bundled_client_adapter(plugin_id);
    }
}

/// Register an optional client-side adapter owned by one bundled plugin. Plugins
/// without a client adapter, or not compiled into this build, are ignored.
// Every adapter is feature-gated; with none compiled in, the body is empty.
#[allow(unused_variables, clippy::missing_const_for_fn)]
fn install_bundled_client_adapter(plugin_id: &str) {
    #[cfg(feature = "bundled-plugin-pane-runtime")]
    if plugin_id == "bmux.pane_runtime" {
        crate::runtime::attach::provider::register_plugin_provider(
            bmux_pane_runtime_plugin::observation::provider(),
        );
    }
}

declare_bundled_plugins! {
    feature = "bundled-plugin-clients",
    id = "bmux.clients",
    definition = bmux_clients_plugin::plugin_definition(),
    kernel_policy = bmux_clients_plugin::authorize_kernel_request;

    feature = "bundled-plugin-clipboard",
    id = "bmux.clipboard",
    definition = bmux_clipboard_plugin::plugin_definition();

    feature = "bundled-plugin-cluster",
    id = "bmux.cluster",
    definition = bmux_cluster_plugin::plugin_definition();

    feature = "bundled-plugin-connections",
    id = "bmux.connections",
    definition = bmux_connections_plugin::plugin_definition();

    feature = "bundled-plugin-machines",
    id = "bmux.machines",
    definition = bmux_machines_plugin::plugin_definition();

    feature = "bundled-plugin-boat",
    id = "bmux.boat",
    definition = bmux_boat_plugin::plugin_definition();

    feature = "bundled-plugin-ssh",
    id = "bmux.ssh",
    definition = bmux_ssh_plugin::plugin_definition();

    feature = "bundled-plugin-github-machines",
    id = "bmux.github-machines",
    definition = bmux_github_machines_plugin::plugin_definition();

    feature = "bundled-plugin-js",
    id = "bmux.js",
    definition = bmux_js_plugin::plugin_definition();

    feature = "bundled-plugin-ports",
    id = "bmux.ports",
    definition = bmux_ports_plugin::plugin_definition();

    feature = "bundled-plugin-command-palette",
    id = "bmux.command_palette",
    definition = bmux_command_palette_plugin::plugin_definition();

    feature = "bundled-plugin-contexts",
    id = "bmux.contexts",
    definition = bmux_contexts_plugin::plugin_definition();

    feature = "bundled-plugin-control-catalog",
    id = "bmux.control_catalog",
    definition = bmux_control_catalog_plugin::plugin_definition();

    feature = "bundled-plugin-performance",
    id = "bmux.performance",
    definition = bmux_performance_plugin::plugin_definition();

    feature = "bundled-plugin-permissions",
    id = "bmux.permissions",
    definition = bmux_permissions_plugin::plugin_definition();

    feature = "bundled-plugin-cli",
    id = "bmux.plugin_cli",
    definition = bmux_plugin_cli_plugin::plugin_definition();

    feature = "bundled-plugin-marketplace",
    id = "bmux.marketplace",
    definition = marketplace_definition();

    feature = "bundled-plugin-prompted-actions",
    id = "bmux.prompted_actions",
    definition = bmux_prompted_actions_plugin::plugin_definition();

    feature = "bundled-plugin-recording",
    id = "bmux.recording",
    definition = recording_binding::unbound_definition();

    feature = "bundled-plugin-sessions",
    id = "bmux.sessions",
    definition = bmux_sessions_plugin::plugin_definition();

    feature = "bundled-plugin-shaders",
    id = "bmux.shaders",
    definition = bmux_shaders_plugin::plugin_definition();

    feature = "bundled-plugin-playbook",
    id = "bmux.playbook",
    definition = bmux_playbook_plugin::plugin_definition();

    feature = "bundled-plugin-broadcast",
    id = "bmux.broadcast",
    definition = bmux_broadcast_plugin::plugin_definition();

    feature = "bundled-plugin-presenter",
    id = "bmux.presenter",
    definition = bmux_presenter_plugin::plugin_definition();

    feature = "bundled-plugin-finder",
    id = "bmux.finder",
    definition = bmux_finder_plugin::plugin_definition();

    feature = "bundled-plugin-feedback",
    id = "bmux.feedback",
    definition = bmux_feedback_plugin::plugin_definition();

    feature = "bundled-plugin-pane-runtime",
    id = "bmux.pane_runtime",
    definition = bmux_pane_runtime_plugin::plugin_definition();

    feature = "bundled-plugin-application-resurrection",
    id = "bmux.application_resurrection",
    definition = bmux_application_resurrection_plugin::plugin_definition();

    feature = "bundled-plugin-snapshot",
    id = "bmux.snapshot",
    definition = bmux_snapshot_plugin::plugin_definition();

    feature = "bundled-plugin-sidebar",
    id = "bmux.sidebar",
    definition = bmux_sidebar_plugin::plugin_definition();

    feature = "bundled-plugin-agents",
    id = "bmux.agents",
    definition = bmux_agents_plugin::plugin_definition();

    feature = "bundled-plugin-tab-bar",
    id = "bmux.tab_bar",
    definition = bmux_tab_bar_plugin::plugin_definition();

    feature = "bundled-plugin-theme",
    id = "bmux.theme",
    definition = bmux_theme_plugin::plugin_definition();

    feature = "bundled-plugin-windows",
    id = "bmux.tabs",
    definition = bmux_tabs_plugin::plugin_definition();

    feature = "bundled-plugin-workspaces",
    id = "bmux.workspaces",
    definition = bmux_workspaces_plugin::plugin_definition();

    feature = "bundled-plugin-decoration",
    id = "bmux.decoration",
    definition = bmux_decoration_plugin::plugin_definition();
}

/// Load one selected implementation into this host's scoped executor. Not
/// activated: production callers use [`with_activated_local_plugin`].
#[cfg(test)]
#[allow(clippy::result_large_err)] // Plugin error types carry context payloads
pub(super) fn load_plugin(
    plugin: &bmux_plugin::RegisteredPlugin,
    host: &HostMetadata,
    available_capabilities: &std::collections::BTreeMap<HostScope, bmux_plugin::CapabilityProvider>,
    config: &BmuxConfig,
) -> bmux_plugin_sdk::Result<ProductionPlugin> {
    let state = selected_command_state().map_err(|error| {
        bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: format!("selected loader requires resolved runtime paths: {error:#}"),
        }
    })?;
    load_plugin_with_definitions(
        plugin,
        host,
        available_capabilities,
        config,
        &BTreeMap::new(),
        &state,
        None,
    )
}

#[allow(clippy::result_large_err)] // Preserve the loader's public error contract.
fn load_plugin_with_definitions(
    plugin: &bmux_plugin::RegisteredPlugin,
    host: &HostMetadata,
    available_capabilities: &BTreeMap<HostScope, bmux_plugin::CapabilityProvider>,
    config: &BmuxConfig,
    definitions: &BTreeMap<String, bmux_plugin_sdk::definition::PluginDefinition>,
    state: &RuntimeCommandState,
    cli_command: Option<&str>,
) -> bmux_plugin_sdk::Result<ProductionPlugin> {
    let approvals = kernel_policy::load_native_approvals(&state.paths)?;
    EXECUTION_LOADER.with(|loader| {
        ProductionPlugin::load(
            plugin,
            host,
            available_capabilities,
            config,
            execution_owner(loader, state, definitions, approvals.as_ref(), cli_command),
        )
    })
}

/// Load `plugin`'s `role` component for an instance a host keeps: created for
/// no single command, so it serves every command its owner routes to it.
fn load_kept_component(
    plugin: &bmux_plugin::RegisteredPlugin,
    state: &RuntimeCommandState,
    definitions: &BTreeMap<String, bmux_plugin_sdk::definition::PluginDefinition>,
    role: bmux_plugin_sdk::definition::ComponentRole,
) -> bmux_plugin_sdk::Result<ProductionPlugin> {
    let approvals = kernel_policy::load_native_approvals(&state.paths)?;
    EXECUTION_LOADER.with(|loader| {
        ProductionPlugin::load_component(
            plugin,
            &plugin_host_metadata(),
            &state.available_capability_providers,
            &state.config,
            execution_owner(loader, state, definitions, approvals.as_ref(), None),
            role,
        )
    })
}

fn execution_owner<'a>(
    loader: &'a bmux_plugin::NativePluginLoader,
    state: &'a RuntimeCommandState,
    definitions: &'a BTreeMap<String, bmux_plugin_sdk::definition::PluginDefinition>,
    approval_store: Option<&'a bmux_config::artifact_approval::ArtifactApprovalStore>,
    cli_command: Option<&'a str>,
) -> selected::ExecutionOwner<'a> {
    selected::ExecutionOwner {
        cli_command,
        runtime_owner: state
            .runtime_owner
            .as_ref()
            .and_then(crate::runtime_owner::WeakRuntimeOwner::upgrade),
        runtime: *EXECUTION_SCOPE.get(),
        registrations: COMMAND_REGISTRATIONS.with(Clone::clone),
        // The command host offers the recording plugin its configuration and
        // sink slot as the server does, through the recording ports.
        recording: command_recording(state),
        loader,
        definitions,
        approval_store,
        runtime_dir: &state.paths.runtime_dir,
    }
}

/// The plugins this machine offers.
///
/// # Errors
/// A plugin the configuration names, or one beside the executable, is broken.
/// An installed plugin that cannot run is left out instead.
pub fn scan_available_plugins(config: &BmuxConfig, paths: &ConfigPaths) -> Result<PluginRegistry> {
    scan_plugins(config, paths).map(|(registry, _)| registry)
}

/// [`scan_available_plugins`] with the installed plugins it left out.
// Keep discovery, source precedence and its timing receipt in one auditable pass.
#[allow(clippy::too_many_lines)]
fn scan_plugins(
    config: &BmuxConfig,
    paths: &ConfigPaths,
) -> Result<(PluginRegistry, installed::Problems)> {
    let total_started = Instant::now();
    let workspace_bundled_root = workspace_bundled_plugin_root();
    let search_paths = resolve_plugin_search_paths(config, paths);
    let search_root_count = search_paths.len();
    let discover_started = Instant::now();
    let reports = bmux_plugin::discover_plugin_manifests_in_roots(&search_paths)?;
    let discover_us = discover_started.elapsed().as_micros();
    let manifest_count = reports
        .iter()
        .map(|report| report.manifest_paths.len())
        .sum::<usize>();
    let mut registry = PluginRegistry::new();

    let static_started = Instant::now();
    // Register statically-linked bundled plugins first (behind feature flags).
    register_selected_bundled_plugins(&mut registry, &config.plugins.sources)?;
    // Resolve explicit selections before ambient discovery. Neither duplicate
    // search results nor workspace artifacts may replace a selected source.
    register_selected_dynamic_plugins(&mut registry, config)?;
    let static_register_us = static_started.elapsed().as_micros();
    let static_bundled_count = registry
        .iter()
        .filter(|plugin| plugin.bundled_static)
        .count();

    let filesystem_started = Instant::now();
    let mut filesystem_registered_count = 0_usize;
    let mut inventory = bmux_plugin::PluginCandidateInventory::new();
    for plugin in registry.iter() {
        inventory.add_registered_plugin(plugin)?;
    }
    for report in reports {
        for manifest_path in report.manifest_paths {
            match PluginManifest::from_path(&manifest_path) {
                Ok(mut manifest) => {
                    if config.plugins.sources.contains_key(&manifest.id) {
                        continue;
                    }
                    if let Some(entry_path) = manifest.resolve_entry_path(
                        manifest_path
                            .parent()
                            .unwrap_or_else(|| std::path::Path::new(".")),
                    ) && !switchy_fs::exists(&entry_path)
                        && workspace_bundled_root
                            .as_ref()
                            .is_some_and(|root| report.search_root == *root)
                        && let Ok(executable) = super::script_name::executable()
                        && let Some(executable_dir) = executable.parent()
                        && let Some(entry) = manifest.entry.as_ref()
                    {
                        let executable_candidate = executable_dir.join(entry);
                        if switchy_fs::exists(&executable_candidate) {
                            manifest.entry = Some(executable_candidate);
                        }
                    }
                    inventory
                        .add_dynamic_manifest(&report.search_root, &manifest_path, manifest)
                        .with_context(|| {
                            format!("failed inventorying plugin {}", manifest_path.display())
                        })?;
                }
                Err(error) => {
                    warn!(
                        "skipping unreadable plugin manifest {} during enabled-plugin scan: {error}",
                        manifest_path.display()
                    );
                }
            }
        }
    }
    // Default preference chooses bundled when present; otherwise more than one
    // dynamic artifact is an explicit ambiguity, never directory-order policy.
    let candidate_ids = inventory
        .iter()
        .map(|candidate| candidate.plugin.manifest.id.clone())
        .collect::<std::collections::BTreeSet<_>>();
    for plugin_id in candidate_ids {
        if registry.get(&plugin_id).is_some() {
            continue;
        }
        let selected = inventory
            .select(&bmux_plugin::PluginSelectionRequest {
                plugin_id: plugin_id.clone(),
                role: inventory_component_role(
                    &inventory,
                    &plugin_id,
                    &bmux_plugin::PluginCandidatePreference::Default,
                )?,
                preference: bmux_plugin::PluginCandidatePreference::Default,
                plugin_api: CURRENT_PLUGIN_API_VERSION,
                native_abi: CURRENT_PLUGIN_ABI_VERSION,
                contracts: Vec::new(),
            })
            .with_context(|| format!("failed selecting plugin '{plugin_id}'"))?;
        registry.register_selected_candidate(&selected)?;
        filesystem_registered_count += 1;
    }
    // Last, so that an installed plugin never takes the place of another.
    let problems = installed::register(&mut registry, config, paths);
    let filesystem_register_us = filesystem_started.elapsed().as_micros();
    emit_plugin_runtime_phase_timing(
        &PhasePayload::new("plugin.registry_scan")
            .field("search_root_count", search_root_count)
            .field("manifest_count", manifest_count)
            .field("static_bundled_count", static_bundled_count)
            .field("filesystem_registered_count", filesystem_registered_count)
            .field("discover_us", discover_us)
            .field("static_register_us", static_register_us)
            .field("filesystem_register_us", filesystem_register_us)
            .field("total_us", total_started.elapsed().as_micros())
            .finish(),
    );
    Ok((registry, problems))
}

/// Resolve explicit sources without modifying ambient discovery precedence.
/// Errors are fatal: an unavailable selected artifact is never a fallback signal.
fn register_selected_dynamic_plugins(
    registry: &mut PluginRegistry,
    config: &BmuxConfig,
) -> Result<()> {
    // Reuse the host inventory's canonical locator, identity, compatibility and
    // role checks; source selection must not acquire a second CLI implementation.
    let mut inventory = bmux_plugin::PluginCandidateInventory::new();
    for plugin in registry.iter() {
        inventory.add_registered_plugin(plugin)?;
    }
    for (plugin_id, source) in &config.plugins.sources {
        let preference = match source {
            PluginSourceConfig::Bundled => bmux_plugin::PluginCandidatePreference::Bundled,
            PluginSourceConfig::Dynamic { manifest } => {
                inventory
                    .add_dynamic_manifest_path_for_plugin(plugin_id, manifest)
                    .with_context(|| {
                        format!("failed inventorying selected source for plugin '{plugin_id}'")
                    })?;
                bmux_plugin::PluginCandidatePreference::Dynamic {
                    manifest_path: manifest.clone(),
                }
            }
        };
        let selected = inventory
            .select(&bmux_plugin::PluginSelectionRequest {
                plugin_id: plugin_id.clone(),
                role: inventory_component_role(&inventory, plugin_id, &preference)?,
                preference,
                plugin_api: CURRENT_PLUGIN_API_VERSION,
                native_abi: CURRENT_PLUGIN_ABI_VERSION,
                contracts: Vec::new(),
            })
            .with_context(|| format!("failed selecting source for plugin '{plugin_id}'"))?;
        if matches!(source, PluginSourceConfig::Dynamic { .. }) {
            let plugin = &selected.candidate().plugin;
            bmux_error::ensure!(
                plugin.manifest.runtime == PluginRuntime::Native,
                "selected dynamic plugin '{plugin_id}' must declare native runtime"
            );
            bmux_error::ensure!(
                registered_plugin_entry_exists(plugin),
                "selected dynamic plugin '{plugin_id}' entry is not a file or is missing"
            );
            registry.register_selected_candidate(&selected)?;
        }
    }
    Ok(())
}

/// Select the deployed component before compatibility negotiation. Dual-role
/// declarations explicitly provide a backend; frontend-only declarations must
/// execute as frontend, never by retrying a failed backend selection.
fn deployed_component_role(
    manifest: &PluginManifest,
) -> std::result::Result<
    bmux_plugin_sdk::definition::ComponentRole,
    Box<bmux_plugin_sdk::PluginError>,
> {
    use bmux_plugin_sdk::definition::ComponentRole;
    match manifest.component_roles.as_slice() {
        [ComponentRole::Frontend] => Ok(ComponentRole::Frontend),
        roles if roles.contains(&ComponentRole::Backend) => Ok(ComponentRole::Backend),
        _ => Err(Box::new(bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: format!(
                "plugin '{}' has no unambiguous deployed component role",
                manifest.id
            ),
        })),
    }
}

fn inventory_component_role(
    inventory: &bmux_plugin::PluginCandidateInventory,
    plugin_id: &str,
    preference: &bmux_plugin::PluginCandidatePreference,
) -> Result<bmux_plugin_sdk::definition::ComponentRole> {
    use bmux_plugin::{PluginCandidatePreference, PluginCandidateSource};
    let candidates = inventory
        .iter()
        .filter(|candidate| candidate.plugin.manifest.id == plugin_id)
        .collect::<Vec<_>>();
    let bundled = candidates
        .iter()
        .any(|candidate| candidate.source == PluginCandidateSource::Bundled);
    let override_path = match preference {
        PluginCandidatePreference::Dynamic { manifest_path } => {
            Some(switchy_fs::sync::canonicalize(manifest_path)?)
        }
        PluginCandidatePreference::Default | PluginCandidatePreference::Bundled => None,
    };
    let mut eligible = candidates.into_iter().filter(|candidate| match preference {
        PluginCandidatePreference::Default => !bundled || candidate.source == PluginCandidateSource::Bundled,
        PluginCandidatePreference::Bundled => candidate.source == PluginCandidateSource::Bundled,
        PluginCandidatePreference::Dynamic { .. } => matches!(&candidate.source,
            PluginCandidateSource::Dynamic { manifest_path } if Some(manifest_path) == override_path.as_ref()),
    });
    let candidate = eligible
        .next()
        .with_context(|| format!("no candidates for '{plugin_id}'"))?;
    bmux_error::ensure!(
        eligible.next().is_none(),
        "ambiguous candidates for '{plugin_id}'; select an explicit manifest"
    );
    Ok(deployed_component_role(&candidate.plugin.manifest)?)
}

pub(super) fn initialize_native_runtime_state(
    config: BmuxConfig,
    paths: ConfigPaths,
    runtime_owner: &crate::runtime_owner::RuntimeOwner,
) -> Result<()> {
    let registry = Arc::new(scan_available_plugins(&config, &paths)?);
    install_enabled_client_adapters(&config, &registry, &paths);
    // The embedding host hands over the owner of the runtime its attachments
    // run on: the instances they keep (presentations, frontends of commands)
    // execute on it, and it outlives them.
    let state = build_runtime_command_state(config, paths, registry, Some(runtime_owner))?;
    RUNTIME_COMMAND_STATE_CACHE.with(|slot| *slot.borrow_mut() = Some(state));
    Ok(())
}

pub(super) fn initialize_server_command_state(
    config: &BmuxConfig,
    paths: &ConfigPaths,
    registry: &PluginRegistry,
    runtime_owner: Option<&crate::runtime_owner::RuntimeOwner>,
) -> Result<()> {
    let state = build_runtime_command_state(
        config.clone(),
        paths.clone(),
        Arc::new(registry.clone()),
        runtime_owner,
    )?;
    replace_server_command_state(state);
    Ok(())
}

/// Resolve this thread's commands against `state` from now on.
fn replace_server_command_state(state: RuntimeCommandState) {
    RUNTIME_COMMAND_STATE_CACHE.with(|slot| *slot.borrow_mut() = Some(state));
}

pub(super) struct SelectedCommandStateGuard(Option<RuntimeCommandState>);

impl SelectedCommandStateGuard {
    pub(super) fn enter(state: &RuntimeCommandState) -> Self {
        Self(RUNTIME_COMMAND_STATE_CACHE.with(|slot| slot.replace(Some(state.clone()))))
    }
}

impl Drop for SelectedCommandStateGuard {
    fn drop(&mut self) {
        RUNTIME_COMMAND_STATE_CACHE.with(|slot| {
            slot.replace(self.0.take());
        });
    }
}

pub(super) fn selected_command_state() -> Result<RuntimeCommandState> {
    RUNTIME_COMMAND_STATE_CACHE
        .with(|slot| slot.borrow().clone())
        .context("no explicitly initialized command runtime for scoped CLI executor")
}

fn runtime_command_state() -> Result<RuntimeCommandState> {
    RUNTIME_COMMAND_STATE_CACHE.with(|slot| {
        if let Some(state) = slot.borrow().clone() {
            return Ok(state);
        }

        let config_started = Instant::now();
        let config = BmuxConfig::load()?;
        let paths = ConfigPaths::default();
        let config_us = config_started.elapsed().as_micros();
        let scan_started = Instant::now();
        let registry = Arc::new(scan_available_plugins(&config, &paths)?);
        let scan_us = scan_started.elapsed().as_micros();
        let build_started = Instant::now();
        // A lazily rebuilt state has no runtime owner: only an entry point that
        // owns the primary runtime can select plugin execution, explicitly.
        let state = build_runtime_command_state(config, paths, registry, None)?;
        emit_runtime_state_phase_timing(config_us, scan_us, build_started.elapsed().as_micros());
        *slot.borrow_mut() = Some(state.clone());
        Ok(state)
    })
}

pub(super) fn build_runtime_command_state(
    config: BmuxConfig,
    paths: ConfigPaths,
    registry: Arc<PluginRegistry>,
    runtime_owner: Option<&crate::runtime_owner::RuntimeOwner>,
) -> Result<RuntimeCommandState> {
    let state = compose_runtime_command_state(config, paths, registry, runtime_owner)?;
    mark_runtime_command_state_remote(&state);
    Ok(state)
}

/// [`build_runtime_command_state`] without recording where this process
/// reaches the plugins: a server that rebuilds its state still runs them.
pub(super) fn compose_runtime_command_state(
    config: BmuxConfig,
    paths: ConfigPaths,
    registry: Arc<PluginRegistry>,
    runtime_owner: Option<&crate::runtime_owner::RuntimeOwner>,
) -> Result<RuntimeCommandState> {
    let enabled_plugins = effective_enabled_plugins(&config, &registry);
    let available_capability_providers = available_capability_providers(&config, &registry)?;
    let available_capability_names = available_capability_providers
        .keys()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let available_services = available_service_descriptors(&config, &registry)?;
    let plugin_search_roots = resolve_plugin_search_paths(&config, &paths)
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let registered_plugin_infos = registered_plugin_infos_from_registry(&registry);
    Ok(RuntimeCommandState {
        connection_target: None,
        runtime_owner: runtime_owner.map(crate::runtime_owner::RuntimeOwner::downgrade),
        resolved: Arc::new(ResolvedCommandState {
            config,
            paths,
            registry,
            enabled_plugins,
            available_capability_providers,
            available_capability_names,
            available_services,
            plugin_search_roots,
            registered_plugin_infos,
        }),
    })
}

fn mark_runtime_command_state_remote(state: &RuntimeCommandState) {
    // Standalone CLI processes see enabled plugins as server-owned providers;
    // server activation can still override entries to Local later.
    let locations = bmux_plugin::global_service_locations();
    for plugin_id in &state.enabled_plugins {
        locations.mark_remote(plugin_id);
    }
}

fn emit_runtime_state_phase_timing(config_us: u128, scan_us: u128, build_us: u128) {
    let payload = PhasePayload::new("runtime_command_state")
        .field("config_us", config_us)
        .field("scan_us", scan_us)
        .field("build_us", build_us)
        .field("total_us", config_us + scan_us + build_us)
        .finish();
    emit_phase_timing(PhaseChannel::Plugin, &payload);
}

fn emit_plugin_runtime_phase_timing(payload: &serde_json::Value) {
    emit_phase_timing(PhaseChannel::Plugin, payload);
}

pub fn resolve_plugin_search_paths(config: &BmuxConfig, paths: &ConfigPaths) -> Vec<PathBuf> {
    let mut resolved = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for bundled in bundled_plugin_roots() {
        if seen.insert(bundled.clone()) {
            resolved.push(bundled);
        }
    }

    let user_plugins = paths.plugins_dir();
    if seen.insert(user_plugins.clone()) {
        resolved.push(user_plugins);
    }

    // A relative search path is relative to the configuration directory, as
    // other configured paths are, never to wherever bmux happens to start:
    // a checked-out repository's `plugins/` must not become loadable code.
    for search_path in &config.plugins.search_paths {
        let absolute = if switchy_fs::is_absolute(search_path) {
            search_path.clone()
        } else {
            paths.config_dir.join(search_path)
        };
        if seen.insert(absolute.clone()) {
            resolved.push(absolute);
        }
    }

    resolved
}

/// Look up the `accepts_repeat` flag for a plugin command through the
/// process-level command state cache.
///
/// Called from the attach runtime's repeat filter
/// (`action_supports_repeat`) to decide whether a
/// `RuntimeAction::PluginCommand` should fire on `KeyEventKind::Repeat`
/// events. Returns `false` when state is not initialized or the plugin
/// / command is unknown — the conservative choice matches the default
/// behavior of filtering mutating commands out of repeat.
pub(super) fn command_accepts_repeat(plugin_id: &str, command_name: &str) -> bool {
    runtime_command_state().is_ok_and(|state| {
        state
            .registry
            .command_accepts_repeat(plugin_id, command_name)
    })
}

pub(super) fn bundled_plugin_root() -> Option<PathBuf> {
    let executable = super::script_name::executable().ok()?;
    let parent = executable.parent()?;
    Some(parent.join("plugins"))
}

pub(super) fn workspace_bundled_plugin_root() -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.parent()?.parent()?;
    let plugins = root.join("plugins");
    switchy_fs::exists(&plugins).then_some(plugins)
}

pub fn bundled_plugin_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    if let Some(root) = bundled_plugin_root()
        && seen.insert(root.clone())
    {
        roots.push(root);
    }
    if let Some(root) = workspace_bundled_plugin_root()
        && seen.insert(root.clone())
    {
        roots.push(root);
    }
    roots
}

pub fn registered_plugin_entry_exists(plugin: &bmux_plugin::RegisteredPlugin) -> bool {
    plugin
        .manifest
        .resolve_entry_path(
            plugin
                .manifest_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new(".")),
        )
        .is_some_and(|path| path.is_file())
}

pub(super) fn effective_enabled_plugins(
    config: &BmuxConfig,
    registry: &PluginRegistry,
) -> Vec<String> {
    let disabled = config
        .plugins
        .disabled
        .iter()
        .map(String::as_str)
        .collect::<std::collections::BTreeSet<_>>();
    let bundled_roots = bundled_plugin_roots()
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    let mut enabled = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    // Auto-enable statically-linked bundled plugins (always available, no
    // entry file to check).
    let mut static_bundled = registry
        .iter()
        .filter(|&plugin| plugin.bundled_static && plugin.manifest.enabled_by_default)
        .map(|plugin| plugin.declaration.id.as_str().to_string())
        .collect::<Vec<_>>();
    static_bundled.sort();
    for plugin_id in static_bundled {
        if disabled.contains(plugin_id.as_str()) {
            continue;
        }
        if seen.insert(plugin_id.clone()) {
            enabled.push(plugin_id);
        }
    }

    // Auto-enable filesystem-discovered bundled plugins (from bundled roots
    // whose entry file exists on disk).
    let mut bundled_defaults = registry
        .iter()
        .filter(|&plugin| {
            !plugin.bundled_static
                && plugin.manifest.enabled_by_default
                && (bundled_roots.contains(&plugin.search_root)
                    || matches!(
                        config.plugins.sources.get(plugin.declaration.id.as_str()),
                        Some(PluginSourceConfig::Dynamic { .. })
                    ))
                && registered_plugin_entry_exists(plugin)
        })
        .map(|plugin| plugin.declaration.id.as_str().to_string())
        .collect::<Vec<_>>();
    bundled_defaults.sort();
    for plugin_id in bundled_defaults {
        if disabled.contains(plugin_id.as_str()) {
            continue;
        }
        if seen.insert(plugin_id.clone()) {
            enabled.push(plugin_id);
        }
    }

    // Installed ones run because a person installed them.
    let installed = registry
        .iter()
        .filter(|plugin| plugin.installed)
        .map(|plugin| plugin.declaration.id.as_str().to_string());
    let configured = config
        .plugins
        .enabled
        .iter()
        .filter(|id| registry.get(id).is_some())
        .cloned();
    for plugin_id in installed.chain(configured) {
        if disabled.contains(plugin_id.as_str()) {
            continue;
        }
        if seen.insert(plugin_id.clone()) {
            enabled.push(plugin_id);
        }
    }

    enabled
}

/// Install client-side adapters of enabled plugins.
///
/// Server plugin activation and client attach-provider registration have
/// different lifetimes. This hook derives client registration from the same
/// effective enabled-plugin set so disabled plugins cannot claim targets.
pub(super) fn install_enabled_client_adapters(
    config: &BmuxConfig,
    registry: &PluginRegistry,
    paths: &ConfigPaths,
) {
    let enabled = effective_enabled_plugins(config, registry);
    #[cfg_attr(
        not(any(feature = "cluster-attach", feature = "saved-hosts")),
        allow(unused_variables, reason = "every use is feature-gated")
    )]
    let runs = |id: &str| enabled.iter().any(|enabled| enabled == id) && registry.get(id).is_some();
    // A logical ID match is insufficient: never install this executable's
    // bundled frontend against a dynamically selected implementation. Frontend
    // installation must come from the selected instance's negotiated contracts.
    let bundled_enabled = enabled
        .iter()
        .filter(|id| registry.get(id).is_some_and(|plugin| plugin.bundled_static))
        .cloned()
        .collect::<Vec<_>>();
    install_static_bundled_client_adapters(&bundled_enabled);
    // `cluster://` targets. The provider speaks to the server's cluster plugin
    // through its published services only, whichever way that was installed.
    #[cfg(feature = "cluster-attach")]
    if runs("bmux.cluster") {
        crate::runtime::attach::provider::register_plugin_provider(
            bmux_cluster_plugin_client::attach_provider(),
        );
    }
    // Saved hosts become `--target` names. What this program and the plugin
    // share is the file of saved hosts, so an installed plugin does as well.
    #[cfg(feature = "saved-hosts")]
    if runs("bmux.connections") {
        crate::connection::register_plugin_transport_connector(
            "bmux.connections",
            Arc::new(
                bmux_connections_plugin_client::connector::SavedHostConnector::new(paths.clone()),
            ),
        );
    }
    #[cfg(not(feature = "saved-hosts"))]
    let _ = paths;
}

/// The attach companions for the plugins `config` enables.
///
/// An attach runtime may run with a config other than the one this process
/// started with (a playbook sandbox, for example). Client adapters of bundled
/// plugins it enables are installed here if the process has not installed them
/// yet, and companions of plugins it does not enable are left out.
/// `registry` is the attach's scan of its plugins under `paths`; without one
/// (the scan failed) the installed companions start.
pub(in crate::runtime) fn attach_presentations_for_registry(
    config: &BmuxConfig,
    registry: Option<&PluginRegistry>,
    paths: &ConfigPaths,
) -> AttachPresentationPlugins {
    let Some(registry) = registry else {
        switchy_log::warn!("attach has no plugin scan; no plugin presents in it");
        return AttachPresentationPlugins::default();
    };
    install_enabled_client_adapters(config, registry, paths);
    let enabled = effective_enabled_plugins(config, registry)
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    let declaring = |kind: fn(&str) -> String, delivery| -> Vec<String> {
        registry
            .iter()
            .filter(|plugin| enabled.contains(plugin.manifest.id.as_str()))
            .filter(|plugin| {
                let kind = kind(&plugin.manifest.id);
                plugin
                    .manifest
                    .event_publications
                    .iter()
                    .any(|publication| {
                        publication.forward_to_streaming_clients
                            && publication.delivery == delivery
                            && publication.kind.as_str() == kind
                    })
            })
            .map(|plugin| plugin.manifest.id.clone())
            .collect()
    };
    let published = declaring(
        bmux_plugin::surface::presentation_event_kind,
        bmux_plugin_sdk::PluginEventDelivery::State,
    );
    let streamed = declaring(
        bmux_plugin::surface::presentation_stream_kind,
        bmux_plugin_sdk::PluginEventDelivery::Stream,
    );
    let described = declaring(
        bmux_plugin_ui::described::ui_description_kind,
        bmux_plugin_sdk::PluginEventDelivery::Stream,
    );
    // Keyed by the contract alone: the manifest's contribution to the
    // presentation point, readable before any instance exists.
    let mut kept = registry
        .iter()
        .filter(|plugin| enabled.contains(plugin.manifest.id.as_str()))
        .filter_map(|plugin| {
            let extension = plugin.manifest.extensions.iter().find(|extension| {
                extension.extension_point
                    == <presentation_point::Point as bmux_plugin_sdk::author::ExtensionPoint>::ID
            })?;
            match bmux_plugin_sdk::decode_service_message::<presentation_point::Data>(
                &extension.payload,
            ) {
                Ok(data) => Some((data.order, plugin.manifest.id.clone())),
                Err(error) => {
                    switchy_log::warn!(
                        plugin_id = %plugin.manifest.id,
                        %error,
                        "presentation contribution does not decode; not kept"
                    );
                    None
                }
            }
        })
        .collect::<Vec<_>>();
    kept.sort();
    let kept = kept.into_iter().map(|(_, id)| id).collect();
    AttachPresentationPlugins {
        kept,
        published,
        streamed,
        described,
    }
}

/// What presents UI in an attach client: enabled plugins whose instance the
/// attachment keeps for their presentation, and enabled plugins that publish
/// their presentation as forwarded state (`<id>/presentation`).
#[derive(Default)]
pub(in crate::runtime) struct AttachPresentationPlugins {
    /// Enabled plugins contributing to the attach presentation point, in
    /// their contributions' order.
    pub kept: Vec<String>,
    pub published: Vec<String>,
    /// Enabled plugins that publish a presentation stream
    /// (`<id>/presentation-stream`).
    pub streamed: Vec<String>,
    /// Enabled plugins that publish a described UI (`<id>/ui`).
    pub described: Vec<String>,
}

/// Keep `plugin_id`'s presentation in `frontends` (an attachment's) for its
/// lifetime, offering the activation `port` first. The activation takes its
/// settings and directories from the attachment's own `config` and `paths`
/// (a sandboxed attachment's, say), not from the process's command runtime.
/// Runs on a blocking worker: activation settles synchronously.
///
/// # Errors
/// Lookup, load and activation failures.
pub(in crate::runtime) fn keep_attach_presentation(
    state: &RuntimeCommandState,
    frontends: &OwnedFrontends,
    plugin_id: &str,
    port: Arc<bmux_plugin::ActivationBinder>,
    config: &BmuxConfig,
    paths: &ConfigPaths,
) -> Result<ProductionPlugin> {
    let plugin = state.registry.get(plugin_id).with_context(|| {
        format_plugin_not_found_message(plugin_id, &state.registry.plugin_ids())
    })?;
    let context = plugin_command_context(
        config,
        paths,
        &plugin.declaration,
        "",
        &[],
        state.available_services.clone(),
        state.available_capability_names.clone(),
        state.enabled_plugins.clone(),
        state.plugin_search_roots.clone(),
        state.registered_plugin_infos.clone(),
        Vec::new(),
        None,
        bmux_plugin_sdk::NativeCommandInvocationSource::Unknown,
    );
    // The activation binds host primitives (a CLI executor among them) from
    // the command runtime this worker runs for, as a command's would.
    let _selected = SelectedCommandStateGuard::enter(state);
    frontends.keep_presentation(plugin, state, &context, port)
}

/// What is wrong with a plugin the configuration enables but this bmux does
/// not have.
const MISSING: &str = "the configuration enables it, but it is neither part of this bmux nor \
                       installed; look for it with `bmux plugin search`";

/// The plugins the configuration enables but `registry` lacks. bmux runs
/// without them: one that another bmux contained may only be installable now.
fn missing_enabled_plugins<'a>(
    config: &'a BmuxConfig,
    registry: &'a PluginRegistry,
) -> impl Iterator<Item = &'a String> {
    config
        .plugins
        .enabled
        .iter()
        .filter(|id| !config.plugins.disabled.contains(id) && registry.get(id).is_none())
}

pub(super) fn validate_enabled_plugins(
    config: &BmuxConfig,
    registry: &PluginRegistry,
) -> Result<()> {
    for plugin_id in missing_enabled_plugins(config, registry) {
        warn!(plugin_id, "{MISSING}");
    }
    let enabled_plugins = effective_enabled_plugins(config, registry);
    if enabled_plugins.is_empty() {
        validate_plugin_routing_policy(config, registry)?;
        return Ok(());
    }

    let _ = registry
        .activation_order_for(&enabled_plugins)
        .context("enabled plugin dependency graph is invalid")?;

    let mut command_config = config.clone();
    command_config.plugins.enabled = enabled_plugins;
    PluginCommandRegistry::build(&command_config, registry)
        .context("failed building plugin CLI command registry")?;
    validate_plugin_routing_policy(config, registry)?;

    Ok(())
}

fn validate_plugin_routing_policy(config: &BmuxConfig, registry: &PluginRegistry) -> Result<()> {
    let mut command_config = config.clone();
    command_config.plugins.enabled = effective_enabled_plugins(config, registry);
    let command_registry = PluginCommandRegistry::build(&command_config, registry)
        .context("failed building plugin CLI command registry")?;

    match config.plugins.routing.conflict_mode {
        bmux_config::PluginRoutingConflictMode::FailStartup => {}
    }

    for claim in &config.plugins.routing.required_namespaces {
        validate_required_namespace_claim(claim, &command_registry)?;
    }
    for claim in &config.plugins.routing.required_paths {
        validate_required_path_claim(claim, &command_registry)?;
    }

    Ok(())
}

fn validate_required_namespace_claim(
    claim: &bmux_config::RequiredNamespaceClaim,
    command_registry: &PluginCommandRegistry,
) -> Result<()> {
    let namespace = claim.namespace.trim();
    if namespace.is_empty() {
        bmux_error::bail!("plugins.routing.required_namespaces.namespace must not be empty");
    }
    let owner = command_registry
        .owner_for_namespace(namespace)
        .ok_or_else(|| {
            bmux_error::err!(
                "required namespace claim '{namespace}' is not owned by any enabled plugin"
            )
        })?;
    if let Some(expected_owner) = claim.owner.as_deref()
        && owner != expected_owner
    {
        bmux_error::bail!(
            "required namespace claim '{namespace}' must be owned by plugin '{expected_owner}' (actual owner '{owner}')"
        );
    }
    Ok(())
}

fn validate_required_path_claim(
    claim: &bmux_config::RequiredPathClaim,
    command_registry: &PluginCommandRegistry,
) -> Result<()> {
    if claim.path.is_empty() {
        bmux_error::bail!("plugins.routing.required_paths.path must not be empty");
    }
    if claim.path.iter().any(|segment| segment.trim().is_empty()) {
        bmux_error::bail!(
            "plugins.routing.required_paths.path must not contain empty command segments"
        );
    }

    let owner = command_registry
        .owner_for_path(&claim.path)
        .ok_or_else(|| {
            bmux_error::err!(
                "required path claim '{}' is not owned by any enabled plugin",
                claim.path.join(" ")
            )
        })?;
    if let Some(expected_owner) = claim.owner.as_deref()
        && owner != expected_owner
    {
        bmux_error::bail!(
            "required path claim '{}' must be owned by plugin '{}' (actual owner '{}')",
            claim.path.join(" "),
            expected_owner,
            owner
        );
    }
    Ok(())
}

/// Server deployment does not activate frontend-only code. The full registry
/// remains available to attach/command selection; explicit wrong-role requests
/// fail instead of substituting another implementation or component.
///
/// A `plugins.sources` entry only selects which implementation a host loads,
/// so a frontend-only plugin's dynamic source (the attach host's frontend
/// library, in a config the server shares) is not a server startup request.
pub(super) fn backend_enabled_plugins(
    config: &BmuxConfig,
    registry: &PluginRegistry,
) -> Result<Vec<String>> {
    let mut backend = Vec::new();
    for id in effective_enabled_plugins(config, registry) {
        if let Some(plugin) = registry.get(&id)
            && !installed::has_backend(plugin)
        {
            bmux_error::ensure!(
                !config.plugins.enabled.contains(&id),
                "plugin '{id}' was explicitly selected for server startup but does not export Backend; deploy its Frontend component in the attach host"
            );
            continue;
        }
        backend.push(id);
    }
    Ok(backend)
}

/// How a server creates its plugins' instances. Kept while it runs, so a
/// plugin added or replaced later belongs to the same runtime as the others.
pub(super) struct PluginLoading {
    selection: selected::HostSelection,
    definitions: BTreeMap<String, bmux_plugin_sdk::definition::PluginDefinition>,
    runtime_owner: Option<crate::runtime_owner::RuntimeOwner>,
    // One authority per server, not per OS thread or logical plugin name.
    runtime: bmux_plugin_runtime::PluginRuntimeScopeId,
    loader: bmux_plugin::NativePluginLoader,
}

impl PluginLoading {
    pub(super) fn new(
        selection: selected::HostSelection,
        definitions: BTreeMap<String, bmux_plugin_sdk::definition::PluginDefinition>,
        runtime_owner: Option<crate::runtime_owner::RuntimeOwner>,
    ) -> Self {
        Self {
            selection,
            definitions,
            runtime_owner,
            runtime: bmux_plugin_runtime::PluginRuntimeScopeId::new(),
            loader: bmux_plugin::NativePluginLoader::new(),
        }
    }

    /// Create `plugin`'s backend instance. It is not activated, and commands
    /// of this host reach it only once it is [remembered](Self::remember).
    #[allow(clippy::result_large_err)] // Preserve the loader's public error contract.
    fn create(
        &self,
        plugin: &bmux_plugin::RegisteredPlugin,
        config: &BmuxConfig,
        paths: &ConfigPaths,
        available_capabilities: &BTreeMap<HostScope, bmux_plugin::CapabilityProvider>,
    ) -> bmux_plugin_sdk::Result<ProductionPlugin> {
        let approvals = kernel_policy::load_native_approvals(paths)?;
        ProductionPlugin::load_component(
            plugin,
            &plugin_host_metadata(),
            available_capabilities,
            config,
            selected::ExecutionOwner {
                cli_command: None,
                runtime_owner: self.runtime_owner.clone(),
                runtime: self.runtime,
                registrations: self.selection.registrations.clone(),
                recording: self.selection.recording.clone(),
                loader: &self.loader,
                definitions: &self.definitions,
                approval_store: approvals.as_ref(),
                runtime_dir: &paths.runtime_dir,
            },
            bmux_plugin_sdk::definition::ComponentRole::Backend,
        )
    }

    /// Command routing on this thread, the host's, must observe exactly the
    /// running implementation, not invoke its factory a second time.
    fn remember(loaded: &ProductionPlugin) {
        LOADED_PLUGIN_CACHE.with(|cache| {
            cache.borrow_mut().insert(
                loaded.declaration.id.as_str().to_string(),
                Rc::new(loaded.clone()),
            );
        });
    }

    /// [Create](Self::create) `plugin`'s instance and remember it.
    #[allow(clippy::result_large_err)] // Preserve the loader's public error contract.
    fn load(
        &self,
        plugin: &bmux_plugin::RegisteredPlugin,
        config: &BmuxConfig,
        paths: &ConfigPaths,
        available_capabilities: &BTreeMap<HostScope, bmux_plugin::CapabilityProvider>,
    ) -> bmux_plugin_sdk::Result<ProductionPlugin> {
        let loaded = self.create(plugin, config, paths, available_capabilities)?;
        Self::remember(&loaded);
        Ok(loaded)
    }
}

// Dependency ordering, load failures and shared startup cache must agree.
#[allow(clippy::too_many_lines)]
pub(super) fn load_enabled_plugins(
    config: &BmuxConfig,
    paths: &ConfigPaths,
    registry: &PluginRegistry,
    loading: &PluginLoading,
) -> Result<Vec<ProductionPlugin>> {
    let total_started = Instant::now();
    let enabled_plugins = backend_enabled_plugins(config, registry)?;
    if enabled_plugins.is_empty() {
        emit_plugin_runtime_phase_timing(
            &PhasePayload::new("plugin.load_all")
                .field("enabled_count", 0_usize)
                .field("loaded_count", 0_usize)
                .field("total_us", total_started.elapsed().as_micros())
                .finish(),
        );
        return Ok(Vec::new());
    }

    let disabled = config
        .plugins
        .disabled
        .iter()
        .map(String::as_str)
        .collect::<std::collections::BTreeSet<_>>();
    let explicitly_enabled = config
        .plugins
        .enabled
        .iter()
        .chain(config.plugins.sources.keys())
        .filter(|plugin_id| !disabled.contains(plugin_id.as_str()))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();

    for plugin_id in &enabled_plugins {
        if registry.get(plugin_id).is_some() {
            continue;
        }
        if explicitly_enabled.contains(plugin_id) {
            bmux_error::bail!("enabled plugin '{plugin_id}' disappeared during native load");
        }
        warn!("skipping bundled plugin '{plugin_id}' because it is no longer discoverable");
    }

    let available_capabilities = available_capability_providers(config, registry)?;
    let ordered_plugins = registry
        .activation_order_for(&enabled_plugins)
        .context("enabled plugin dependency graph is invalid")?;
    let mut loaded_plugins = Vec::with_capacity(ordered_plugins.len());
    LOADED_PLUGIN_CACHE.with(|cache| cache.borrow_mut().clear());
    // Installed plugins start after these, each on its own (see
    // [`PluginHost::start_installed`]).
    for plugin in ordered_plugins
        .into_iter()
        .filter(|plugin| !plugin.installed)
    {
        let plugin_id = plugin.declaration.id.as_str();
        let load_started = Instant::now();
        let backend = if plugin.bundled_static {
            "static"
        } else if plugin.manifest.runtime == PluginRuntime::Process {
            "process"
        } else {
            "dynamic"
        };
        switchy_log::info!(plugin_id, backend, "server.startup.plugin.load.begin");
        let loaded = match loading.load(plugin, config, paths, &available_capabilities) {
            Ok(loaded) => {
                emit_plugin_runtime_phase_timing(
                    &PhasePayload::new("plugin.load")
                        .field("plugin_id", plugin_id)
                        .field("backend", backend)
                        .field("bundled_static", plugin.bundled_static)
                        .field("total_us", load_started.elapsed().as_micros())
                        .finish(),
                );
                loaded
            }
            Err(error) => {
                emit_plugin_runtime_phase_timing(
                    &PhasePayload::new("plugin.load")
                        .field("plugin_id", plugin_id)
                        .field("backend", backend)
                        .field("bundled_static", plugin.bundled_static)
                        .field("error", error.to_string())
                        .field("total_us", load_started.elapsed().as_micros())
                        .finish(),
                );
                // Every member of this set was selected for backend deployment.
                // An invalid present provider must not become an apparently
                // healthy missing-plugin installation (notably authorization).
                return Err(error)
                    .with_context(|| format!("failed loading enabled plugin '{plugin_id}'"));
            }
        };
        loaded_plugins.push(loaded);
    }

    emit_plugin_runtime_phase_timing(
        &PhasePayload::new("plugin.load_all")
            .field("enabled_count", enabled_plugins.len())
            .field("loaded_count", loaded_plugins.len())
            .field("total_us", total_started.elapsed().as_micros())
            .finish(),
    );

    Ok(loaded_plugins)
}

pub(super) fn registered_plugin_infos_from_loaded(
    loaded_plugins: &[ProductionPlugin],
) -> Vec<bmux_plugin_sdk::RegisteredPluginInfo> {
    loaded_plugins
        .iter()
        .map(|plugin| bmux_plugin_sdk::RegisteredPluginInfo {
            id: plugin.declaration.id.as_str().to_string(),
            display_name: plugin.declaration.display_name.clone(),
            version: plugin.declaration.plugin_version.clone(),
            bundled_static: plugin.registered.bundled_static,
            required_capabilities: plugin
                .declaration
                .required_capabilities
                .iter()
                .map(ToString::to_string)
                .collect(),
            provided_capabilities: plugin
                .declaration
                .provided_capabilities
                .iter()
                .map(ToString::to_string)
                .collect(),
            commands: plugin
                .declaration
                .commands
                .iter()
                .map(|c| c.name.clone())
                .collect(),
            command_schemas: plugin.declaration.commands.clone(),
            dynamic_manifest: dynamic_manifest(&plugin.registered),
        })
        .collect()
}

/// The plugins an activating plugin is told of: those loaded here, then the
/// bundled ones this process has no part of (a client-only plugin in a server)
/// or does not enable.
fn registered_plugin_infos_for_activation(
    loaded_plugins: &[ProductionPlugin],
    config: &BmuxConfig,
) -> Result<Vec<bmux_plugin_sdk::RegisteredPluginInfo>> {
    let mut bundled = PluginRegistry::new();
    register_selected_bundled_plugins(&mut bundled, &config.plugins.sources)?;
    let mut infos = registered_plugin_infos_from_loaded(loaded_plugins);
    let loaded = infos
        .iter()
        .map(|info| info.id.clone())
        .collect::<std::collections::BTreeSet<_>>();
    infos.extend(
        registered_plugin_infos_from_registry(&bundled)
            .into_iter()
            .filter(|info| !loaded.contains(&info.id)),
    );
    Ok(infos)
}

/// The manifest a native dynamic plugin was selected from.
fn dynamic_manifest(plugin: &bmux_plugin::RegisteredPlugin) -> Option<String> {
    (!plugin.bundled_static && plugin.manifest.runtime == PluginRuntime::Native)
        .then(|| plugin.manifest_path.to_string_lossy().into_owned())
}

pub(super) fn registered_plugin_infos_from_registry(
    registry: &PluginRegistry,
) -> Vec<bmux_plugin_sdk::RegisteredPluginInfo> {
    registry
        .iter()
        .map(|plugin| bmux_plugin_sdk::RegisteredPluginInfo {
            id: plugin.declaration.id.as_str().to_string(),
            display_name: plugin.declaration.display_name.clone(),
            version: plugin.declaration.plugin_version.clone(),
            bundled_static: plugin.bundled_static,
            required_capabilities: plugin
                .declaration
                .required_capabilities
                .iter()
                .map(ToString::to_string)
                .collect(),
            provided_capabilities: plugin
                .declaration
                .provided_capabilities
                .iter()
                .map(ToString::to_string)
                .collect(),
            commands: plugin
                .declaration
                .commands
                .iter()
                .map(|c| c.name.clone())
                .collect(),
            command_schemas: plugin.declaration.commands.clone(),
            dynamic_manifest: dynamic_manifest(plugin),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
/// Capture an in-process caller for the existing execution service, without a
/// transport client that could itself affect companion idleness.
pub(super) fn managed_companion_caller(
    loaded_plugins: &[ProductionPlugin],
    config: &BmuxConfig,
    paths: &ConfigPaths,
    bridge: bmux_plugin_sdk::HostKernelBridge,
    host_context: bmux_server::ServiceInvokeContext,
) -> Result<bmux_plugin::TypedServiceCaller> {
    let plugin = loaded_plugins
        .iter()
        .find(|plugin| plugin.declaration.id.as_str() == "bmux.pane_runtime")
        .context("managed companion requires execution lifecycle service")?;
    let services = service_descriptors_from_declarations(
        loaded_plugins.iter().map(|plugin| &plugin.declaration),
    );
    let capabilities = core_provided_capabilities()
        .into_iter()
        .chain(
            loaded_plugins
                .iter()
                .flat_map(|plugin| plugin.declaration.provided_capabilities.iter().cloned()),
        )
        .map(|capability| capability.to_string())
        .collect();
    let enabled = loaded_plugins
        .iter()
        .map(|plugin| plugin.declaration.id.as_str().to_owned())
        .collect();
    let roots = resolve_plugin_search_paths(config, paths)
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    let mut context = plugin_lifecycle_context(
        config,
        paths,
        &plugin.declaration,
        PluginLifecycleAvailability {
            services,
            capabilities,
            enabled_plugins: enabled,
            search_roots: roots,
            registered_plugins: registered_plugin_infos_from_loaded(loaded_plugins),
        },
    );
    context.host_kernel_bridge = Some(bridge);
    // Typed calls go through the server's own service dispatch on the host
    // context, attributed to the execution plugin this watcher acts for. The
    // legacy in-process resolver cannot reach scoped startup instances (it
    // tries to load the provider natively and fails), so it is never the route.
    let authority = super::plugin_kernel::AuthenticatedServiceInvocation::new(host_context)
        .with_plugin_caller(&plugin.declaration.id);
    context.host_service_port = Some(bmux_plugin_sdk::PluginHostServices::new(move |request| {
        let protocol = |details: String| bmux_plugin_sdk::PluginError::ServiceProtocol { details };
        let kind = super::plugin_kernel::invoke_kind_from_service_kind(request.kind)
            .ok_or_else(|| protocol("managed watcher cannot invoke event services".into()))?;
        let encoded = bmux_ipc::encode(&bmux_ipc::Request::InvokeService {
            capability: request.capability.to_owned(),
            kind,
            interface_id: request.interface.to_owned(),
            operation: request.operation.to_owned(),
            payload: request.payload.to_vec(),
        })
        .map_err(|error| protocol(error.to_string()))?;
        match authority.execute_response(&encoded)? {
            bmux_ipc::ResponsePayload::ServiceInvoked { payload } => Ok(payload),
            _ => Err(protocol(
                "unexpected response to managed watcher service call".into(),
            )),
        }
    }));
    Ok(bmux_plugin::TypedServiceCaller::from_lifecycle_context(
        &context,
    ))
}

/// Host inventory visible to a plugin during lifecycle dispatch.
#[derive(Clone)]
struct PluginLifecycleAvailability {
    services: Vec<RegisteredService>,
    capabilities: Vec<String>,
    enabled_plugins: Vec<String>,
    search_roots: Vec<String>,
    registered_plugins: Vec<bmux_plugin_sdk::RegisteredPluginInfo>,
}

fn plugin_lifecycle_context(
    config: &BmuxConfig,
    paths: &ConfigPaths,
    declaration: &bmux_plugin::PluginDeclaration,
    availability: PluginLifecycleAvailability,
) -> NativeLifecycleContext {
    let PluginLifecycleAvailability {
        services: available_services,
        capabilities: available_capabilities,
        enabled_plugins,
        search_roots: plugin_search_roots,
        registered_plugins,
    } = availability;
    let host = plugin_host_for_declaration(declaration, paths, config, available_services.clone());
    NativeLifecycleContext {
        host_service_port: None,
        capabilities: bmux_plugin_sdk::definition::ActivationCapabilities::default(),
        plugin_id: declaration.id.as_str().to_string(),
        required_capabilities: declaration
            .required_capabilities
            .iter()
            .chain(declaration.optional_capabilities.iter())
            .map(ToString::to_string)
            .collect(),
        provided_capabilities: declaration
            .provided_capabilities
            .iter()
            .map(ToString::to_string)
            .collect(),
        services: available_services,
        available_capabilities,
        enabled_plugins,
        plugin_search_roots,
        registered_plugins,
        host: plugin_host_metadata(),
        connection: bmux_plugin_sdk::PluginHost::connection(&host).clone(),
        settings: config.plugin_settings(declaration.id.as_str()),
        plugin_settings_map: config.plugin_settings_map(),
        host_kernel_bridge: Some(bmux_plugin_sdk::HostKernelBridge::from_fn(
            host_kernel_bridge,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plugin_command_context(
    config: &BmuxConfig,
    paths: &ConfigPaths,
    declaration: &bmux_plugin::PluginDeclaration,
    command: &str,
    arguments: &[String],
    available_services: Vec<RegisteredService>,
    available_capabilities: Vec<String>,
    enabled_plugins: Vec<String>,
    plugin_search_roots: Vec<String>,
    registered_plugins: Vec<bmux_plugin_sdk::RegisteredPluginInfo>,
    active_keybindings: Vec<bmux_plugin_sdk::ActiveKeybinding>,
    caller_client_id: Option<switchy_uuid::Uuid>,
    invocation_source: bmux_plugin_sdk::NativeCommandInvocationSource,
) -> NativeCommandContext {
    let host = plugin_host_for_declaration(declaration, paths, config, available_services.clone());
    NativeCommandContext {
        host_service_port: None,
        plugin_id: declaration.id.as_str().to_string(),
        command: command.to_string(),
        arguments: arguments.to_vec(),
        required_capabilities: declaration
            .required_capabilities
            .iter()
            .chain(declaration.optional_capabilities.iter())
            .map(ToString::to_string)
            .collect(),
        provided_capabilities: declaration
            .provided_capabilities
            .iter()
            .map(ToString::to_string)
            .collect(),
        services: available_services,
        available_capabilities,
        enabled_plugins,
        plugin_search_roots,
        registered_plugins,
        active_keybindings,
        host: plugin_host_metadata(),
        connection: bmux_plugin_sdk::PluginHost::connection(&host).clone(),
        settings: config.plugin_settings(declaration.id.as_str()),
        plugin_settings_map: config.plugin_settings_map(),
        caller_client_id,
        invocation_source,
        host_kernel_bridge: Some(bmux_plugin_sdk::HostKernelBridge::from_fn(
            host_kernel_bridge,
        )),
    }
}

pub(super) fn plugin_system_event(name: &str) -> PluginEvent {
    PluginEvent {
        kind: PluginEventKind::from_owned(format!("bmux.core/{name}")),
        payload: serde_json::json!({
            "product": "bmux",
            "version": env!("CARGO_PKG_VERSION"),
        }),
    }
}

// simulation-safe: a simulated thread is one of its own, and no thread serves two processes
thread_local! {
    /// Shared map of typed service handles published by loaded plugins.
    ///
    /// Built once during `activate_loaded_plugins`; consumers that want
    /// typed dispatch (skipping byte-encoded serialization) read a
    /// snapshot via [`typed_service_registry_snapshot`] and attach it
    /// to a [`plugin_host::CliPluginHost`] so
    /// `PluginHost::resolve_typed_service` surfaces the handle.
    static TYPED_SERVICE_REGISTRY: std::cell::RefCell<
        std::sync::Arc<
            std::collections::BTreeMap<
                bmux_plugin_sdk::TypedServiceKey,
                bmux_plugin_sdk::TypedServiceHandle,
            >,
        >,
    > = std::cell::RefCell::new(std::sync::Arc::new(std::collections::BTreeMap::new()));

    /// Per-thread readiness tracker observing every loaded plugin's
    /// declared ready signals. Each plugin's signals are declared as
    /// `Pending` during `install_typed_service_registry` and flipped
    /// to `Ready` after the plugin's `activate` call returns.
    /// Subsystems (e.g. the attach render loop) consult the tracker
    /// via [`ready_tracker_snapshot`] to sequence startup against
    /// plugin availability.
    static READY_TRACKER: std::cell::RefCell<bmux_plugin_sdk::ReadyTracker> =
        std::cell::RefCell::new(bmux_plugin_sdk::ReadyTracker::new());
}

/// Harvest every loaded plugin's typed services and install the
/// combined map on the thread-local registry. Also declares each
/// plugin's ready signals on the thread-local [`ReadyTracker`] so
/// consumers can wait for specific signals to flip.
// Kept together so typed-service context construction, registry install, and
// readiness declaration remain auditable as one startup phase.
#[allow(clippy::too_many_lines)]
fn install_typed_service_registry(
    loaded_plugins: &[ProductionPlugin],
    config: &BmuxConfig,
    paths: &ConfigPaths,
) -> Result<()> {
    let total_started = Instant::now();
    // Build a bridge that plugins may stash inside their typed
    // service handles. It shares the same dispatch function as the
    // per-activation bridge in `plugin_lifecycle_context`, so host
    // calls from trait methods reach the same kernel routing as
    // host calls from `invoke_service` / `run_command`.

    // Shared data that every plugin's typed-services context references
    // read-only. Collected once and borrowed per plugin so typed handles
    // can construct standalone `ServiceCaller` wrappers that drive
    // `call_service_raw` without needing a per-activation
    // `NativeLifecycleContext` on every typed call.
    let available_capabilities = core_provided_capabilities()
        .into_iter()
        .chain(
            loaded_plugins
                .iter()
                .flat_map(|plugin| plugin.declaration.provided_capabilities.iter().cloned()),
        )
        .map(|capability| capability.to_string())
        .collect::<Vec<_>>();
    let available_services = service_descriptors_from_declarations(
        loaded_plugins.iter().map(|plugin| &plugin.declaration),
    );
    let enabled_plugins = loaded_plugins
        .iter()
        .map(|plugin| plugin.declaration.id.as_str().to_string())
        .collect::<Vec<_>>();
    let search_roots = resolve_plugin_search_paths(config, paths)
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let host_metadata = plugin_host_metadata();
    let host_connection = host_connection_info(paths);
    let plugin_settings_map: std::collections::BTreeMap<String, bmux_toml::Value> =
        config.plugin_settings_map();

    let mut map: std::collections::BTreeMap<
        bmux_plugin_sdk::TypedServiceKey,
        bmux_plugin_sdk::TypedServiceHandle,
    > = std::collections::BTreeMap::new();
    for plugin in loaded_plugins {
        // Dynamic components use portable service dispatch, not native TypeId.
        if !plugin.registered.bundled_static {
            continue;
        }
        let collect_started = Instant::now();
        let required_caps: Vec<String> = plugin
            .declaration
            .required_capabilities
            .iter()
            .chain(plugin.declaration.optional_capabilities.iter())
            .map(ToString::to_string)
            .collect();
        let provided_caps: Vec<String> = plugin
            .declaration
            .provided_capabilities
            .iter()
            .map(ToString::to_string)
            .collect();
        let context = bmux_plugin_sdk::TypedServiceRegistrationContext {
            host_service_port: None,
            plugin_id: plugin.declaration.id.as_str(),
            host_kernel_bridge: None,
            required_capabilities: &required_caps,
            provided_capabilities: &provided_caps,
            services: &available_services,
            available_capabilities: &available_capabilities,
            enabled_plugins: &enabled_plugins,
            plugin_search_roots: &search_roots,
            host: &host_metadata,
            connection: &host_connection,
            plugin_settings_map: &plugin_settings_map,
        };
        let entries = plugin
            .collect_typed_services(context)
            .with_context(|| {
                format!(
                    "failed collecting active typed registrations for '{}'",
                    plugin.declaration.id.as_str()
                )
            })?
            .into_entries();
        let service_count = entries.len();
        for (key, handle) in entries {
            ensure_typed_service_declared(plugin, &key)?;
            map.insert(key, handle);
        }
        emit_plugin_runtime_phase_timing(
            &PhasePayload::new("plugin.typed_services.collect")
                .field("plugin_id", plugin.declaration.id.as_str())
                .field("service_count", service_count)
                .field("total_us", collect_started.elapsed().as_micros())
                .finish(),
        );
    }
    let total_service_count = map.len();
    TYPED_SERVICE_REGISTRY.with(|cell| {
        *cell.borrow_mut() = std::sync::Arc::new(map);
    });

    READY_TRACKER.with(|cell| {
        let tracker = cell.borrow();
        for plugin in loaded_plugins {
            tracker.declare(
                plugin.declaration.id.as_str(),
                &plugin.declaration.ready_signals,
            );
        }
    });
    emit_plugin_runtime_phase_timing(
        &PhasePayload::new("plugin.typed_services.collect_all")
            .field("plugin_count", loaded_plugins.len())
            .field("service_count", total_service_count)
            .field("total_us", total_started.elapsed().as_micros())
            .finish(),
    );
    Ok(())
}

fn ensure_typed_service_declared(
    plugin: &ProductionPlugin,
    key: &bmux_plugin_sdk::TypedServiceKey,
) -> Result<()> {
    let (capability, kind, interface_id) = key;
    if plugin.declaration.services.iter().any(|service| {
        service.capability == *capability
            && service.kind == *kind
            && service.interface_id == interface_id.as_str()
    }) {
        return Ok(());
    }
    bmux_error::bail!(
        "plugin '{}' registered typed service capability='{}' kind='{kind:?}' interface='{}' but its effective declaration does not expose it; provide the interface from the plugin's BPDL world",
        plugin.declaration.id.as_str(),
        capability.as_str(),
        interface_id.as_str(),
    );
}

/// Flip every ready signal declared by `plugin` to
/// [`bmux_plugin_sdk::ReadyStatus::Ready`]. Called after the plugin's
/// `activate` returns `Ok` to signal that any subsystem waiting on one
/// of its signals can proceed. Plugins that need more granular control
/// (e.g. waiting on async work beyond activation) will be extended
/// with an explicit `mark_ready` host-kernel bridge operation later.
fn mark_plugin_ready_signals(plugin: &ProductionPlugin) {
    READY_TRACKER.with(|cell| {
        let tracker = cell.borrow();
        for signal in &plugin.declaration.ready_signals {
            tracker.mark_ready(plugin.declaration.id.as_str(), &signal.name);
        }
    });
}

/// Snapshot the current typed service registry. Consumers that wire a
/// [`plugin_host::CliPluginHost`] pass this into
/// [`plugin_host::CliPluginHost::with_typed_services`] so typed
/// resolution surfaces any typed handle the loaded plugins registered.
#[must_use]
pub(super) fn typed_service_registry_snapshot() -> std::sync::Arc<
    std::collections::BTreeMap<
        bmux_plugin_sdk::TypedServiceKey,
        bmux_plugin_sdk::TypedServiceHandle,
    >,
> {
    TYPED_SERVICE_REGISTRY.with(|cell| std::sync::Arc::clone(&cell.borrow()))
}

/// Snapshot the current [`bmux_plugin_sdk::ReadyTracker`]. Cheap clone
/// (internal `Arc`); consumers observe signal state via
/// [`bmux_plugin_sdk::ReadyTracker::is_ready`] /
/// [`bmux_plugin_sdk::ReadyTracker::await_ready`] without coupling to
/// the plugin-runtime module's thread-local cell.
#[must_use]
#[allow(dead_code)] // Consumed by attach-render ready-gate wiring landing in a follow-up.
pub(super) fn ready_tracker_snapshot() -> bmux_plugin_sdk::ReadyTracker {
    READY_TRACKER.with(|cell| cell.borrow().clone())
}

/// Minimal single-threaded executor for driving a typed-dispatch
/// future to completion from synchronous code.
///
/// Typed service method futures returned by the BPDL-generated trait
/// are `Pin<Box<dyn Future + Send>>`. Runtime consumers that live
/// inside synchronous call paths can use this helper without pulling
/// in a full tokio runtime. Typed-service futures are `async move
/// { ... }` blocks that never suspend, so `Poll::Pending` shouldn't
/// be reachable in practice; if it is observed we spin briefly and
/// yield rather than hanging the thread.
#[allow(dead_code)] // Kept for future sync-call-site typed dispatch (no current consumers).
fn block_on_future<T>(
    fut: std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + '_>>,
) -> T {
    use std::task::{Context, Poll};

    let waker = std::task::Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut pinned = fut;
    loop {
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(value) => return value,
            Poll::Pending => switchy_thread::thread::yield_now(),
        }
    }
}

// Kept together so activation, rollback, readiness, and service-location state
// stay consistent across all plugins.
#[allow(clippy::too_many_lines)]
/// Activate `starting`, in order, among the `loaded_plugins` of this host
/// (which include them). When one fails, all of `starting` are deactivated
/// again. Only a process plugin is a program of its own: one that fails is left
/// out with those that need it, and returned with the reason.
pub(super) async fn activate_loaded_plugins(
    starting: &[ProductionPlugin],
    loaded_plugins: &[ProductionPlugin],
    config: &BmuxConfig,
    paths: &ConfigPaths,
) -> Result<installed::Problems> {
    let total_started = Instant::now();
    // Snapshot the typed services each plugin exposes before we
    // activate anyone; bundled plugins can have their typed handles
    // harvested without side effects, and consumers that resolve a
    // typed service observe a stable registry across the lifetime of
    // the attach session.
    // Collect typed adapters only after their owning activation is active.

    let mut activated: Vec<&ProductionPlugin> = Vec::new();
    let connection_info = host_connection_info(paths);
    let plugin_search_roots = resolve_plugin_search_paths(config, paths)
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let available_capabilities = core_provided_capabilities()
        .into_iter()
        .chain(
            loaded_plugins
                .iter()
                .flat_map(|plugin| plugin.declaration.provided_capabilities.iter().cloned()),
        )
        .map(|capability| capability.to_string())
        .collect::<Vec<_>>();
    let available_services = service_descriptors_from_declarations(
        loaded_plugins.iter().map(|plugin| &plugin.declaration),
    );
    let enabled_plugins = loaded_plugins
        .iter()
        .map(|plugin| plugin.declaration.id.as_str().to_string())
        .collect::<Vec<_>>();
    let registered_plugins = registered_plugin_infos_for_activation(loaded_plugins, config)?;
    let mut activated_count = 0_usize;
    let mut left_out = installed::Problems::new();
    for plugin in starting {
        if let Some(reason) = needs_one_of(&plugin.declaration, &left_out) {
            let plugin_id = plugin.declaration.id.as_str();
            warn!(plugin_id, reason, "plugin left out");
            left_out.insert(plugin_id.to_string(), reason);
            continue;
        }
        if !plugin.declaration.lifecycle.activate_on_startup {
            continue;
        }

        let activate_started = Instant::now();
        let context = plugin_lifecycle_context(
            config,
            paths,
            &plugin.declaration,
            PluginLifecycleAvailability {
                services: available_services.clone(),
                capabilities: available_capabilities.clone(),
                enabled_plugins: enabled_plugins.clone(),
                search_roots: plugin_search_roots.clone(),
                registered_plugins: registered_plugins.clone(),
            },
        );
        let activation_connection_guard = enter_host_kernel_connection(connection_info.clone());
        // `map_or_else` trips `result_large_err` here because plugin activation
        // returns the repository-wide `PluginError`; the explicit match keeps the
        // large error type out of closure signatures.
        switchy_log::info!(
            plugin_id = plugin.declaration.id.as_str(),
            "server.startup.plugin.activate.begin"
        );
        let activate_result = plugin.activate_async(&context).await;
        switchy_log::info!(
            plugin_id = plugin.declaration.id.as_str(),
            succeeded = activate_result.is_ok(),
            "server.startup.plugin.activate.complete"
        );
        drop(activation_connection_guard);
        if let Err(error) = activate_result {
            // The activation error is the primary diagnostic: log it before
            // cleanup, and keep it on every cleanup failure reported instead.
            let plugin_id = plugin.declaration.id.as_str();
            switchy_log::error!(plugin_id, %error, "server.startup.plugin.activate.failed");
            if !plugin.is_scoped() {
                if let Err(cleanup) = plugin.deactivate_async(&context).await {
                    warn!(plugin_id, error = %cleanup, "plugin that did not activate did not stop cleanly");
                }
                warn!(plugin_id, "plugin left out");
                left_out.insert(
                    plugin_id.to_string(),
                    format!("it did not activate: {error}"),
                );
                continue;
            }
            let cleanup_context = || {
                format!(
                    "activation failed for '{plugin_id}' ({error}); rolling back startup failed"
                )
            };
            plugin
                .cancel_background_tasks()
                .with_context(cleanup_context)?;
            for activated_plugin in &activated {
                activated_plugin
                    .cancel_background_tasks()
                    .with_context(cleanup_context)?;
            }
            plugin
                .drain_background_tasks()
                .await
                .with_context(cleanup_context)?;
            for activated_plugin in &activated {
                activated_plugin
                    .drain_background_tasks()
                    .await
                    .with_context(cleanup_context)?;
            }
            {
                let _connection = enter_host_kernel_connection(connection_info.clone());
                if let Err(cleanup) = plugin.deactivate_async(&context).await {
                    return Err(bmux_error::err!(
                        "activation failed for '{}': {error}; partial activation cleanup failed: {cleanup}",
                        plugin.declaration.id.as_str(),
                    ));
                }
            }
            emit_plugin_runtime_phase_timing(
                &PhasePayload::new("plugin.lifecycle.activate")
                    .field("plugin_id", plugin.declaration.id.as_str())
                    .field("ready_signal_count", plugin.declaration.ready_signals.len())
                    .field("error", error.to_string())
                    .field("total_us", activate_started.elapsed().as_micros())
                    .finish(),
            );
            for activated_plugin in activated.into_iter().rev() {
                let context = plugin_lifecycle_context(
                    config,
                    paths,
                    &activated_plugin.declaration,
                    PluginLifecycleAvailability {
                        services: available_services.clone(),
                        capabilities: available_capabilities.clone(),
                        enabled_plugins: enabled_plugins.clone(),
                        search_roots: plugin_search_roots.clone(),
                        registered_plugins: registered_plugins.clone(),
                    },
                );
                activated_plugin
                    .drain_background_tasks()
                    .await
                    .with_context(cleanup_context)?;
                let _host_kernel_connection_guard =
                    enter_host_kernel_connection(connection_info.clone());
                let deactivate_result = activated_plugin.deactivate_async(&context).await;
                if let Err(deactivate_error) = deactivate_result {
                    warn!(
                        "failed rolling back plugin activation for {}: {deactivate_error}",
                        activated_plugin.declaration.id.as_str()
                    );
                }
            }
            return Err(error).with_context(|| {
                format!(
                    "failed activating plugin '{}'",
                    plugin.declaration.id.as_str()
                )
            });
        }

        emit_plugin_runtime_phase_timing(
            &PhasePayload::new("plugin.lifecycle.activate")
                .field("plugin_id", plugin.declaration.id.as_str())
                .field("ready_signal_count", plugin.declaration.ready_signals.len())
                .field("status", 0_i32)
                .field("total_us", activate_started.elapsed().as_micros())
                .finish(),
        );
        activated_count += 1;
        activated.push(plugin);
        mark_plugin_ready_signals(plugin);
        // Record that this process holds the activated provider for
        // `plugin`'s typed services. Plugin-to-plugin typed calls
        // consult the `ServiceLocationMap` and stay in-process when
        // the target is `Local`; remote callers (attach / CLI) mark
        // the same plugins as `Remote` so their typed calls forward
        // here via `Request::InvokeService`.
        bmux_plugin::global_service_locations().mark_local(plugin.declaration.id.as_str());
    }

    let running: Vec<ProductionPlugin> = loaded_plugins
        .iter()
        .filter(|plugin| !left_out.contains_key(plugin.declaration.id.as_str()))
        .cloned()
        .collect();
    install_typed_service_registry(&running, config, paths)?;
    emit_plugin_runtime_phase_timing(
        &PhasePayload::new("plugin.lifecycle.activate_all")
            .field("plugin_count", loaded_plugins.len())
            .field("activated_count", activated_count)
            .field("total_us", total_started.elapsed().as_micros())
            .finish(),
    );

    Ok(left_out)
}

/// Why `plugin` cannot run without the plugins that were `left_out`, if it
/// cannot.
fn needs_one_of(
    plugin: &bmux_plugin::PluginDeclaration,
    left_out: &installed::Problems,
) -> Option<String> {
    plugin
        .dependencies
        .iter()
        .find(|dependency| {
            dependency.required && left_out.contains_key(dependency.plugin_id.as_str())
        })
        .map(|dependency| needs_missing(dependency.plugin_id.as_str()))
}

fn needs_missing(plugin_id: &str) -> String {
    format!("it needs '{plugin_id}', which does not run")
}

/// Tear `stopping` down (see [`tear_down_plugins`]), telling them which
/// `loaded_plugins` this host has.
pub(super) async fn deactivate_loaded_plugins(
    stopping: &[ProductionPlugin],
    loaded_plugins: &[ProductionPlugin],
    extension_points: &bmux_plugin::ExtensionPoints,
    config: &BmuxConfig,
    paths: &ConfigPaths,
    progress: &bmux_plugin_runtime::shutdown_progress::ShutdownProgress,
) -> Result<()> {
    let connection_info = host_connection_info(paths);
    let plugin_search_roots = resolve_plugin_search_paths(config, paths)
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let available_capabilities = core_provided_capabilities()
        .into_iter()
        .chain(
            loaded_plugins
                .iter()
                .flat_map(|plugin| plugin.declaration.provided_capabilities.iter().cloned()),
        )
        .map(|capability| capability.to_string())
        .collect::<Vec<_>>();
    let available_services = service_descriptors_from_declarations(
        loaded_plugins.iter().map(|plugin| &plugin.declaration),
    );
    let enabled_plugins = loaded_plugins
        .iter()
        .map(|plugin| plugin.declaration.id.as_str().to_string())
        .collect::<Vec<_>>();
    let registered_plugins = registered_plugin_infos_from_loaded(loaded_plugins);
    let availability = PluginLifecycleAvailability {
        services: available_services,
        capabilities: available_capabilities,
        enabled_plugins,
        search_roots: plugin_search_roots,
        registered_plugins,
    };
    let plugins = stopping
        .iter()
        .map(|plugin| LoadedPluginTeardown {
            plugin,
            config,
            paths,
            availability: &availability,
            connection_info: &connection_info,
        })
        .collect::<Vec<_>>();
    tear_down_plugins(&plugins, extension_points, &|step| {
        if let Err(error) = progress.advance(step) {
            switchy_log::warn!(%error, "shutdown progress publication failed");
        }
    })
    .await
}

/// What a server that starts has loaded so far. A start that fails has to
/// [give it up](Self::give_up): each loaded plugin keeps the runtime alive,
/// and the process ends only after the runtime.
#[derive(Default)]
pub(super) struct StartingPlugins(Option<Starting>);

struct Starting {
    live: LivePlugins,
    /// Plugins that stop still call it.
    server: bmux_server::BmuxServer,
    /// No other server starts before these plugins stopped.
    _ownership: Option<Arc<super::startup_ownership::StartupOwnership>>,
    config: BmuxConfig,
    paths: ConfigPaths,
}

impl StartingPlugins {
    pub(super) fn loaded(
        &mut self,
        server: &bmux_server::BmuxServer,
        ownership: Option<&Arc<super::startup_ownership::StartupOwnership>>,
        live: &LivePlugins,
        config: &BmuxConfig,
        paths: &ConfigPaths,
    ) {
        self.0 = Some(Starting {
            live: live.clone(),
            server: server.clone(),
            _ownership: ownership.cloned(),
            config: config.clone(),
            paths: paths.clone(),
        });
    }

    /// The server tears its plugins down itself from here on.
    pub(super) fn leave(&mut self) {
        self.0 = None;
    }

    /// Stop the plugins of a server that did not start, those that never
    /// activated included.
    pub(super) async fn give_up(self) {
        // Also when a later plugin did not load: the first ones are here.
        LOADED_PLUGIN_CACHE.with(|cache| cache.borrow_mut().clear());
        let Some(starting) = self.0 else { return };
        // It saves nothing, so all waits share the bound of a process that ends.
        bmux_plugin_runtime::begin_shutdown();
        let loaded = starting.live.snapshot();
        // A failed activation has already ended that of the others.
        let stopping: Vec<_> = loaded
            .iter()
            .filter(|plugin| !plugin.is_released())
            .cloned()
            .collect();
        if let Err(error) = deactivate_loaded_plugins(
            &stopping,
            &loaded,
            &starting.server.extension_points(),
            &starting.config,
            &starting.paths,
            &bmux_plugin_runtime::shutdown_progress::ShutdownProgress::default(),
        )
        .await
        {
            warn!("plugins of a server that did not start: {error:#}");
        }
    }
}

/// One plugin's part in server shutdown, as [`tear_down_plugins`] drives it.
trait PluginTeardown: Sync {
    fn plugin_id(&self) -> &str;
    /// Stop the plugin's producers (background tasks, retained calls).
    fn cancel(&self) -> bmux_plugin_sdk::Result<()>;
    /// Wait for the plugin's background work to settle.
    fn drain(&self) -> impl std::future::Future<Output = bmux_plugin_sdk::Result<()>> + Send;
    /// Whether the plugin has something to end: its activation, or without
    /// one the instance itself.
    fn deactivates(&self) -> bool;
    fn deactivate(&self) -> impl std::future::Future<Output = Result<()>> + Send;
}

/// Tear every plugin down: cancel all producers while every provider is
/// still alive, drain them together, then deactivate in reverse load order.
///
/// One plugin's failure is that plugin's: it is reported, and every other
/// plugin is still drained and deactivated. A plugin whose background work
/// did not drain is not deactivated (its activation stays retained and the
/// runtime's bound reports it). All failures are returned together at the
/// end.
///
/// Each plugin's extension contributions are withdrawn from `points` at its
/// turn, before its deactivation, so no host point calls an instance that
/// is going away.
async fn tear_down_plugins<P: PluginTeardown>(
    plugins: &[P],
    points: &bmux_plugin::ExtensionPoints,
    progress: &(impl Fn(&str) + Sync),
) -> Result<()> {
    let mut failures = Vec::new();
    for plugin in plugins {
        if let Err(error) = plugin.cancel() {
            failures.push(format!(
                "'{}' background cancellation failed: {error}",
                plugin.plugin_id()
            ));
        }
    }
    let drains = plugins.iter().map(|plugin| async move {
        switchy_log::info!(plugin_id = plugin.plugin_id(), "shutdown background drain started");
        let result = plugin.drain().await;
        progress("plugin background scope drained");
        switchy_log::info!(plugin_id = plugin.plugin_id(), error = ?result.as_ref().err(), "shutdown background drain completed");
        result
    });
    let mut undrained = std::collections::BTreeSet::new();
    for (index, result) in switchy_async::future::join_all(drains)
        .await
        .into_iter()
        .enumerate()
    {
        if let Err(error) = result {
            failures.push(format!(
                "'{}' background cleanup failed: {error}",
                plugins[index].plugin_id()
            ));
            undrained.insert(index);
        }
    }
    for (index, plugin) in plugins.iter().enumerate().rev() {
        points.withdraw(plugin.plugin_id());
        if undrained.contains(&index) || !plugin.deactivates() {
            continue;
        }
        match plugin.deactivate().await {
            Ok(()) => progress("plugin deactivated"),
            Err(error) => failures.push(format!("{error:#}")),
        }
    }
    bmux_error::ensure!(
        failures.is_empty(),
        "plugin teardown failed: {}",
        failures.join("; ")
    );
    Ok(())
}

/// A loaded plugin with what its deactivation context needs.
struct LoadedPluginTeardown<'a> {
    plugin: &'a ProductionPlugin,
    config: &'a BmuxConfig,
    paths: &'a ConfigPaths,
    availability: &'a PluginLifecycleAvailability,
    connection_info: &'a HostConnectionInfo,
}

impl PluginTeardown for LoadedPluginTeardown<'_> {
    fn plugin_id(&self) -> &str {
        self.plugin.declaration.id.as_str()
    }

    fn cancel(&self) -> bmux_plugin_sdk::Result<()> {
        self.plugin.cancel_background_tasks()
    }

    async fn drain(&self) -> bmux_plugin_sdk::Result<()> {
        self.plugin.drain_background_tasks().await
    }

    fn deactivates(&self) -> bool {
        self.plugin.declaration.lifecycle.activate_on_startup || !self.plugin.needs_deactivation()
    }

    async fn deactivate(&self) -> Result<()> {
        if !self.plugin.needs_deactivation() {
            return self
                .plugin
                .release_unactivated()
                .await
                .with_context(|| format!("failed releasing plugin '{}'", self.plugin_id()));
        }
        let context = plugin_lifecycle_context(
            self.config,
            self.paths,
            &self.plugin.declaration,
            self.availability.clone(),
        );
        let failed = || format!("failed deactivating plugin '{}'", self.plugin_id());
        self.plugin
            .drain_background_tasks()
            .await
            .with_context(failed)?;
        let _host_kernel_connection_guard =
            enter_host_kernel_connection(self.connection_info.clone());
        self.plugin
            .deactivate_async(&context)
            .await
            .with_context(failed)?;
        Ok(())
    }
}

/// Tell the plugins that a signal asked the server, at `at`, to stop: it may
/// have reached the programs the server runs too, so what these did since is
/// not what the user did. Each plugin hears of it whatever another does.
pub(super) async fn announce_stop_requested(
    loaded_plugins: &PluginSnapshot,
    // simulation-safe: only names the type; every reading is `switchy_time`'s
    at: std::time::SystemTime,
) {
    let mut event = plugin_system_event("server_stop_requested");
    let at = at
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    event.payload["requested_at_epoch_ms"] = u64::try_from(at).unwrap_or(u64::MAX).into();
    dispatch_event(loaded_plugins, event, event_queue::STOP_ANNOUNCEMENT_LIMIT).await;
}

/// What the server reports for the plugins that handle events, from now on.
/// Made before they activate, so that what one reads while it activates and
/// what it hears afterwards leave no gap.
pub(super) fn plugin_host_events(
    server: &bmux_server::BmuxServer,
    live_plugins: &LivePlugins,
) -> bmux_server::HostEvents {
    let live_plugins = live_plugins.clone();
    server.host_events(move |event| reaches_plugins(&live_plugins, event))
}

/// Whether `event` may reach a plugin. Asked for every event, so what no plugin
/// subscribes to costs little and what never goes to plugins takes no room.
fn reaches_plugins(live_plugins: &LivePlugins, event: &ServerEvent) -> bool {
    let kind = PluginEvent {
        kind: plugin_event_kind_from_server_event(event),
        payload: bmux_plugin_sdk::PluginEventPayload::Null,
    };
    event_queue::is_received(&live_plugins.snapshot(), live_plugins.held_events(), &kind)
        && !is_kept_from_plugins(event)
}

/// Whether no plugin gets `event`, also one that subscribes to everything: the
/// host itself tells them that the server starts and stops, and waits for them;
/// pane output is news to clients that show it.
fn is_kept_from_plugins(event: &ServerEvent) -> bool {
    matches!(
        event,
        ServerEvent::ServerStarted | ServerEvent::ServerStopping
    ) || is_pane_output_plugin_event(event)
}

/// Wakes the delivery of host events, as state that plugins may keep was
/// replaced as a whole. Several at once are one: what is read then has them all.
#[derive(Clone, Default)]
pub(super) struct StateReplaced(Arc<switchy_async::sync::Notify>);

impl StateReplaced {
    pub fn tell(&self) {
        self.0.notify_one();
    }
}

/// Queue what the server reports for the plugins that handle events. Never
/// ends: the server's own run does. Begins after `server_started`, which every
/// plugin so hears first.
pub(super) async fn deliver_host_events(
    live_plugins: LivePlugins,
    mut events: bmux_server::HostEvents,
    start: Start,
    replaced: StateReplaced,
) {
    let told = start.until_told().await;
    let late_steps = async {
        if told == started::Told::Early {
            // What the plugins read then may have been replaced since.
            start.steps_done().await;
            replaced.tell();
        }
    };
    let read_again = async {
        loop {
            replaced.0.notified().await;
            event_queue::queue_missed(&live_plugins.snapshot(), live_plugins.held_events(), 0);
        }
    };
    let reported = queue_host_events(&live_plugins, &mut events);
    let ((), (), ()) = switchy_async::join!(late_steps, read_again, reported);
}

async fn queue_host_events(live_plugins: &LivePlugins, events: &mut bmux_server::HostEvents) {
    while let Some(event) = events.next().await {
        let event = match event {
            HostEvent::Reported(event) => event,
            HostEvent::Missed(count) => {
                warn!(
                    count,
                    "events of the server were lost before plugins got them"
                );
                event_queue::queue_missed(
                    &live_plugins.snapshot(),
                    live_plugins.held_events(),
                    count,
                );
                continue;
            }
        };
        match plugin_event_from_server_event(&event) {
            Ok(event) => {
                event_queue::queue_event(
                    &live_plugins.snapshot(),
                    live_plugins.held_events(),
                    event,
                );
            }
            Err(error) => warn!(%error, "server event does not reach plugins"),
        }
    }
    std::future::pending::<()>().await;
}

/// What this thread's commands resolve against, if it was initialized.
fn current_command_state() -> Option<RuntimeCommandState> {
    RUNTIME_COMMAND_STATE_CACHE.with(|slot| slot.borrow().clone())
}

/// Run `callback` on a blocking worker, with the caller's explicitly pinned
/// `state` there too: a callback never discovers user roots. In place, its
/// waits would poll runtime resources inside this task without ever yielding,
/// and once the task's cooperative budget ran out every poll would answer
/// pending with an immediate wake: a livelock of the calling task.
async fn dispatch_plugin_callback<F>(
    state: Arc<Option<RuntimeCommandState>>,
    callback: F,
) -> Result<Result<()>>
where
    F: FnOnce() -> Result<()> + Send + 'static,
{
    switchy_async::task::spawn_blocking(move || {
        struct RestoreState(Option<RuntimeCommandState>);
        impl Drop for RestoreState {
            fn drop(&mut self) {
                RUNTIME_COMMAND_STATE_CACHE.with(|slot| *slot.borrow_mut() = self.0.take());
            }
        }
        let _restore = RestoreState(
            RUNTIME_COMMAND_STATE_CACHE.with(|slot| slot.replace(Arc::unwrap_or_clone(state))),
        );
        callback()
    })
    .await
    .context("join plugin event dispatch")
}

fn is_pane_output_plugin_event(event: &bmux_client::ServerEvent) -> bool {
    let bmux_client::ServerEvent::PluginBusEvent { kind, payload } = event else {
        return false;
    };
    if kind != bmux_pane_runtime_plugin_api::pane_runtime_events::EVENT_KIND.as_str() {
        return false;
    }
    serde_json::from_slice::<bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent>(payload)
        .is_ok_and(|event| {
            matches!(
                event,
                bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent::OutputAvailable { .. }
            )
        })
}

pub(super) fn plugin_event_from_server_event(
    event: &bmux_client::ServerEvent,
) -> Result<PluginEvent> {
    Ok(PluginEvent {
        kind: plugin_event_kind_from_server_event(event),
        payload: serde_json::to_value(event).context("failed encoding server event payload")?,
    })
}

/// Translate a legacy `ServerEvent` into a namespaced [`PluginEventKind`].
///
/// The returned kind uses the `bmux.core/<event-name>` namespace for now so
/// every legacy server-emitted event slots into the generic kind scheme.
/// Once the server-side domain concepts are owned by plugins (sessions /
/// windows / contexts / clients), each plugin will publish its own event
/// streams with its own kinds and this shim disappears.
pub(super) fn plugin_event_kind_from_server_event(
    event: &bmux_client::ServerEvent,
) -> PluginEventKind {
    PluginEventKind::from_owned(format!("bmux.core/{}", server_event_name(event)))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Status clamped to 0..255 before cast
pub(super) async fn run_plugin_command(
    plugin_id: &str,
    command_name: &str,
    args: &[String],
) -> Result<u8> {
    let state = runtime_command_state()?;
    run_plugin_command_with_state(&state, plugin_id, command_name, args).await
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Status clamped to 0..255 before cast
pub(super) async fn run_plugin_command_with_state(
    state: &RuntimeCommandState,
    plugin_id: &str,
    command_name: &str,
    args: &[String],
) -> Result<u8> {
    run_plugin_command_with_target(Some(state), plugin_id, command_name, args, None).await
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Status clamped to 0..255 before cast
pub(super) async fn run_plugin_command_with_target(
    state: Option<&RuntimeCommandState>,
    plugin_id: &str,
    command_name: &str,
    args: &[String],
    target_override: Option<&str>,
) -> Result<u8> {
    let owned;
    let state = if let Some(state) = state {
        state
    } else {
        owned = runtime_command_state()?;
        &owned
    };
    let mut selected = state.clone();
    selected.connection_target = target_override.map(str::to_owned);
    let state = &selected;
    // Resolve once without requiring a live daemon. A host-independent command
    // may run without opening any connection; an actual host request must use
    // this exact selected target or fail, never reconnect to a later default.
    let target = crate::connection::StopTarget::resolve_in(
        &state.config,
        crate::connection::ConnectionContext::new(target_override),
    )
    .map_err(|error| format!("selected command target unavailable: {error:#}"));
    let execution =
        run_command_on_selected_target(state, plugin_id, command_name, args, target).await?;
    if execution.status != 0
        && let Some(error) = execution.outcome.error_message.as_deref()
    {
        switchy_process::eprintln!("{error}");
    }
    Ok(execution.status.clamp(0, i32::from(u8::MAX)) as u8)
}

/// How long a command waits for one answer of the server.
///
/// Not `general.server_timeout`: that is how long a server may take to answer at all, and what a
/// command asks for may rightly take longer. A cluster agrees on a change over slow links, and an
/// invite waits for the machine it is for. The server bounds each such wait itself and says what
/// came of it; a command that gives up first leaves whoever ran it without knowing whether it was
/// done. They can still interrupt it, and a connection that breaks ends the wait.
const COMMAND_ANSWER: Duration = Duration::from_mins(10);

async fn run_command_on_selected_target(
    state: &RuntimeCommandState,
    plugin_id: &str,
    command_name: &str,
    args: &[String],
    target: std::result::Result<crate::connection::StopTarget, String>,
) -> Result<PluginCommandExecution> {
    let (dispatch, _owner, mut requests) = super::plugin_kernel::CommandDispatch::channel();
    let state = state.clone();
    let plugin_id = plugin_id.to_owned();
    let command_name = command_name.to_owned();
    let args = args.to_vec();
    let command = switchy_async::task::spawn_blocking(move || {
        run_plugin_command_internal_with_state(
            Some(&state),
            &plugin_id,
            &command_name,
            CommandArguments::Parsed(&args),
            None,
            None,
            Vec::new(),
            bmux_plugin_sdk::NativeCommandInvocationSource::Cli,
            Some(dispatch),
            None,
        )
    });
    let pump = switchy_async::task::spawn(async move {
        let mut client = None;
        let mut connection_failure = None;
        let mut command = command;
        let execution = loop {
            switchy_async::select! {
                result = &mut command => break result.context("selected command worker failed")?,
                Some(request) = requests.recv() => {
                    if request.is_cancelled() {
                        request.reject();
                    } else {
                        if client.is_none() && connection_failure.is_none() {
                            let connected = match &target {
                                Ok(target) => target.connect("plugin-command").await
                                    .map_err(|error| format!("selected command connection failed: {error:#}")),
                                Err(error) => Err(error.clone()),
                            };
                            match connected {
                                Ok(mut connected) => {
                                    connected.set_request_timeout(COMMAND_ANSWER);
                                    client = Some(connected);
                                }
                                Err(error) => connection_failure = Some(error),
                            }
                        }
                        if let Some(connection) = client.as_mut() {
                            let wire = request.wire_request(connection.negotiated_protocol());
                            let result = connection.request_raw(wire).await;
                            if let Err(error) = &result {
                                connection_failure = Some(format!("selected command transport failed; no reconnect: {error}"));
                            }
                            request.respond(result.map_err(bmux_error::Error::from));
                            if connection_failure.is_some() { client = None; }
                        } else {
                            request.reject_unavailable(connection_failure.as_deref()
                                .unwrap_or("selected command connection unavailable"));
                        }
                    }
                }
            }
        };
        requests.close();
        while let Some(request) = requests.recv().await {
            request.reject();
        }
        execution
    });
    // Dropping this observer cancels new work through _owner, but never aborts
    // the connection-owning pump or an already-dispatched effect.
    pump.await.context("selected command pump failed")?
}

pub(super) fn run_plugin_keybinding_command(
    plugin_id: &str,
    command_name: &str,
    args: &[String],
    kernel_client_factory: Option<&KernelClientFactory>,
    caller_client_id: Option<switchy_uuid::Uuid>,
) -> Result<PluginCommandExecution> {
    run_plugin_keybinding_command_with_active_bindings(
        plugin_id,
        command_name,
        args,
        kernel_client_factory,
        caller_client_id,
        Vec::new(),
    )
}

pub(super) fn run_plugin_keybinding_command_with_active_bindings(
    plugin_id: &str,
    command_name: &str,
    args: &[String],
    kernel_client_factory: Option<&KernelClientFactory>,
    caller_client_id: Option<switchy_uuid::Uuid>,
    active_keybindings: Vec<bmux_plugin_sdk::ActiveKeybinding>,
) -> Result<PluginCommandExecution> {
    run_plugin_command_internal(
        plugin_id,
        command_name,
        args,
        kernel_client_factory,
        caller_client_id,
        active_keybindings,
        bmux_plugin_sdk::NativeCommandInvocationSource::AttachKeybinding,
    )
}

#[allow(clippy::too_many_arguments)] // The attach worker's selected route, caller and frontend owner are independent inputs.
pub(super) fn run_plugin_keybinding_command_with_dispatch(
    state: &RuntimeCommandState,
    plugin_id: &str,
    command_name: &str,
    args: &[String],
    caller_client_id: Option<switchy_uuid::Uuid>,
    active_keybindings: Vec<bmux_plugin_sdk::ActiveKeybinding>,
    dispatch: super::plugin_kernel::CommandDispatch,
    frontends: Option<&OwnedFrontends>,
) -> Result<PluginCommandExecution> {
    run_plugin_command_internal_with_state(
        Some(state),
        plugin_id,
        command_name,
        CommandArguments::Requested(args),
        None,
        caller_client_id,
        active_keybindings,
        bmux_plugin_sdk::NativeCommandInvocationSource::AttachKeybinding,
        Some(dispatch),
        frontends.map(CommandOwner::Frontends),
    )
}

pub(super) fn run_plugin_command_with_selected_dispatch(
    state: &RuntimeCommandState,
    request: &bmux_plugin_sdk::PluginCliCommandRequest,
    dispatch: super::plugin_kernel::CommandDispatch,
) -> Result<PluginCommandExecution> {
    run_plugin_command_internal_with_state(
        Some(state),
        &request.plugin_id,
        &request.command_name,
        CommandArguments::Requested(&request.arguments),
        None,
        None,
        Vec::new(),
        bmux_plugin_sdk::NativeCommandInvocationSource::Cli,
        Some(dispatch),
        None,
    )
}

/// Run a plugin command requested by an authenticated server caller, such as
/// the core CLI bridge service. The command's host services dispatch through
/// this exact server invocation context, so they observe the requesting
/// client and stream; no cached lifecycle authority, ambient kernel context or
/// CLI transport stands in for it.
pub(super) fn run_plugin_command_with_service_authority(
    state: &RuntimeCommandState,
    request: &bmux_plugin_sdk::PluginCliCommandRequest,
    caller_client_id: Option<switchy_uuid::Uuid>,
    authority: super::plugin_kernel::AuthenticatedServiceInvocation,
    startup_instances: &[ProductionPlugin],
) -> Result<PluginCommandExecution> {
    // A backend plugin runs on the very instance the server started: its state,
    // host registry and runtime identity are the ones its providers use. Only
    // a plugin this host never started (no Backend role) is loaded per command.
    let instance = startup_instances
        .iter()
        .find(|loaded| loaded.declaration.id.as_str() == request.plugin_id);
    // Loading a second instance of a backend plugin that is being replaced
    // would run two of it at once.
    bmux_error::ensure!(
        instance.is_some()
            || state
                .registry
                .get(&request.plugin_id)
                .is_none_or(|plugin| { !installed::has_backend(plugin) }),
        "plugin '{}' is not running",
        request.plugin_id
    );
    run_plugin_command_internal_with_state(
        Some(state),
        &request.plugin_id,
        &request.command_name,
        CommandArguments::Requested(&request.arguments),
        None,
        caller_client_id,
        Vec::new(),
        bmux_plugin_sdk::NativeCommandInvocationSource::AttachKeybinding,
        None,
        Some(CommandOwner::Server(ServerCommandAuthority {
            authority,
            instance,
        })),
    )
}

/// Who owns the instance a command runs on, when not a fresh command-local one.
pub(super) enum CommandOwner<'a> {
    Server(ServerCommandAuthority<'a>),
    /// A host's owned instances (e.g. one attachment's), activated with that
    /// host's activation binder for the host's lifetime.
    Frontends(&'a OwnedFrontends),
}
impl<'a> CommandOwner<'a> {
    fn split(
        owner: Option<Self>,
    ) -> (
        Option<super::plugin_kernel::AuthenticatedServiceInvocation>,
        Option<&'a ProductionPlugin>,
        Option<&'a OwnedFrontends>,
    ) {
        match owner {
            None => (None, None, None),
            Some(Self::Server(command)) => (Some(command.authority), command.instance, None),
            Some(Self::Frontends(frontends)) => (None, None, Some(frontends)),
        }
    }
}

/// A server-authenticated command request and the startup instance (if this
/// host started the plugin) that must execute it.
pub(super) struct ServerCommandAuthority<'a> {
    authority: super::plugin_kernel::AuthenticatedServiceInvocation,
    instance: Option<&'a ProductionPlugin>,
}

pub(super) fn run_plugin_keybinding_command_with_state(
    state: &RuntimeCommandState,
    plugin_id: &str,
    command_name: &str,
    args: &[String],
    kernel_client_factory: Option<&KernelClientFactory>,
    caller_client_id: Option<switchy_uuid::Uuid>,
) -> Result<PluginCommandExecution> {
    run_plugin_command_internal_with_state(
        Some(state),
        plugin_id,
        command_name,
        CommandArguments::Requested(args),
        kernel_client_factory,
        caller_client_id,
        Vec::new(),
        bmux_plugin_sdk::NativeCommandInvocationSource::AttachKeybinding,
        None,
        None,
    )
}

#[derive(Debug, Clone)]
pub(super) struct PluginCommandPolicyHints {
    pub(super) execution: bmux_plugin_sdk::CommandExecutionKind,
    pub(super) execution_class: bmux_plugin::PluginExecutionClass,
    pub(super) required_capabilities: Vec<HostScope>,
}

pub(super) fn plugin_command_policy_hints(
    state: &RuntimeCommandState,
    plugin_id: &str,
    command_name: &str,
) -> Result<PluginCommandPolicyHints> {
    let registry = &state.registry;
    let available = registry.plugin_ids();
    let plugin = registry
        .get(plugin_id)
        .with_context(|| format_plugin_not_found_message(plugin_id, &available))?;
    if !state
        .enabled_plugins
        .iter()
        .any(|enabled| enabled == plugin_id)
    {
        bmux_error::bail!("{}", format_plugin_not_enabled_message(plugin_id));
    }

    let command = plugin
        .declaration
        .commands
        .iter()
        .find(|entry| entry.name == command_name)
        .ok_or_else(|| {
            bmux_error::err!("plugin '{plugin_id}' does not declare command '{command_name}'")
        })?;

    Ok(PluginCommandPolicyHints {
        execution: command.execution.clone(),
        execution_class: plugin.declaration.execution_class,
        required_capabilities: plugin
            .declaration
            .required_capabilities
            .iter()
            .cloned()
            .collect(),
    })
}

pub(super) struct PluginCommandExecution {
    pub(super) status: i32,
    pub(super) outcome: PluginCommandOutcome,
}

pub(super) fn run_plugin_command_internal(
    plugin_id: &str,
    command_name: &str,
    args: &[String],
    kernel_client_factory: Option<&KernelClientFactory>,
    caller_client_id: Option<switchy_uuid::Uuid>,
    active_keybindings: Vec<bmux_plugin_sdk::ActiveKeybinding>,
    invocation_source: bmux_plugin_sdk::NativeCommandInvocationSource,
) -> Result<PluginCommandExecution> {
    let span = switchy_log::span!(
        target: "bmux_cli::runtime::plugin_command",
        switchy_log::Level::DEBUG,
        "run_plugin_command_internal",
        plugin_id = %plugin_id,
        command_name = %command_name,
        invocation_source = ?invocation_source,
        args_count = args.len(),
        status = switchy_log::field::Empty,
        error = switchy_log::field::Empty,
    );
    let _entered = span.enter();
    run_plugin_command_internal_with_state(
        None,
        plugin_id,
        command_name,
        CommandArguments::Requested(args),
        kernel_client_factory,
        caller_client_id,
        active_keybindings,
        invocation_source,
        None,
        None,
    )
}

fn bind_captured_command_route(
    context: &NativeCommandContext,
) -> Result<Option<bmux_plugin::AsyncCommandRouteGuard>> {
    bmux_plugin::capture_async_command_route(bmux_plugin::ASYNC_SERVICE_ROUTE_V1)
        .ok()
        .map(|route| {
            let services = context
                .services
                .iter()
                .filter(|service| {
                    context
                        .required_capabilities
                        .iter()
                        .chain(context.provided_capabilities.iter())
                        .any(|capability| capability == service.capability.as_str())
                })
                .cloned()
                .collect();
            route
                .with_services(services)
                .map(bmux_plugin::enter_async_command_route)
        })
        .transpose()
        .map_err(bmux_error::Error::msg)
}

fn settle_command_cleanup<T>(work: impl std::future::Future<Output = T>) -> T {
    /// Whether it was woken since it last waited.
    #[derive(Default)]
    struct Wake(
        switchy_thread::sync::Mutex<bool>,
        switchy_thread::sync::Condvar,
    );
    impl Wake {
        fn woken(&self) -> switchy_thread::sync::MutexGuard<'_, bool> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
    }
    impl std::task::Wake for Wake {
        fn wake(self: Arc<Self>) {
            *self.woken() = true;
            self.1.notify_one();
        }
    }
    let wake = Arc::new(Wake::default());
    let waker = std::task::Waker::from(Arc::clone(&wake));
    let mut context = std::task::Context::from_waker(&waker);
    let mut work = std::pin::pin!(work);
    loop {
        match std::future::Future::poll(work.as_mut(), &mut context) {
            std::task::Poll::Ready(result) => return result,
            std::task::Poll::Pending => {
                let mut woken = wake
                    .1
                    .wait_while(wake.woken(), |woken| !*woken)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *woken = false;
            }
        }
    }
}

/// A plugin command's arguments, by whether the command's declaration was
/// applied to them already.
#[derive(Clone, Copy)]
enum CommandArguments<'a> {
    /// Checked and normalized by the command line parser. Checking again would
    /// refuse values it accepted, such as one given as `--name=--force`.
    Parsed(&'a [String]),
    /// As a key binding, a plugin or a server's client wrote them.
    Requested(&'a [String]),
}

impl CommandArguments<'_> {
    /// What the plugin gets. A command it does not declare is left to it to refuse.
    fn for_command(
        self,
        commands: &[bmux_plugin_sdk::PluginCommand],
        name: &str,
    ) -> Result<Vec<String>> {
        let command = commands.iter().find(|command| command.name == name);
        match (self, command) {
            (Self::Parsed(arguments), Some(command)) => Ok(command
                .normalize_inline_option_values(arguments)
                .unwrap_or_else(|| arguments.to_vec())),
            (Self::Requested(arguments), Some(command)) => {
                PluginCommandRegistry::accept_arguments(command, arguments).map_err(|error| {
                    // The parser's own words say what is wrong with which argument.
                    let refused = error
                        .downcast_ref::<bmux_cli_args::Error>()
                        .map(ToString::to_string);
                    refused.map_or(error, bmux_error::Error::msg)
                })
            }
            (Self::Parsed(arguments) | Self::Requested(arguments), None) => Ok(arguments.to_vec()),
        }
    }
}

/// Where a command comes from, told apart whether a person ran it on their own
/// command line or another plugin did there.
fn command_source(
    source: bmux_plugin_sdk::NativeCommandInvocationSource,
    caller_client_id: Option<switchy_uuid::Uuid>,
    dispatch: Option<&super::plugin_kernel::CommandDispatch>,
) -> bmux_plugin_sdk::NativeCommandInvocationSource {
    use bmux_plugin_sdk::NativeCommandInvocationSource::{Cli, LocalProcess};
    let by_a_person = dispatch.is_none_or(super::plugin_kernel::CommandDispatch::by_a_person);
    if source == Cli && caller_client_id.is_none() && by_a_person {
        LocalProcess
    } else {
        source
    }
}

#[allow(clippy::too_many_arguments)] // Command execution context is assembled from separate runtime subsystems.
fn run_plugin_command_internal_with_state(
    provided_state: Option<&RuntimeCommandState>,
    plugin_id: &str,
    command_name: &str,
    arguments: CommandArguments<'_>,
    kernel_client_factory: Option<&KernelClientFactory>,
    caller_client_id: Option<switchy_uuid::Uuid>,
    active_keybindings: Vec<bmux_plugin_sdk::ActiveKeybinding>,
    invocation_source: bmux_plugin_sdk::NativeCommandInvocationSource,
    command_dispatch: Option<super::plugin_kernel::CommandDispatch>,
    instance_owner: Option<CommandOwner<'_>>,
) -> Result<PluginCommandExecution> {
    let (command_authority, startup_instance, frontends) = CommandOwner::split(instance_owner);
    let total_started = Instant::now();
    let runtime_state_started = Instant::now();
    let cached_state;
    let state = if let Some(state) = provided_state {
        state
    } else {
        cached_state = runtime_command_state()?;
        &cached_state
    };
    // Select the caller's already-resolved snapshot before any factory load,
    // lifecycle admission or host CLI binding. This synchronous guard also
    // preserves the parent snapshot across nested selected command execution.
    let command_dispatch = command_dispatch.map(|dispatch| dispatch.with_state(state.clone()));
    let _selected_command_state = SelectedCommandStateGuard::enter(state);
    let runtime_state_us = runtime_state_started.elapsed().as_micros();
    let lookup_started = Instant::now();
    let config = &state.config;
    let paths = &state.paths;
    let registry = &state.registry;
    let available = registry.plugin_ids();
    let plugin = registry
        .get(plugin_id)
        .with_context(|| format_plugin_not_found_message(plugin_id, &available))?;
    let enabled_plugins = state.enabled_plugins.clone();

    if !enabled_plugins.iter().any(|enabled| enabled == plugin_id) {
        bmux_error::bail!("{}", format_plugin_not_enabled_message(plugin_id));
    }
    // Every entry point (CLI, keybinding, bridge, server) reaches the plugin
    // through this one place, so no command acts on arguments it does not
    // declare: a misspelled option must not mean "no option given".
    let args = arguments.for_command(&plugin.declaration.commands, command_name)?;
    let args = args.as_slice();
    let lookup_us = lookup_started.elapsed().as_micros();

    let invocation_source = command_source(
        invocation_source,
        caller_client_id,
        command_dispatch.as_ref(),
    );
    let context_started = Instant::now();
    let context = plugin_command_context(
        config,
        paths,
        &plugin.declaration,
        command_name,
        args,
        state.available_services.clone(),
        state.available_capability_names.clone(),
        enabled_plugins,
        state.plugin_search_roots.clone(),
        state.registered_plugin_infos.clone(),
        active_keybindings,
        caller_client_id,
        invocation_source,
    );
    let context_us = context_started.elapsed().as_micros();
    let instance = command_instance(
        plugin,
        state,
        &context,
        startup_instance,
        frontends,
        command_dispatch.is_some(),
    )?;
    let _host_kernel_connection_guard = enter_host_kernel_connection(context.connection.clone());
    let _host_kernel_factory_guard =
        kernel_client_factory.map(|f| enter_host_kernel_client_factory(Arc::clone(f)));
    let _async_route = bind_captured_command_route(&context)?;
    let run_started = Instant::now();
    let run_result = instance.loaded.run_command_with_dispatch(
        command_name,
        args,
        Some(&context),
        command_dispatch.as_ref(),
        command_authority,
    );
    // The issuing route (and its callback parent lease) ends with the command
    // invocation; deactivation below binds its own lifecycle route.
    drop(command_dispatch);
    if instance.retire && run_result.is_ok() {
        retire_command_local_plugin(state, plugin, &instance.loaded)?;
    }
    let run_us = run_started.elapsed().as_micros();
    let (status, outcome) = run_result.map_err(|error| {
        // Record the error on the current span so structured tracing
        // preserves the full failure shape rather than only the
        // formatted message string the caller sees.
        switchy_log::Span::current().record("error", switchy_log::field::display(&error));
        bmux_error::Error::msg(format_plugin_command_run_error(
            plugin_id,
            command_name,
            &error,
        ))
    })?;
    switchy_log::Span::current().record("status", status);
    if let Some(msg) = outcome.error_message.as_deref() {
        switchy_log::Span::current().record("error", msg);
    }
    emit_plugin_phase_timing(
        plugin_id,
        command_name,
        invocation_source,
        runtime_state_us,
        lookup_us,
        instance.load_us,
        context_us,
        run_us,
        total_started.elapsed().as_micros(),
    );
    Ok(PluginCommandExecution { status, outcome })
}

/// The instance one command runs on.
struct CommandInstance {
    loaded: Rc<ProductionPlugin>,
    /// Whether this command retires its fresh command-local instance after
    /// success. Startup and host-owned instances are retired by their owners.
    retire: bool,
    load_us: u128,
}

/// Select the instance for one command. A host-owned instance (a frontend,
/// or a plugin for a `host_instance` command) keeps one activation for its
/// owner's lifetime; only its owner retires it.
fn command_instance(
    plugin: &bmux_plugin::RegisteredPlugin,
    state: &RuntimeCommandState,
    context: &NativeCommandContext,
    startup_instance: Option<&ProductionPlugin>,
    frontends: Option<&OwnedFrontends>,
    command_local: bool,
) -> Result<CommandInstance> {
    let started = Instant::now();
    let (loaded, retire) = if let Some(instance) = startup_instance {
        (Rc::new(instance.clone()), command_local)
    } else if let Some(hosted) = frontends
        .map(|frontends| frontends.instance(plugin, state, context))
        .transpose()?
        .flatten()
    {
        (Rc::new(hosted), false)
    } else {
        (
            load_command_plugin(
                plugin,
                state,
                command_local.then_some(context.command.as_str()),
            )?,
            command_local,
        )
    };
    Ok(CommandInstance {
        loaded,
        retire,
        load_us: started.elapsed().as_micros(),
    })
}

/// Load the plugin implementation for one command. A command-local activation
/// must never cache a prior command's transport capability, so selected
/// command routes always load a fresh instance; server-owned legacy callers
/// retain their startup cache path.
fn load_command_plugin(
    plugin: &bmux_plugin::RegisteredPlugin,
    state: &RuntimeCommandState,
    cli_command: Option<&str>,
) -> Result<Rc<ProductionPlugin>> {
    if cli_command.is_some() {
        let definitions = standalone_provider_definitions(plugin.declaration.id.as_str(), state)?;
        let loaded = load_plugin_with_definitions(
            plugin,
            &plugin_host_metadata(),
            &state.available_capability_providers,
            &state.config,
            &definitions,
            state,
            cli_command,
        )?;
        bind_standalone_ports(state, &loaded)?;
        Ok(Rc::new(loaded))
    } else {
        load_cached_plugin(plugin, state)
    }
}

/// Lifecycle context for an instance owned by this selected command runtime.
fn command_lifecycle_context(
    state: &RuntimeCommandState,
    declaration: &bmux_plugin::PluginDeclaration,
) -> NativeLifecycleContext {
    plugin_lifecycle_context(
        &state.config,
        &state.paths,
        declaration,
        PluginLifecycleAvailability {
            services: state.available_services.clone(),
            capabilities: state.available_capability_names.clone(),
            enabled_plugins: state.enabled_plugins.clone(),
            search_roots: state.plugin_search_roots.clone(),
            registered_plugins: state.registered_plugin_infos.clone(),
        },
    )
}

/// Retire a fresh command-local instance after its command succeeded.
/// Run `work` against a fresh instance of `plugin_id` in this process, activated for it: every
/// service invocation runs inside an activation, so a bare loaded instance refuses one. The
/// instance is retired afterwards, as a command-local plugin is.
///
/// # Errors
/// Lookup, load, activation and retirement failures, and `work`'s own.
pub(in crate::runtime) fn with_activated_local_plugin<T>(
    plugin_id: &str,
    work: impl FnOnce(&ProductionPlugin) -> Result<T>,
) -> Result<T> {
    let state = selected_command_state()?;
    let plugin = state.registry.get(plugin_id).with_context(|| {
        format_plugin_not_found_message(plugin_id, &state.registry.plugin_ids())
    })?;
    let definitions = standalone_provider_definitions(plugin_id, &state)?;
    let loaded = load_plugin_with_definitions(
        plugin,
        &plugin_host_metadata(),
        &state.available_capability_providers,
        &state.config,
        &definitions,
        &state,
        None,
    )
    .with_context(|| format!("failed loading plugin '{plugin_id}'"))?;
    bind_standalone_ports(&state, &loaded)?;
    let context = plugin_command_context(
        &state.config,
        &state.paths,
        &plugin.declaration,
        "",
        &[],
        state.available_services.clone(),
        state.available_capability_names.clone(),
        state.enabled_plugins.clone(),
        state.plugin_search_roots.clone(),
        state.registered_plugin_infos.clone(),
        Vec::new(),
        None,
        bmux_plugin_sdk::NativeCommandInvocationSource::Unknown,
    );
    if let Err(error) = loaded.activate_owned(&context) {
        // Settle the failed activation's cleanup; report the activation failure.
        if let Err(cleanup) = retire_command_local_plugin(&state, plugin, &loaded) {
            switchy_log::warn!(%plugin_id, %cleanup, "failed local plugin activation cleanup");
        }
        return Err(bmux_error::Error::from(error))
            .with_context(|| format!("plugin '{plugin_id}' activation failed"));
    }
    let result = work(&loaded);
    retire_command_local_plugin(&state, plugin, &loaded)?;
    result
}

fn retire_command_local_plugin(
    state: &RuntimeCommandState,
    plugin: &bmux_plugin::RegisteredPlugin,
    loaded: &ProductionPlugin,
) -> Result<()> {
    let lifecycle = command_lifecycle_context(state, &plugin.declaration);
    // On this blocking command worker the connection owner remains pumping.
    // Never destroy an uncertain/error operation or substitute timeout for
    // settlement. Successful terminal work retires its fresh instance.
    settle_command_cleanup(loaded.deactivate_async(&lifecycle))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_plugin_phase_timing(
    plugin_id: &str,
    command_name: &str,
    invocation_source: bmux_plugin_sdk::NativeCommandInvocationSource,
    runtime_state_us: u128,
    lookup_us: u128,
    load_us: u128,
    context_us: u128,
    run_us: u128,
    total_us: u128,
) {
    let payload = PhasePayload::new("plugin.command")
        .field("plugin_id", plugin_id)
        .field("command_name", command_name)
        .field("invocation_source", format!("{invocation_source:?}"))
        .field("runtime_state_us", runtime_state_us)
        .field("lookup_us", lookup_us)
        .field("load_us", load_us)
        .field("context_us", context_us)
        .field("run_us", run_us)
        .field("total_us", total_us)
        .finish();
    emit_phase_timing(PhaseChannel::Plugin, &payload);
}

/// Drive a future from a synchronous plugin callback. Commands normally run on
/// the CLI's multi-thread runtime; a current-thread worker cannot block in place,
/// and callers outside any runtime get a private current-thread runtime.
fn block_on_command<T>(future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    match switchy_async::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == switchy_async::RuntimeFlavor::MultiThread => {
            super::nested_wait::block_on_in_place(&handle, future)
        }
        Ok(_) => bmux_error::bail!("plugin command requires a blocking execution context"),
        Err(_) => switchy_async::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(future),
    }
}

/// Client-side maintenance before a command talks to the local server: remove a
/// stale pid file and apply the stale-build policy, as the built-in commands did.
#[cfg(any(
    feature = "bundled-plugin-snapshot",
    feature = "bundled-plugin-performance"
))]
fn local_server_preflight() -> std::result::Result<(), bmux_plugin_sdk::PluginCommandError> {
    block_on_command(super::cleanup_stale_pid_file())
        .and_then(|()| {
            crate::connection::apply_stale_build_policy(
                crate::connection::ConnectionPolicyScope::Normal,
            )
        })
        .map_err(|e| bmux_plugin_sdk::PluginCommandError::failed(format!("{e:#}")))
}

/// The terminal this invocation offers the sessions plugin's terminal
/// commands, bundled or dynamic (whether or not this build bundles it).
fn sessions_terminal(state: &RuntimeCommandState) -> Arc<bmux_plugin::ActivationBinder> {
    let target = state.connection_target.clone();
    let attach_target = target.clone();
    let detach_target = target.clone();
    bmux_session_terminal::binder(bmux_session_terminal::TerminalClient {
        drive: |future| block_on_command(future),
        connect_if_running: Arc::new(move |name| {
            let ctx = crate::connection::ConnectionContext::new(target.as_deref());
            block_on_command(crate::connection::connect_if_running_with_context(
                crate::connection::ConnectionPolicyScope::Normal,
                name,
                ctx,
            ))
        }),
        attach: Arc::new(move |target, follow, global| {
            let ctx = crate::connection::ConnectionContext::new(attach_target.as_deref());
            block_on_command(super::run_session_attach(target, follow, global, ctx))
        }),
        detach: Arc::new(move |request| {
            let ctx = crate::connection::ConnectionContext::new(detach_target.as_deref());
            block_on_command(super::run_session_detach(&request, ctx))
        }),
        map_error: super::map_cli_client_error,
    })
}

/// Offer `loaded` the host ports of this standalone invocation, in either
/// packaging mode: the sessions plugin's terminal commands and the
/// connections plugin's kiosk attach run on this process's terminal, and the
/// playbook plugin's runs use its keymap and attach client.
fn bind_standalone_ports(state: &RuntimeCommandState, loaded: &ProductionPlugin) -> Result<()> {
    if loaded.declaration.id.as_str() == "bmux.sessions" {
        loaded.bind_activation_binder(sessions_terminal(state))?;
    }
    #[cfg(feature = "saved-hosts")]
    if loaded.declaration.id.as_str() == "bmux.connections" {
        loaded.bind_activation_binder(bmux_connections_plugin_client::kiosk_attach::binder(
            Arc::new(|grant| block_on_command(super::kiosk_cli::attach_authorized(grant))),
        ))?;
    }
    #[cfg(feature = "playbook-host")]
    if loaded.declaration.id.as_str() == "bmux.playbook" {
        loaded.bind_activation_binder(bmux_playbook::host::port::binder(
            crate::playbook::engine::command_host(
                Some((state.config.clone(), state.paths.clone())),
                Some(state.clone()),
            ),
        ))?;
    }
    Ok(())
}

/// The definition of `plugin_id` for one-command instances (CLI command-local or
/// server-side command bridging), which never own server-lifetime runtime work.
/// Empty for a plugin that needs none of its own.
///
/// Only that one is made: each reads its whole manifest several times, and a client
/// that attaches loads many plugins.
#[cfg_attr(
    not(feature = "bundled-plugin-cluster"),
    expect(
        clippy::unnecessary_wraps,
        reason = "only the cluster definition is fallible; every entry is feature-gated"
    )
)]
#[cfg_attr(
    not(feature = "bundled-plugins"),
    allow(
        clippy::missing_const_for_fn,
        reason = "with no provider compiled in, the body is empty"
    )
)]
fn standalone_provider_definitions(
    plugin_id: &str,
    state: &RuntimeCommandState,
) -> Result<BTreeMap<String, bmux_plugin_sdk::definition::PluginDefinition>> {
    #[allow(unused_mut)] // Every entry is feature-gated.
    let mut definitions = BTreeMap::new();
    #[cfg(feature = "bundled-plugin-snapshot")]
    if plugin_id == "bmux.snapshot" {
        definitions.insert(
            "bmux.snapshot".into(),
            bmux_snapshot_plugin::client_definition(local_server_preflight),
        );
    }
    #[cfg(feature = "bundled-plugin-performance")]
    if plugin_id == "bmux.performance" {
        definitions.insert(
            "bmux.performance".into(),
            bmux_performance_plugin::client_definition(local_server_preflight),
        );
    }
    // Capture the selected invocation's configuration now. Lifecycle polling may
    // run on another thread; factories must not consult command-state TLS.
    #[cfg(feature = "bundled-plugin-recording")]
    if plugin_id == "bmux.recording" {
        definitions.insert(
            "bmux.recording".to_string(),
            recording_binding::definition(
                recording_binding::configuration(&state.config, &state.paths),
                command_recording(state).map_or_else(
                    || Arc::new(bmux_recording_bridge::SinkCell::default()),
                    |ports| ports.sink(),
                ),
                Arc::new(bmux_plugin::EventBus::new()),
            ),
        );
    }
    // The server's lifecycle instance owns the node's consensus runtime.
    #[cfg(feature = "bundled-plugin-cluster")]
    if plugin_id == "bmux.cluster" {
        definitions.insert(
            "bmux.cluster".to_string(),
            bmux_cluster_plugin::command_scoped_plugin_definition()
                .map_err(|error| bmux_error::err!("cluster command definition invalid: {error}"))?,
        );
    }
    let _ = (plugin_id, state);
    Ok(definitions)
}

fn load_cached_plugin(
    plugin: &bmux_plugin::RegisteredPlugin,
    state: &RuntimeCommandState,
) -> Result<Rc<ProductionPlugin>> {
    let plugin_id = plugin.declaration.id.as_str().to_string();
    LOADED_PLUGIN_CACHE.with(|slot| {
        if let Some(existing) = slot.borrow().get(&plugin_id) {
            return Ok(Rc::clone(existing));
        }

        let definitions = standalone_provider_definitions(&plugin_id, state)?;
        let loaded = load_plugin_with_definitions(
            plugin,
            &plugin_host_metadata(),
            &state.available_capability_providers,
            &state.config,
            &definitions,
            state,
            None,
        )
        .with_context(|| format!("failed loading enabled plugin '{plugin_id}'"))?;
        bind_standalone_ports(state, &loaded)?;
        let loaded = Rc::new(loaded);
        slot.borrow_mut().insert(plugin_id, Rc::clone(&loaded));
        Ok(loaded)
    })
}

pub(super) fn format_plugin_command_run_error(
    plugin_id: &str,
    command_name: &str,
    error: &dyn std::fmt::Display,
) -> String {
    let base = format!("failed running plugin command '{plugin_id}:{command_name}': {error}");
    if base.contains("session policy denied for this operation") {
        format!(
            "{base}\nHint: operation denied by an active policy provider. Verify policy state or run with an authorized principal."
        )
    } else {
        base
    }
}

pub(super) fn format_plugin_not_found_message<S: AsRef<str>>(
    plugin_id: &str,
    available: &[S],
) -> String {
    if available.is_empty() {
        format!("plugin '{plugin_id}' was not found")
    } else {
        let available = available
            .iter()
            .map(std::convert::AsRef::as_ref)
            .collect::<Vec<_>>();
        format!(
            "plugin '{plugin_id}' was not found (available: {})",
            available.join(", ")
        )
    }
}

pub(super) fn format_plugin_not_enabled_message(plugin_id: &str) -> String {
    format!(
        "plugin '{plugin_id}' is not enabled; remove it from plugins.disabled or add it under plugins.enabled to run commands"
    )
}

pub(super) fn unknown_external_command_message(args: &[String]) -> String {
    format!(
        "unknown command '{}'; run 'bmux plugin list' to inspect available plugins",
        args.join(" ")
    )
}

pub(super) fn format_plugin_argument_validation_error(
    command_path: &[String],
    error: &dyn std::fmt::Display,
) -> String {
    let base = format!(
        "failed validating plugin command arguments for '{}': {error}",
        command_path.join(" ")
    );
    if base.contains("missing required") {
        format!("{base}\nHint: run '<command> --help' to inspect required plugin options.")
    } else {
        base
    }
}

/// What `run_external_plugin_command` prints when plugin arguments ask for
/// help or are refused: the exit code, whether it goes to standard error,
/// and the bytes written without and with colour.
#[cfg(test)]
pub(super) fn plugin_argument_output(
    schema: &bmux_plugin_sdk::PluginCommand,
    arguments: &[String],
) -> Option<(u8, bool, String, String)> {
    let error = PluginCommandRegistry::validate_arguments(schema, arguments).err()?;
    let error = error.downcast_ref::<bmux_cli_args::Error>()?;
    Some((
        error.exit_code(),
        error.use_stderr(),
        error.to_string(),
        error.styled().to_owned(),
    ))
}

pub(super) async fn run_external_plugin_command(args: &[String]) -> Result<u8> {
    let total_started = Instant::now();
    let config_started = Instant::now();
    let config = BmuxConfig::load()?;
    let paths = ConfigPaths::default();
    let config_us = config_started.elapsed().as_micros();
    let scan_started = Instant::now();
    let registry = scan_available_plugins(&config, &paths)?;
    let scan_us = scan_started.elapsed().as_micros();
    let registry_started = Instant::now();
    let mut command_config = config.clone();
    command_config.plugins.enabled = effective_enabled_plugins(&config, &registry);
    let command_registry = PluginCommandRegistry::build(&command_config, &registry)
        .context("failed building plugin CLI command registry")?;
    let registry_us = registry_started.elapsed().as_micros();
    let resolve_started = Instant::now();
    let resolved = command_registry
        .resolve(args)
        .with_context(|| unknown_external_command_message(args))?;
    let validated_arguments =
        match PluginCommandRegistry::validate_arguments(&resolved.schema, &resolved.arguments) {
            Ok(arguments) => arguments,
            Err(error) => {
                if let Some(error) = error.downcast_ref::<bmux_cli_args::Error>() {
                    error.print()?;
                    return Ok(if error.use_stderr() { 2 } else { 0 });
                }
                return Err(bmux_error::Error::msg(
                    format_plugin_argument_validation_error(args, &error),
                ));
            }
        };
    let resolve_us = resolve_started.elapsed().as_micros();
    let dispatch_started = Instant::now();
    let status = run_plugin_command(
        &resolved.plugin_id,
        &resolved.command_name,
        &validated_arguments,
    )
    .await?;
    emit_external_plugin_phase_timing(
        args,
        config_us,
        scan_us,
        registry_us,
        resolve_us,
        dispatch_started.elapsed().as_micros(),
        total_started.elapsed().as_micros(),
    );
    Ok(status)
}

fn emit_external_plugin_phase_timing(
    args: &[String],
    config_us: u128,
    scan_us: u128,
    registry_us: u128,
    resolve_us: u128,
    dispatch_us: u128,
    total_us: u128,
) {
    let payload = PhasePayload::new("plugin.external_command")
        .field("command_path", args)
        .field("config_us", config_us)
        .field("scan_us", scan_us)
        .field("registry_us", registry_us)
        .field("resolve_us", resolve_us)
        .field("dispatch_us", dispatch_us)
        .field("total_us", total_us)
        .finish();
    emit_phase_timing(PhaseChannel::Plugin, &payload);
}
#[cfg(test)]
mod tests {
    fn command_state(root: &str) -> RuntimeCommandState {
        let root = std::path::Path::new(root);
        RuntimeCommandState {
            connection_target: None,
            runtime_owner: None,
            resolved: Arc::new(super::ResolvedCommandState {
                config: BmuxConfig::default(),
                paths: ConfigPaths::new(
                    root.join("config"),
                    root.join("runtime"),
                    root.join("data"),
                    root.join("state"),
                ),
                registry: Arc::new(PluginRegistry::new()),
                enabled_plugins: Vec::new(),
                available_capability_providers: BTreeMap::new(),
                available_capability_names: Vec::new(),
                available_services: Vec::new(),
                plugin_search_roots: Vec::new(),
                registered_plugin_infos: Vec::new(),
            }),
        }
    }

    #[test]
    fn a_loaded_plugin_costs_no_definition_of_another() {
        let state = command_state("/nonexistent");
        let made = |plugin_id: &str| {
            super::standalone_provider_definitions(plugin_id, &state)
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>()
        };
        assert_eq!(made("bmux.theme"), Vec::<String>::new());
        #[cfg(feature = "bundled-plugin-cluster")]
        assert_eq!(made("bmux.cluster"), ["bmux.cluster"]);
        #[cfg(feature = "bundled-plugin-recording")]
        assert_eq!(made("bmux.recording"), ["bmux.recording"]);
        #[cfg(feature = "bundled-plugin-performance")]
        assert_eq!(made("bmux.performance"), ["bmux.performance"]);
        #[cfg(feature = "bundled-plugin-snapshot")]
        assert_eq!(made("bmux.snapshot"), ["bmux.snapshot"]);
    }

    #[test]
    fn selected_command_snapshot_is_available_before_binding_and_restored_after_nesting() {
        switchy_thread::thread::spawn(|| {
            let state = command_state("/selected");
            assert!(selected_command_state().is_err());
            {
                let _outer = SelectedCommandStateGuard::enter(&state);
                assert_eq!(
                    selected_command_state().unwrap().paths.runtime_dir,
                    state.paths.runtime_dir
                );
                let mut nested = command_state("/selected");
                Arc::get_mut(&mut nested.resolved)
                    .expect("built for this test")
                    .paths
                    .runtime_dir = "/nested/runtime".into();
                {
                    let _inner = SelectedCommandStateGuard::enter(&nested);
                    assert_eq!(
                        selected_command_state().unwrap().paths.runtime_dir,
                        nested.paths.runtime_dir
                    );
                    let _executor =
                        super::super::plugin_kernel::scoped_cli_executor("test.plugin").unwrap();
                }
                assert_eq!(
                    selected_command_state().unwrap().paths.runtime_dir,
                    state.paths.runtime_dir
                );
            }
            assert!(selected_command_state().is_err());
        })
        .join()
        .unwrap();
    }

    #[cfg(feature = "bundled-plugin-recording")]
    #[test]
    fn packaged_definition_preserves_declared_component_roles() {
        let definition = bmux_recording_plugin::plugin_definition();
        definition
            .validate()
            .expect("bundled embedded metadata must validate");
        assert_eq!(
            definition.metadata.roles,
            vec![
                bmux_plugin_sdk::definition::ComponentRole::Backend,
                bmux_plugin_sdk::definition::ComponentRole::Frontend,
            ]
        );
    }

    #[test]
    fn native_bootstrap_pins_explicit_paths_in_worker_local_actions() {
        let root = temp_dir();
        let paths = bmux_config::ConfigPaths::new(
            root.join("config"),
            root.join("runtime"),
            root.join("data"),
            root.join("state"),
        );
        let mut config = bmux_config::BmuxConfig::default();
        config.plugins.search_paths.clear();
        switchy_thread::thread::spawn(move || {
            // The embedding host hands over the owner of its attachments'
            // runtime.
            let driver = crate::runtime_owner::RuntimeDriver::new(
                switchy_async::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .unwrap(),
            )
            .unwrap();
            let owner = driver.owner();
            initialize_native_runtime_state(config, paths.clone(), &owner)
                .expect("native explicit bootstrap");
            assert!(
                runtime_command_state()
                    .expect("pinned action state")
                    .runtime_owner
                    .is_some(),
                "native attachments can run the plugin instances they keep"
            );
            let state = runtime_command_state().expect("pinned action state");
            assert_eq!(state.paths.config_dir, paths.config_dir);
            assert_eq!(state.paths.runtime_dir, paths.runtime_dir);
            assert_eq!(state.paths.data_dir, paths.data_dir);
            assert_eq!(state.paths.state_dir, paths.state_dir);
            assert_eq!(
                state.config.plugins.search_paths,
                [] as [std::path::PathBuf; 0]
            );
            let callback_paths = paths;
            switchy_async::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    dispatch_plugin_callback(Arc::new(current_command_state()), move || {
                        let callback_state = runtime_command_state()?;
                        assert_eq!(callback_state.paths.config_dir, callback_paths.config_dir);
                        assert_eq!(callback_state.paths.runtime_dir, callback_paths.runtime_dir);
                        // Every plugin that receives an event takes the state along.
                        assert!(Arc::ptr_eq(&callback_state.resolved, &state.resolved));
                        Ok(())
                    })
                    .await
                    .expect("callback joined")
                    .expect("callback preserved selected roots");
                });
            drop(owner);
            driver.shutdown().expect("runtime shut down");
        })
        .join()
        .expect("worker finished");
        std::fs::remove_dir_all(root).expect("remove owned test directory");
    }

    #[switchy_async::test(flavor = "current_thread")]
    async fn blocking_plugin_callback_does_not_stall_sibling_service_progress() {
        let (request_tx, request_rx) = switchy_async::sync::oneshot::channel();
        let (response_tx, response_rx) = switchy_thread::sync::mpsc::channel();
        let callback = super::dispatch_plugin_callback(Arc::default(), move || {
            request_tx.send(()).expect("request sibling service");
            response_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .map_err(bmux_error::Error::from)?;
            Ok(())
        });
        let service = async move {
            request_rx.await.expect("callback requested service");
            response_tx.send(()).expect("reply to plugin callback");
        };
        let (dispatch, ()) = switchy_async::join!(callback, service);
        dispatch
            .expect("blocking task joined")
            .expect("service progressed while callback waited");
    }

    fn temp_dir() -> std::path::PathBuf {
        bmux_test_tmp::scratch_dir("bmux-cli-plugin-test")
    }

    #[allow(clippy::wildcard_imports)]
    use super::*;
    use crate::runtime::attach::runtime::{
        plugin_fallback_new_context_id, plugin_fallback_retarget_context_id,
    };
    use crate::runtime::built_in_commands::BuiltInHandlerId;
    use crate::runtime::cli_parse::{ParsedRuntimeCli, parse_runtime_cli_with_registry};
    use crate::runtime::dispatch::built_in_handler_for_command;
    use bmux_plugin_sdk::host_points::extension_points::connections_v1 as connections_point;

    use crate::runtime::terminal_doctor::{filter_trace_events, merged_runtime_keybindings};
    use crate::runtime::terminal_protocol::{ProtocolDirection, ProtocolTraceEvent};
    use bmux_cli_schema::{Command, TraceFamily};
    use bmux_config::{BmuxConfig, ConfigPaths};
    use bmux_plugin::{PluginManifest, PluginRegistry};
    use std::ffi::OsString;
    use std::fs;
    use switchy_uuid::Uuid;

    /// Every thread that scans the bundled plugins may be the first.
    #[cfg(feature = "bundled-plugin-clients")]
    #[test]
    fn threads_registering_the_same_bundled_definition_agree() {
        for round in 0..50 {
            let mut definition = bmux_clients_plugin::plugin_definition();
            let id = format!("test.registered-together-{round}");
            definition.metadata.plugin_id.clone_from(&id);
            let start = std::sync::Barrier::new(4);
            switchy_thread::thread::scope(|scope| {
                for _ in 0..4 {
                    let definition = definition.clone();
                    scope.spawn(|| {
                        start.wait();
                        super::register_bundled_definition(&id, definition).unwrap();
                    });
                }
            });
        }
    }

    #[cfg(feature = "cluster-attach")]
    #[test]
    fn an_installed_cluster_plugin_makes_cluster_targets_attachable() {
        let dir = temp_dir();
        fs::write(dir.join("cluster.dylib"), []).unwrap();
        let mut registry = PluginRegistry::new();
        registry
            .register_manifest_from_root(
                &dir,
                &dir.join("plugin.toml"),
                plugin_manifest("bmux.cluster", "cluster.dylib"),
            )
            .unwrap();
        let paths = bmux_config::ConfigPaths::new(
            dir.join("config"),
            dir.join("runtime"),
            dir.join("data"),
            dir.join("state"),
        );
        let mut config = BmuxConfig::default();
        config.plugins.enabled.push("bmux.cluster".to_string());
        super::install_enabled_client_adapters(&config, &registry, &paths);
        assert!(
            crate::runtime::attach::provider::host_registry()
                .resolve(&bmux_client::AttachTarget::parse("cluster://prod/main"))
                .is_ok()
        );
    }

    #[cfg(not(feature = "cluster-attach"))]
    #[test]
    fn no_cluster_build_keeps_baseline_plugins_without_cluster_registration() {
        crate::runtime::attach::provider::install();
        assert!(matches!(
            crate::runtime::attach::provider::host_registry()
                .resolve(&bmux_client::AttachTarget::parse("cluster://prod/main")),
            Err(bmux_client::AttachProviderResolutionError::NoProvider { .. })
        ));
    }

    #[test]
    fn workspace_plugin_discovery_is_debug_only() {
        assert_eq!(
            workspace_bundled_plugin_root().is_some(),
            cfg!(debug_assertions)
        );
    }

    fn plugin_manifest(id: &str, entry: &str) -> PluginManifest {
        plugin_manifest_with_commands(id, entry, "")
    }

    fn plugin_manifest_with_commands(id: &str, entry: &str, commands: &str) -> PluginManifest {
        let manifest = format!(
            "id = \"{id}\"\nname = \"{id}\"\nversion = \"0.1.0\"\nentry = \"{entry}\"\n{commands}\n"
        );
        PluginManifest::from_toml_str(&manifest).expect("manifest should parse")
    }

    #[test]
    fn source_configuration_round_trips_and_rejects_unknown_policy() {
        let config: BmuxConfig = bmux_toml::from_str(
            "[plugins.sources.'example.plugin']\nsource='dynamic'\nmanifest='plugins/example/plugin.toml'\n",
        ).unwrap();
        assert_eq!(
            config.plugins.sources.get("example.plugin"),
            Some(&PluginSourceConfig::Dynamic {
                manifest: PathBuf::from("plugins/example/plugin.toml"),
            })
        );
        let encoded = bmux_toml::to_string(&config).unwrap();
        let decoded: BmuxConfig = bmux_toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.plugins.sources, config.plugins.sources);
        assert!(
            bmux_toml::from_str::<BmuxConfig>(
                "[plugins.sources.'example.plugin']\nsource='automatic_fallback'\n"
            )
            .is_err()
        );
        assert!(
            bmux_toml::from_str::<BmuxConfig>(
                "[plugins.sources.'example.plugin']\nsource='bundled'\nmanifest='ignored.toml'\n"
            )
            .is_err()
        );
    }

    #[test]
    fn dynamic_selection_suppresses_compiled_bundled_registration() {
        let mut bundled = PluginRegistry::new();
        register_static_bundled_plugins(&mut bundled);
        let sources = bundled
            .iter()
            .map(|plugin| {
                (
                    plugin.declaration.id.as_str().to_string(),
                    PluginSourceConfig::Dynamic {
                        manifest: PathBuf::from("selected.toml"),
                    },
                )
            })
            .collect();
        let mut selected = PluginRegistry::new();
        register_selected_bundled_plugins(&mut selected, &sources).unwrap();
        assert_eq!(selected.iter().count(), 0);
    }

    #[test]
    fn explicit_dynamic_source_requires_matching_logical_identity() {
        let dir = temp_dir();
        let manifest = dir.join("plugin.toml");
        fs::write(
            &manifest,
            "id='actual.plugin'\nname='Actual'\nversion='0.1.0'\nentry='native.dylib'\n",
        )
        .unwrap();
        let mut config = BmuxConfig::default();
        config.plugins.sources.insert(
            "expected.plugin".into(),
            PluginSourceConfig::Dynamic { manifest },
        );
        let mut registry = PluginRegistry::new();
        let error = register_selected_dynamic_plugins(&mut registry, &config).unwrap_err();
        assert!(format!("{error:#}").contains("expected 'expected.plugin'"));
        assert_eq!(registry.iter().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_dynamic_source_never_falls_back_when_entry_is_missing() {
        let dir = temp_dir();
        let manifest = dir.join("plugin.toml");
        fs::write(
            &manifest,
            "id='example.plugin'\nname='Example'\nversion='0.1.0'\nentry='missing.dylib'\n",
        )
        .unwrap();
        let mut config = BmuxConfig::default();
        config.plugins.sources.insert(
            "example.plugin".into(),
            PluginSourceConfig::Dynamic { manifest },
        );
        let error =
            register_selected_dynamic_plugins(&mut PluginRegistry::new(), &config).unwrap_err();
        assert!(error.to_string().contains("entry is not a file"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_dynamic_source_preserves_defaults_and_disable_precedence() {
        let dir = temp_dir();
        let manifest = dir.join("plugin.toml");
        fs::write(&manifest, "id='example.plugin'\nname='Example'\nversion='0.1.0'\nentry='native.dylib'\nenabled_by_default=true\n").unwrap();
        // Registration only: this is not a loadable native artifact fixture.
        fs::write(dir.join("native.dylib"), []).unwrap();
        let mut config = BmuxConfig::default();
        config.plugins.sources.insert(
            "example.plugin".into(),
            PluginSourceConfig::Dynamic { manifest },
        );
        let mut registry = PluginRegistry::new();
        register_selected_dynamic_plugins(&mut registry, &config).unwrap();
        let selected = registry.get("example.plugin").unwrap();
        assert!(!selected.bundled_static);
        assert_eq!(selected.search_root, fs::canonicalize(&dir).unwrap());
        assert_eq!(
            effective_enabled_plugins(&config, &registry),
            vec!["example.plugin"]
        );
        config.plugins.disabled.push("example.plugin".into());
        assert_eq!(
            effective_enabled_plugins(&config, &registry),
            Vec::<String>::new()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_bundled_source_rejects_unavailable_implementation() {
        let mut config = BmuxConfig::default();
        config
            .plugins
            .sources
            .insert("not.compiled".into(), PluginSourceConfig::Bundled);
        let error =
            register_selected_dynamic_plugins(&mut PluginRegistry::new(), &config).unwrap_err();
        assert!(format!("{error:#}").contains("no candidates for 'not.compiled'"));
    }

    #[test]
    fn empty_source_selection_keeps_no_plugin_registry_empty() {
        let mut registry = PluginRegistry::new();
        let config = BmuxConfig::default();
        register_selected_dynamic_plugins(&mut registry, &config).unwrap();
        assert_eq!(registry.iter().count(), 0);
        assert_eq!(
            effective_enabled_plugins(&config, &registry),
            Vec::<String>::new()
        );
    }

    #[test]
    fn validate_enabled_plugins_accepts_registered_plugin() {
        let dir = temp_dir();
        let plugin_dir = dir.join("example");
        fs::create_dir_all(&plugin_dir).expect("plugin dir should exist");
        fs::write(plugin_dir.join("example.dylib"), []).expect("entry should be written");

        let mut registry = PluginRegistry::new();
        registry
            .register_manifest(
                &plugin_dir.join("plugin.toml"),
                plugin_manifest("example.plugin", "example.dylib"),
            )
            .expect("plugin should register");

        let mut config = BmuxConfig::default();
        config.plugins.enabled.push("example.plugin".to_string());

        assert!(validate_enabled_plugins(&config, &registry).is_ok());
    }

    #[test]
    fn validate_enabled_plugins_rejects_when_required_namespace_is_unowned() {
        let dir = temp_dir();
        let plugin_dir = dir.join("plugin-cli");
        fs::create_dir_all(&plugin_dir).expect("plugin dir should exist");
        fs::write(plugin_dir.join("plugin-cli.dylib"), []).expect("entry should be written");

        let mut registry = PluginRegistry::new();
        registry
            .register_manifest(
                &plugin_dir.join("plugin.toml"),
                plugin_manifest_with_commands(
                    "bmux.plugin_cli",
                    "plugin-cli.dylib",
                    "owns_namespaces=['plugin']\n[[commands]]\nname='list'\npath=['plugin','list']\nsummary='list'\nexecution='provider_exec'\nexpose_in_cli=true\n",
                ),
            )
            .expect("plugin should register");

        let mut config = BmuxConfig::default();
        config.plugins.disabled.push("bmux.plugin_cli".to_string());
        config
            .plugins
            .routing
            .required_namespaces
            .push(bmux_config::RequiredNamespaceClaim {
                namespace: "plugin".to_string(),
                owner: None,
            });

        let error = validate_enabled_plugins(&config, &registry)
            .expect_err("required namespace claim should fail when unowned");
        assert!(
            error
                .to_string()
                .contains("required namespace claim 'plugin' is not owned")
        );
    }

    #[test]
    fn validate_enabled_plugins_rejects_when_required_namespace_owner_mismatches() {
        let dir = temp_dir();
        let plugin_dir = dir.join("plugin-cli");
        fs::create_dir_all(&plugin_dir).expect("plugin dir should exist");
        fs::write(plugin_dir.join("plugin-cli.dylib"), []).expect("entry should be written");

        let mut registry = PluginRegistry::new();
        registry
            .register_manifest(
                &plugin_dir.join("plugin.toml"),
                plugin_manifest_with_commands(
                    "bmux.plugin_cli",
                    "plugin-cli.dylib",
                    "owns_namespaces=['plugin']\n[[commands]]\nname='list'\npath=['plugin','list']\nsummary='list'\nexecution='provider_exec'\nexpose_in_cli=true\n",
                ),
            )
            .expect("plugin should register");

        let mut config = BmuxConfig::default();
        config
            .plugins
            .routing
            .required_namespaces
            .push(bmux_config::RequiredNamespaceClaim {
                namespace: "plugin".to_string(),
                owner: Some("third.party".to_string()),
            });

        let error = validate_enabled_plugins(&config, &registry)
            .expect_err("owner mismatch should fail startup validation");
        assert!(
            error
                .to_string()
                .contains("required namespace claim 'plugin'")
        );
    }

    #[test]
    fn bundled_opt_in_plugin_requires_explicit_enablement() {
        let mut registry = PluginRegistry::new();
        registry
            .register_bundled_manifest(
                r#"
id = "test.opt_in"
name = "Opt In"
version = "0.1.0"
enabled_by_default = false
"#,
            )
            .expect("opt-in bundled plugin should register");

        let mut config = BmuxConfig::default();
        assert!(
            !effective_enabled_plugins(&config, &registry).contains(&"test.opt_in".to_string())
        );

        config.plugins.enabled.push("test.opt_in".to_string());
        assert!(effective_enabled_plugins(&config, &registry).contains(&"test.opt_in".to_string()));
    }

    /// Every event costs a job for each plugin that receives it, so what an
    /// opened or closed session costs must not grow with the number of plugins.
    #[cfg(feature = "bundled-plugins")]
    #[test]
    fn events_go_only_to_the_bundled_plugins_that_handle_them() {
        let mut registry = PluginRegistry::new();
        register_static_bundled_plugins(&mut registry);
        let receivers: Vec<_> = registry
            .iter()
            .map(|plugin| plugin.declaration.id.as_str())
            .filter(|id| {
                let manifest = super::registered_bundled_manifest(id).unwrap().unwrap();
                let manifest: bmux_toml::Table = bmux_toml::from_str(&manifest).unwrap();
                manifest.get("ignores_events") != Some(&bmux_toml::Value::Boolean(true))
            })
            .collect();
        assert_eq!(receivers, ["bmux.pane_runtime"]);
    }

    #[test]
    fn presentation_defaults_enable_tab_bar_and_sidebar() {
        let mut registry = PluginRegistry::new();
        register_static_bundled_plugins(&mut registry);

        // The sidebar is loaded by default but starts hidden (its own
        // `visible` setting), so the tab bar stays the visible default.
        let enabled = effective_enabled_plugins(&BmuxConfig::default(), &registry);
        assert!(enabled.iter().any(|plugin| plugin == "bmux.tab_bar"));
        assert!(enabled.iter().any(|plugin| plugin == "bmux.sidebar"));
    }

    #[test]
    fn presentation_plugins_support_all_enablement_combinations() {
        let mut registry = PluginRegistry::new();
        register_static_bundled_plugins(&mut registry);
        let combinations = [(true, true), (true, false), (false, true), (false, false)];
        for (tab_bar, sidebar) in combinations {
            let mut config = BmuxConfig::default();
            if tab_bar {
                config.plugins.enabled.push("bmux.tab_bar".to_string());
            } else {
                config.plugins.disabled.push("bmux.tab_bar".to_string());
            }
            if sidebar {
                config.plugins.enabled.push("bmux.sidebar".to_string());
            } else {
                config.plugins.disabled.push("bmux.sidebar".to_string());
            }
            let enabled = effective_enabled_plugins(&config, &registry);
            assert_eq!(
                enabled.iter().any(|plugin| plugin == "bmux.tab_bar"),
                tab_bar
            );
            assert_eq!(
                enabled.iter().any(|plugin| plugin == "bmux.sidebar"),
                sidebar
            );
        }
    }

    #[test]
    fn effective_enabled_plugins_includes_bundled_plugins_by_default() {
        let Some(bundled_root) = bundled_plugin_root() else {
            return;
        };
        let dir = temp_dir();
        fs::write(dir.join("windows.dylib"), []).expect("entry should be written");
        let mut registry = PluginRegistry::new();
        registry
            .register_manifest_from_root(
                &bundled_root,
                &dir.join("plugin.toml"),
                plugin_manifest("bmux.tabs", "windows.dylib"),
            )
            .expect("bundled plugin should register");

        let config = BmuxConfig::default();
        let enabled = effective_enabled_plugins(&config, &registry);
        assert!(enabled.iter().any(|plugin_id| plugin_id == "bmux.tabs"));
    }

    #[cfg(feature = "bundled-plugin-windows")]
    #[test]
    fn windows_manifest_marks_navigation_commands_repeat_safe() {
        let mut registry = PluginRegistry::new();
        registry
            .register_bundled_manifest(bmux_tabs_plugin::declaration::PLUGIN_MANIFEST)
            .expect("windows manifest should register");

        assert!(registry.command_accepts_repeat("bmux.tabs", "focus-pane-in-direction"));
        assert!(registry.command_accepts_repeat("bmux.tabs", "resize-pane"));
        assert!(registry.command_accepts_repeat("bmux.tabs", "next-tab"));
        assert!(registry.command_accepts_repeat("bmux.tabs", "prev-tab"));
        assert!(!registry.command_accepts_repeat("bmux.tabs", "close-active-pane"));
    }

    #[test]
    fn backend_deployment_retains_frontend_inventory_but_does_not_activate_it() {
        let mut registry = PluginRegistry::new();
        registry.register_bundled_manifest(
            "id='example.frontend'\nname='Frontend'\nversion='1.0.0'\ncomponent_roles=['frontend']\n",
        ).unwrap();
        let mut config = BmuxConfig::default();
        assert_eq!(
            backend_enabled_plugins(&config, &registry).unwrap(),
            Vec::<String>::new()
        );
        assert!(registry.get("example.frontend").is_some());
        // Selecting the frontend's implementation is not a server request.
        config.plugins.sources.insert(
            "example.frontend".into(),
            bmux_config::PluginSourceConfig::Dynamic {
                manifest: "frontend/plugin.toml".into(),
            },
        );
        assert_eq!(
            backend_enabled_plugins(&config, &registry).unwrap(),
            Vec::<String>::new()
        );
        config.plugins.enabled.push("example.frontend".into());
        assert!(
            backend_enabled_plugins(&config, &registry)
                .unwrap_err()
                .to_string()
                .contains("does not export Backend")
        );
    }

    #[test]
    fn deployed_frontend_role_is_selected_without_backend_retry() {
        use bmux_plugin_sdk::definition::ComponentRole;
        let manifest = PluginManifest::from_toml_str(
            "id='example.frontend'\nname='Frontend'\nversion='1.0.0'\ncomponent_roles=['frontend']\n",
        ).unwrap();
        assert_eq!(
            deployed_component_role(&manifest).unwrap(),
            ComponentRole::Frontend
        );
        let mut inventory = bmux_plugin::PluginCandidateInventory::new();
        inventory.add_bundled_manifest(
            "id='example.frontend'\nname='Frontend'\nversion='1.0.0'\ncomponent_roles=['frontend']\n"
        ).unwrap();
        assert_eq!(
            inventory_component_role(
                &inventory,
                "example.frontend",
                &bmux_plugin::PluginCandidatePreference::Bundled
            )
            .unwrap(),
            ComponentRole::Frontend
        );
    }

    fn dispatch_probe_definition(
        plugin_id: &str,
        manifest: &str,
    ) -> (
        bmux_plugin_sdk::definition::PluginDefinition,
        Arc<switchy_thread::sync::atomic::AtomicUsize>,
    ) {
        use bmux_plugin_sdk::definition::{
            CommandOutcome, ComponentRole, PluginCallContext, PluginDefinition, PluginFuture,
            PluginInstance, PluginMetadata,
        };
        use switchy_thread::sync::atomic::{AtomicUsize, Ordering};

        struct DispatchProbe(
            Arc<AtomicUsize>,
            bmux_plugin_sdk::definition::LoadedInstanceId,
        );
        impl PluginInstance for DispatchProbe {
            fn command(
                &self,
                call: PluginCallContext,
                context: NativeCommandContext,
            ) -> PluginFuture<'_, CommandOutcome> {
                let probe = |port: &bmux_plugin_sdk::definition::PluginHostServices| {
                    port.invoke(bmux_plugin_sdk::HostServiceRequest::new(
                        "example.undeclared",
                        bmux_plugin_sdk::ServiceKind::Query,
                        "example.undeclared/v1",
                        "probe",
                        &[],
                    ))
                    .unwrap_err()
                    .to_string()
                };
                let execution = call
                    .callback_execution
                    .clone()
                    .expect("selected command must carry callback authority");
                let ports = [call.host_services, context.host_service_port]
                    .map(|port| port.expect("selected command must have owned host services"));
                // Command bodies hold their callback entry; a call made
                // outside it reaches no dispatch at all, never an ambient
                // fallback.
                for port in &ports {
                    let error = probe(port);
                    assert!(error.contains("no live author entry"), "{error}");
                }
                let entry = execution
                    .enter_adapter_entry(self.1)
                    .expect("selected command should enter its callback authority");
                // Both surfaces must carry the selected command's owned port,
                // not an unbound loader port or ambient host-service fallback.
                for port in &ports {
                    let error = probe(port);
                    assert!(error.contains("not declared by caller"), "{error}");
                }
                drop(entry);
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    CommandOutcome {
                        exit_code: 23,
                        error: None,
                        metadata: std::collections::BTreeMap::new(),
                    }
                })
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let factory_calls = Arc::clone(&calls);
        let definition = PluginDefinition::new(
            PluginMetadata {
                plugin_id: plugin_id.to_owned(),
                version: "1.0.0".into(),
                roles: vec![ComponentRole::Backend],
                required_capabilities: Vec::new(),
                contracts: Vec::new(),
                manifest_toml: Some(manifest.to_owned()),
            },
            move |scope: bmux_plugin_sdk::definition::PluginCreateContext| {
                Ok(
                    Arc::new(DispatchProbe(Arc::clone(&factory_calls), scope.instance))
                        as Arc<dyn PluginInstance>,
                )
            },
        );
        (definition, calls)
    }

    /// A build with one plugin's feature starts only if that feature also brings the plugins
    /// this one cannot start without. CI tests every feature alone, and test builds hide some
    /// that are missing, because a dev-dependency brings them.
    #[cfg(feature = "bundled-plugins")]
    #[test]
    fn plugin_features_bring_the_plugins_they_need() {
        use std::collections::BTreeSet;

        fn add<'a>(table: &'a bmux_toml::Table, feature: &'a str, into: &mut BTreeSet<&'a str>) {
            if into.insert(feature)
                && let Some(names) = table.get(feature).and_then(bmux_toml::Value::as_array)
            {
                for name in names {
                    add(table, name.as_str().expect("a feature's name"), into);
                }
            }
        }
        let manifest: bmux_toml::Value =
            bmux_toml::from_str(include_str!("../../Cargo.toml")).expect("this crate's manifest");
        let table = manifest
            .get("features")
            .and_then(bmux_toml::Value::as_table)
            .expect("its features");
        let mut registry = PluginRegistry::new();
        register_static_bundled_plugins(&mut registry);
        // Others, such as the JavaScript plugin, are compiled in only when asked for.
        let mut default = BTreeSet::new();
        add(table, "bundled-plugins", &mut default);
        let mut missing = Vec::new();
        for (plugin, feature) in BUNDLED_PLUGIN_FEATURES {
            let mut brought = BTreeSet::new();
            add(table, feature, &mut brought);
            let Some(bundled) = registry.get(plugin) else {
                assert!(!default.contains(feature), "{plugin} is not registered");
                continue;
            };
            let dependencies = &bundled.declaration.dependencies;
            for needed in dependencies.iter().filter(|needed| needed.required) {
                let needed = needed.plugin_id.as_str();
                let needed_feature = BUNDLED_PLUGIN_FEATURES
                    .iter()
                    .find(|(plugin, _)| *plugin == needed)
                    .map(|(_, feature)| *feature);
                if needed_feature.is_none_or(|needed| !brought.contains(needed)) {
                    missing.push(format!("{feature} lacks {needed} ({needed_feature:?})"));
                }
            }
        }
        assert!(missing.is_empty(), "{missing:#?}");
    }

    /// A service invoked in this process reaches its plugin: the instance is
    /// activated for it (a bare loaded instance refuses every invocation).
    /// Installing a plugin installs the ones it names, not whoever provides its
    /// capabilities, so it names every one that bmux may come without.
    #[cfg(feature = "bundled-plugins")]
    #[test]
    fn plugins_name_the_installable_ones_whose_capabilities_they_require() {
        // Of the `everyday-plugins` feature.
        const ALWAYS_THERE: [&str; 10] = [
            "bmux.clients",
            "bmux.contexts",
            "bmux.marketplace",
            "bmux.pane_runtime",
            "bmux.plugin_cli",
            "bmux.sessions",
            "bmux.shaders",
            "bmux.tab_bar",
            "bmux.tabs",
            "bmux.workspaces",
        ];
        let mut registry = PluginRegistry::new();
        register_static_bundled_plugins(&mut registry);
        assert!(registry.get("bmux.connections").is_some());
        let mut unnamed = Vec::new();
        for plugin in registry.iter() {
            for capability in &plugin.declaration.required_capabilities {
                for provider in registry.iter().filter(|provider| {
                    let id = provider.declaration.id.as_str();
                    provider
                        .declaration
                        .provided_capabilities
                        .contains(capability)
                        && !ALWAYS_THERE.contains(&id)
                        && id != plugin.declaration.id.as_str()
                }) {
                    let provider = &provider.declaration.id;
                    if !plugin
                        .declaration
                        .dependencies
                        .iter()
                        .any(|dependency| dependency.required && &dependency.plugin_id == provider)
                    {
                        unnamed.push(format!(
                            "{} requires {}, which {} provides",
                            plugin.declaration.id.as_str(),
                            capability.as_str(),
                            provider.as_str()
                        ));
                    }
                }
            }
        }
        assert!(unnamed.is_empty(), "{unnamed:#?}");
    }

    #[cfg(feature = "bundled-plugin-clipboard")]
    #[test]
    fn local_plugin_services_run_inside_an_activation() {
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let driver = crate::runtime_owner::RuntimeDriver::new(runtime).unwrap();
        let owner = driver.owner();
        let mut registry = PluginRegistry::new();
        register_static_bundled_plugins(&mut registry);
        let root = temp_dir();
        let paths = ConfigPaths::new(
            root.join("config"),
            root.join("runtime"),
            root.join("data"),
            root.join("state"),
        );
        let state = build_runtime_command_state(
            BmuxConfig::default(),
            paths,
            Arc::new(registry),
            Some(&owner),
        )
        .expect("isolated selected command runtime should resolve");
        let service = state
            .available_services
            .iter()
            .find(|service| service.interface_id == "clipboard-write/v1")
            .cloned()
            .expect("the clipboard plugin provides clipboard-write/v1");
        let response = owner.handle().block_on(async move {
            switchy_async::task::spawn_blocking(move || {
                let _selected = SelectedCommandStateGuard::enter(&state);
                with_activated_local_plugin("bmux.clipboard", |loaded| {
                    Ok(
                        loaded.invoke_service_sync(&bmux_plugin_sdk::NativeServiceContext {
                            host_service_port: None,
                            plugin_id: "bmux.clipboard".to_string(),
                            request: bmux_plugin_sdk::ServiceRequest {
                                caller_plugin_id: "bmux.core".to_string(),
                                service,
                                // Unknown, so nothing touches the real clipboard.
                                operation: "no_such_operation".to_string(),
                                payload: Vec::new(),
                            },
                            required_capabilities: [].into(),
                            provided_capabilities: [].into(),
                            services: [].into(),
                            available_capabilities: [].into(),
                            enabled_plugins: [].into(),
                            plugin_search_roots: [].into(),
                            host: plugin_host_metadata(),
                            connection: bmux_plugin_sdk::HostConnectionInfo {
                                config_dir: String::new(),
                                config_dir_candidates: Vec::new(),
                                runtime_dir: String::new(),
                                data_dir: String::new(),
                                state_dir: String::new(),
                            },
                            settings: None,
                            plugin_settings_map: BTreeMap::new().into(),
                            caller_client_id: None,
                            cancellation: bmux_plugin_sdk::CancellationToken::default(),
                            host_kernel_bridge: None,
                        })?,
                    )
                })
            })
            .await
            .unwrap()
        });
        // The plugin itself answered: it does not know the operation.
        let error = response
            .expect("an activated instance accepts the invocation")
            .error
            .expect("an unknown operation is refused by the plugin");
        assert!(!error.message.contains("activation"), "{error:?}");
    }

    #[test]
    fn static_bundled_load_uses_selected_definition_and_dispatches_command() {
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let driver = crate::runtime_owner::RuntimeDriver::new(runtime).unwrap();
        let owner = driver.owner();
        owner.handle().block_on(async {
        use std::sync::atomic::Ordering;
        let plugin_id = format!("example.selected-{}", Uuid::new_v4());
        let manifest = format!(
            "id='{plugin_id}'\nname='Dispatch probe'\nversion='1.0.0'\ncomponent_roles=['backend']\n"
        );
        let (definition, calls) = dispatch_probe_definition(&plugin_id, &manifest);
        let embedded = register_bundled_definition(&plugin_id, definition)
            .expect("selected definition should register");
        assert!(
            bmux_plugin::NativePluginLoader::registered_definition(&plugin_id)
                .expect("definition lookup should succeed")
                .is_some()
        );
        let mut registry = PluginRegistry::new();
        registry
            .register_bundled_manifest(&embedded)
            .expect("manifest should register");
        let plugin = registry
            .get(&plugin_id)
            .expect("probe should be registered");
        assert!(plugin.bundled_static);
        let config = BmuxConfig::default();
        let root = temp_dir();
        let paths = ConfigPaths::new(
            root.join("config"),
            root.join("runtime"),
            root.join("data"),
            root.join("state"),
        );
        // The owner is carried explicitly in the state, not entered as context.
        let command_state = build_runtime_command_state(
            config.clone(),
            paths.clone(),
            Arc::new(registry.clone()),
            Some(&owner),
        )
        .expect("isolated selected command runtime should resolve");
        let _selected_runtime = SelectedCommandStateGuard::enter(&command_state);
        let loaded = load_plugin(plugin, &plugin_host_metadata(), &BTreeMap::new(), &config)
            .expect("selected bundled definition should load");
        assert_eq!(loaded.declaration.id.as_str(), plugin_id);
        let context = plugin_command_context(
            &config,
            &paths,
            &plugin.declaration,
            "probe",
            &[],
            Vec::new(),
            Vec::new(),
            vec![plugin_id.clone()],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            bmux_plugin_sdk::NativeCommandInvocationSource::Cli,
        );
        let (status, outcome) = loaded
            .run_command_with_context_and_outcome("probe", &[], Some(&context))
            .expect("shared execution should activate, acknowledge and dispatch");
        assert_eq!(status, 23);
        assert_eq!(outcome.error_message, None);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "selected implementation must execute exactly once"
        );
        let lifecycle = plugin_lifecycle_context(
            &config,
            &paths,
            &plugin.declaration,
            PluginLifecycleAvailability {
                services: Vec::new(),
                capabilities: Vec::new(),
                enabled_plugins: vec![plugin.manifest.id.clone()],
                search_roots: Vec::new(),
                registered_plugins: Vec::new(),
            },
        );
        loaded
            .deactivate_async(&lifecycle)
            .await
            .expect("shared execution should deactivate and destroy");
        let command = run_command_on_selected_target(
            &command_state, &plugin_id, "probe", &[],
            Err("test has no selected reachable daemon".into()),
        ).await.expect("host-independent selected command must not connect");
        assert_eq!(command.status, 23);
        assert_eq!(calls.load(Ordering::SeqCst), 2,
            "actual standalone worker must execute the selected author exactly once");
        fs::remove_dir_all(root).expect("remove owned test directory");
        });
        drop(owner);
        driver.shutdown().unwrap();
    }

    #[test]
    fn effective_enabled_plugins_include_windows_and_permissions_by_default() {
        let Some(bundled_root) = bundled_plugin_root() else {
            return;
        };
        let dir = temp_dir();
        fs::write(dir.join("windows.dylib"), []).expect("windows entry should be written");
        fs::write(dir.join("permissions.dylib"), []).expect("permissions entry should be written");

        let mut registry = PluginRegistry::new();
        registry
            .register_manifest_from_root(
                &bundled_root,
                &dir.join("windows.toml"),
                plugin_manifest("bmux.tabs", "windows.dylib"),
            )
            .expect("windows plugin should register");
        registry
            .register_manifest_from_root(
                &bundled_root,
                &dir.join("permissions.toml"),
                plugin_manifest("bmux.permissions", "permissions.dylib"),
            )
            .expect("permissions plugin should register");

        let config = BmuxConfig::default();
        let enabled = effective_enabled_plugins(&config, &registry);
        assert!(enabled.iter().any(|plugin_id| plugin_id == "bmux.tabs"));
        assert!(
            enabled
                .iter()
                .any(|plugin_id| plugin_id == "bmux.permissions")
        );
    }

    #[test]
    fn effective_enabled_plugins_honors_disabled_overrides() {
        let Some(bundled_root) = bundled_plugin_root() else {
            return;
        };
        let dir = temp_dir();
        fs::write(dir.join("windows.dylib"), []).expect("entry should be written");
        let mut registry = PluginRegistry::new();
        registry
            .register_manifest_from_root(
                &bundled_root,
                &dir.join("plugin.toml"),
                plugin_manifest("bmux.tabs", "windows.dylib"),
            )
            .expect("bundled plugin should register");

        let mut config = BmuxConfig::default();
        config.plugins.disabled.push("bmux.tabs".to_string());
        let enabled = effective_enabled_plugins(&config, &registry);
        assert!(!enabled.iter().any(|plugin_id| plugin_id == "bmux.tabs"));
    }

    #[test]
    fn effective_enabled_plugins_skips_bundled_plugins_with_missing_entry() {
        let Some(bundled_root) = bundled_plugin_root() else {
            return;
        };
        let dir = temp_dir();
        let mut registry = PluginRegistry::new();
        registry
            .register_manifest_from_root(
                &bundled_root,
                &dir.join("plugin.toml"),
                plugin_manifest("bmux.tabs", "windows.dylib"),
            )
            .expect("bundled plugin should register");

        let config = BmuxConfig::default();
        let enabled = effective_enabled_plugins(&config, &registry);
        assert!(!enabled.iter().any(|plugin_id| plugin_id == "bmux.tabs"));
    }

    #[test]
    fn validate_enabled_plugins_accepts_plugin_provided_capabilities() {
        let dir = temp_dir();
        let provider_dir = dir.join("provider");
        let dependent_dir = dir.join("consumer");
        fs::create_dir_all(&provider_dir).expect("provider dir should exist");
        fs::create_dir_all(&dependent_dir).expect("dependent dir should exist");
        fs::write(provider_dir.join("provider.dylib"), []).expect("provider entry should exist");
        fs::write(dependent_dir.join("consumer.dylib"), []).expect("dependent entry should exist");

        let mut registry = PluginRegistry::new();
        registry
                .register_manifest(
                    &provider_dir.join("plugin.toml"),
                    PluginManifest::from_toml_str(
                        "id='provider.plugin'\nname='Provider'\nversion='0.1.0'\nentry='provider.dylib'\nrequired_capabilities=['bmux.commands']\nprovided_capabilities=['example.cap.read','example.cap.write']\n[plugin_api]\nminimum='1.0'\n[native_abi]\nminimum='1.0'\n",
                    )
                    .expect("provider manifest should parse"),
                )
                .expect("provider should register");
        registry
                .register_manifest(
                    &dependent_dir.join("plugin.toml"),
                    PluginManifest::from_toml_str(
                        "id='consumer.plugin'\nname='Consumer'\nversion='0.1.0'\nentry='consumer.dylib'\nrequired_capabilities=['example.cap.read']\n[[dependencies]]\nplugin_id='provider.plugin'\nversion_req='^0.1'\n[plugin_api]\nminimum='1.0'\n[native_abi]\nminimum='1.0'\n",
                    )
                    .expect("dependent manifest should parse"),
                )
                .expect("dependent should register");

        let mut config = BmuxConfig::default();
        config.plugins.enabled.push("provider.plugin".to_string());
        config.plugins.enabled.push("consumer.plugin".to_string());

        assert!(validate_enabled_plugins(&config, &registry).is_ok());
    }

    #[test]
    fn a_missing_enabled_plugin_is_left_out_and_reported() {
        let mut config = BmuxConfig::default();
        config.plugins.enabled = ["missing.plugin", "disabled.plugin"]
            .map(str::to_string)
            .to_vec();
        config.plugins.disabled.push("disabled.plugin".to_string());
        let registry = PluginRegistry::new();

        validate_enabled_plugins(&config, &registry).expect("bmux runs without it");
        assert_eq!(
            effective_enabled_plugins(&config, &registry),
            Vec::<String>::new()
        );
        assert_eq!(
            missing_enabled_plugins(&config, &registry).collect::<Vec<_>>(),
            ["missing.plugin"]
        );
    }

    #[test]
    fn validate_configured_plugins_discovers_plugins_from_default_layout() {
        let dir = temp_dir();
        let plugin_dir = dir.join("data").join("plugins").join("example");
        fs::create_dir_all(&plugin_dir).expect("plugin dir should exist");
        fs::write(plugin_dir.join("example.dylib"), []).expect("entry should be written");
        fs::write(
                plugin_dir.join("plugin.toml"),
                "id = 'example.plugin'\nname = 'Example'\nversion='0.1.0'\nentry='example.dylib'\nrequired_capabilities=['bmux.commands']\n[plugin_api]\nminimum='1.0'\n[native_abi]\nminimum='1.0'\n",
            )
            .expect("manifest should be written");

        let mut config = BmuxConfig::default();
        config.plugins.enabled.push("example.plugin".to_string());
        let paths = ConfigPaths::new(
            dir.join("config"),
            dir.join("runtime"),
            dir.join("data"),
            dir.join("state"),
        );

        assert!(validate_configured_plugins(&config, &paths).is_ok());
    }

    #[test]
    fn runtime_cli_prefers_dynamic_session_plugin_aliases_over_static_cli_rejection() {
        let dir = temp_dir();
        let plugin_dir = dir.join("policy");
        fs::create_dir_all(&plugin_dir).expect("plugin dir should exist");
        fs::write(plugin_dir.join("policy.dylib"), []).expect("entry should be written");

        let mut registry = PluginRegistry::new();
        registry
                .register_manifest(
                    &plugin_dir.join("plugin.toml"),
                    plugin_manifest_with_commands(
                        "policy.plugin",
                        "policy.dylib",
                        "owns_namespaces=['roles','session']\n[[commands]]\nname='roles'\npath=['roles']\naliases=[[\"session\",\"roles\"]]\nsummary='list'\nexecution='provider_exec'\nexpose_in_cli=true\n[[commands.arguments]]\nname='session'\nkind='string'\nlong='session'\nrequired=true\n",
                    ),
                )
                .expect("plugin should register");

        let mut config = BmuxConfig::default();
        config.plugins.enabled.push("policy.plugin".to_string());
        let argv = vec![
            OsString::from("bmux"),
            OsString::from("session"),
            OsString::from("roles"),
            OsString::from("--session"),
            OsString::from("dev"),
        ];

        let parsed = parse_runtime_cli_with_registry(
            &argv,
            &config,
            &registry,
            None,
            bmux_config::ConfigLoadOverrides::default(),
        )
        .expect("runtime CLI should parse plugin alias under session namespace");
        match parsed {
            ParsedRuntimeCli::Plugin {
                plugin_id,
                command_name,
                arguments,
                ..
            } => {
                assert_eq!(plugin_id, "policy.plugin");
                assert_eq!(command_name, "roles");
                assert_eq!(arguments, vec!["--session".to_string(), "dev".to_string()]);
            }
            other => panic!("expected plugin runtime parse, got {other:?}"),
        }
    }

    #[test]
    fn runtime_cli_allows_plugin_owned_plugin_namespace_commands() {
        let dir = temp_dir();
        let plugin_dir = dir.join("plugin-cli");
        fs::create_dir_all(&plugin_dir).expect("plugin dir should exist");
        fs::write(plugin_dir.join("plugin-cli.dylib"), []).expect("entry should be written");

        let mut registry = PluginRegistry::new();
        registry
                .register_manifest(
                    &plugin_dir.join("plugin.toml"),
                    plugin_manifest_with_commands(
                        "bmux.plugin_cli",
                        "plugin-cli.dylib",
                        "owns_namespaces=['plugin']\n[[commands]]\nname='list'\npath=['plugin','list']\nsummary='list'\nexecution='provider_exec'\nexpose_in_cli=true\n",
                    ),
                )
                .expect("plugin should register");

        let mut config = BmuxConfig::default();
        config.plugins.enabled.push("bmux.plugin_cli".to_string());
        let argv = vec![
            OsString::from("bmux"),
            OsString::from("plugin"),
            OsString::from("list"),
        ];

        let parsed = parse_runtime_cli_with_registry(
            &argv,
            &config,
            &registry,
            None,
            bmux_config::ConfigLoadOverrides::default(),
        )
        .expect("runtime CLI should parse plugin-owned plugin namespace command");
        match parsed {
            ParsedRuntimeCli::Plugin {
                plugin_id,
                command_name,
                arguments,
                ..
            } => {
                assert_eq!(plugin_id, "bmux.plugin_cli");
                assert_eq!(command_name, "list");
                assert_eq!(arguments, [] as [std::string::String; 0]);
            }
            other => panic!("expected plugin runtime parse, got {other:?}"),
        }
    }

    #[cfg(feature = "bundled-plugin-recording")]
    #[test]
    fn interactive_record_cli_preserves_literal_argv_and_supports_help() {
        let dir = temp_dir();
        let manifest = dir.join("plugin.toml");
        fs::write(
            &manifest,
            bmux_recording_plugin::declaration::PLUGIN_MANIFEST,
        )
        .unwrap();
        let mut registry = PluginRegistry::new();
        registry
            .register_manifest(
                &manifest,
                PluginManifest::from_toml_str(&format!(
                    "entry = 'recording.dylib'\n{}",
                    bmux_recording_plugin::declaration::PLUGIN_MANIFEST
                ))
                .unwrap(),
            )
            .unwrap();
        let mut config = BmuxConfig::default();
        config.plugins.enabled.push("bmux.recording".into());
        for prefix in [vec!["bmux"], vec!["bmux", "--log-level", "debug"]] {
            let mut argv: Vec<OsString> = prefix.into_iter().map(OsString::from).collect();
            argv.extend(
                ["record", "--json", "--", "lazygit", "--help", "a b", "--"]
                    .into_iter()
                    .map(OsString::from),
            );
            assert_recording_plugin_cli_parse(
                &config,
                &registry,
                &argv,
                "record",
                &["--json", "--", "lazygit", "--help", "a b", "--"],
            );
        }
        let argv = ["bmux", "record", "--help"].map(OsString::from);
        let parsed = parse_runtime_cli_with_registry(
            &argv,
            &config,
            &registry,
            None,
            bmux_config::ConfigLoadOverrides::default(),
        )
        .unwrap();
        match parsed {
            ParsedRuntimeCli::ImmediateExit {
                code,
                output,
                stderr,
            } => {
                assert_eq!(code, 0);
                assert!(!stderr);
                for option in ["--output", "--export", "--gif", "--json"] {
                    assert!(output.contains(option), "missing {option}: {output}");
                }
            }
            other => panic!("expected help, got {other:?}"),
        }
    }

    fn recording_plugin_registry_for_cli_tests() -> (BmuxConfig, PluginRegistry) {
        let dir = temp_dir();
        let plugin_dir = dir.join("recording");
        fs::create_dir_all(&plugin_dir).expect("plugin dir should exist");
        fs::write(plugin_dir.join("recording.dylib"), []).expect("entry should be written");
        let mut registry = PluginRegistry::new();
        registry
            .register_manifest(
                &plugin_dir.join("plugin.toml"),
                plugin_manifest_with_commands(
                    "bmux.recording",
                    "recording.dylib",
                    "owns_namespaces=['recording']
owns_paths=[['server','recording'],['playbook','from-recording']]
[[commands]]
name='recording-cut'
path=['recording','cut']
summary='cut'
execution='provider_exec'
expose_in_cli=true
[[commands.arguments]]
name='args'
kind='string'
position=0
multiple=true
trailing_var_arg=true
allow_hyphen_values=true
[[commands]]
name='server-recording'
path=['server','recording']
summary='rolling'
execution='provider_exec'
expose_in_cli=true
[[commands.arguments]]
name='args'
kind='string'
position=0
multiple=true
trailing_var_arg=true
allow_hyphen_values=true
[[commands]]
name='playbook-from-recording'
path=['playbook','from-recording']
summary='from recording'
execution='provider_exec'
expose_in_cli=true
[[commands.arguments]]
name='args'
kind='string'
position=0
multiple=true
trailing_var_arg=true
allow_hyphen_values=true
",
                ),
            )
            .expect("plugin should register");

        let mut config = BmuxConfig::default();
        config.plugins.enabled.push("bmux.recording".to_string());
        (config, registry)
    }

    fn assert_recording_plugin_cli_parse(
        config: &BmuxConfig,
        registry: &PluginRegistry,
        argv: &[OsString],
        expected_command: &str,
        expected_args: &[&str],
    ) {
        let parsed = parse_runtime_cli_with_registry(
            argv,
            config,
            registry,
            None,
            bmux_config::ConfigLoadOverrides::default(),
        )
        .expect("runtime CLI should parse plugin-owned recording command");
        match parsed {
            ParsedRuntimeCli::Plugin {
                plugin_id,
                command_name,
                arguments,
                ..
            } => {
                assert_eq!(plugin_id, "bmux.recording");
                assert_eq!(command_name, expected_command);
                assert_eq!(arguments, expected_args);
            }
            other => panic!("expected plugin runtime parse, got {other:?}"),
        }
    }

    #[test]
    fn runtime_cli_prefers_recording_plugin_namespace_over_static_builtin() {
        let (config, registry) = recording_plugin_registry_for_cli_tests();
        assert_recording_plugin_cli_parse(
            &config,
            &registry,
            &[
                OsString::from("bmux"),
                OsString::from("recording"),
                OsString::from("cut"),
                OsString::from("--last-seconds"),
                OsString::from("5"),
                OsString::from("--name"),
                OsString::from("clip"),
            ],
            "recording-cut",
            &["--last-seconds", "5", "--name", "clip"],
        );
        assert_recording_plugin_cli_parse(
            &config,
            &registry,
            &[
                OsString::from("bmux"),
                OsString::from("server"),
                OsString::from("recording"),
                OsString::from("status"),
                OsString::from("--json"),
            ],
            "server-recording",
            &["status", "--json"],
        );
        assert_recording_plugin_cli_parse(
            &config,
            &registry,
            &[
                OsString::from("bmux"),
                OsString::from("playbook"),
                OsString::from("from-recording"),
                OsString::from("abc123"),
                OsString::from("--output"),
                OsString::from("out.dsl"),
            ],
            "playbook-from-recording",
            &["abc123", "--output", "out.dsl"],
        );
    }

    #[test]
    fn runtime_cli_parses_bundled_plugin_command_without_explicit_enable() {
        let Some(bundled_root) = bundled_plugin_root() else {
            return;
        };
        let dir = temp_dir();
        fs::write(dir.join("windows.dylib"), []).expect("entry should be written");
        let mut registry = PluginRegistry::new();
        registry
                .register_manifest_from_root(
                    &bundled_root,
                    &dir.join("plugin.toml"),
                    plugin_manifest_with_commands(
                        "bmux.tabs",
                        "windows.dylib",
                        "owns_namespaces=['new-tab']\n[[commands]]\nname='new-tab'\npath=['new-tab']\nsummary='new'\nexecution='provider_exec'\nexpose_in_cli=true\n",
                    ),
                )
                .expect("plugin should register");

        let config = BmuxConfig::default();
        let argv = vec![OsString::from("bmux"), OsString::from("new-tab")];
        let parsed = parse_runtime_cli_with_registry(
            &argv,
            &config,
            &registry,
            None,
            bmux_config::ConfigLoadOverrides::default(),
        )
        .expect("runtime CLI should parse bundled plugin command");
        match parsed {
            ParsedRuntimeCli::Plugin { plugin_id, .. } => {
                assert_eq!(plugin_id, "bmux.tabs");
            }
            other => panic!("expected plugin runtime parse, got {other:?}"),
        }
    }

    #[test]
    fn runtime_cli_attach_remains_builtin_without_windows_plugin() {
        let config = BmuxConfig::default();
        let registry = PluginRegistry::new();
        let argv = vec![
            OsString::from("bmux"),
            OsString::from("attach"),
            OsString::from("dev"),
        ];

        let parsed = parse_runtime_cli_with_registry(
            &argv,
            &config,
            &registry,
            None,
            bmux_config::ConfigLoadOverrides::default(),
        )
        .expect("runtime CLI should parse built-in attach command");

        match parsed {
            ParsedRuntimeCli::BuiltIn { cli, .. } => {
                assert!(matches!(
                    cli.command,
                    Some(Command::Attach {
                        target: Some(ref target),
                        follow: None,
                        global: false,
                        ..
                    }) if target == "dev"
                ));
            }
            other => panic!("expected built-in CLI parse, got {other:?}"),
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn plugin_lifecycle_context_uses_plugin_specific_settings() {
        let mut config = BmuxConfig::default();
        config
            .plugins
            .settings
            .insert("example.plugin".to_string(), "configured".into());

        let paths = ConfigPaths::new(
            std::path::PathBuf::from("/config"),
            std::path::PathBuf::from("/runtime"),
            std::path::PathBuf::from("/data"),
            std::path::PathBuf::from("/state"),
        );
        let declaration = bmux_plugin::PluginDeclaration {
            id: bmux_plugin::PluginId::new("example.plugin").expect("id should parse"),
            display_name: "Example".to_string(),
            plugin_version: "0.1.0".to_string(),
            plugin_api: bmux_plugin_sdk::VersionRange::at_least(bmux_plugin_sdk::ApiVersion::new(
                1, 0,
            )),
            native_abi: bmux_plugin_sdk::VersionRange::at_least(bmux_plugin_sdk::ApiVersion::new(
                1, 0,
            )),
            entrypoint: bmux_plugin::PluginEntrypoint::Native,
            description: None,
            homepage: None,
            provider_priority: 0,
            execution_class: bmux_plugin::PluginExecutionClass::NativeStandard,
            concurrency: bmux_plugin::PluginConcurrencyConfig::Concurrent,
            owns_namespaces: std::collections::BTreeSet::new(),
            owns_paths: std::collections::BTreeSet::new(),
            optional_capabilities: std::collections::BTreeSet::new(),
            required_capabilities: std::collections::BTreeSet::from([
                bmux_plugin_sdk::HostScope::new("bmux.commands").expect("capability should parse"),
            ]),
            provided_capabilities: std::collections::BTreeSet::from([
                bmux_plugin_sdk::HostScope::new("example.provider.write")
                    .expect("capability should parse"),
            ]),
            provided_features: std::collections::BTreeSet::new(),
            services: vec![bmux_plugin_sdk::PluginService {
                capability: bmux_plugin_sdk::HostScope::new("example.provider.write")
                    .expect("capability should parse"),
                kind: bmux_plugin_sdk::ServiceKind::Command,
                interface_id: "provider-command/v1".to_string(),
                concurrency: None,
                reentrant_operations: std::collections::BTreeSet::new(),
                access: None,
                operation_access: std::collections::BTreeMap::new(),
            }],
            commands: Vec::new(),
            event_subscriptions: Vec::new(),
            event_publications: Vec::new(),
            dependencies: Vec::new(),
            lifecycle: bmux_plugin::PluginLifecycle::default(),
            ready_signals: Vec::new(),
        };
        let context = plugin_lifecycle_context(
            &config,
            &paths,
            &declaration,
            PluginLifecycleAvailability {
                services: service_descriptors_from_declarations([&declaration]),
                capabilities: vec![
                    "bmux.commands".to_string(),
                    "example.provider.write".to_string(),
                ],
                enabled_plugins: vec!["example.plugin".to_string()],
                search_roots: vec!["/plugins".to_string()],
                registered_plugins: Vec::new(),
            },
        );
        assert_eq!(context.plugin_id, "example.plugin");
        assert_eq!(context.connection.data_dir, "/data");
        assert_eq!(
            context.required_capabilities,
            vec!["bmux.commands".to_string()]
        );
        assert_eq!(
            context.provided_capabilities,
            vec!["example.provider.write".to_string()]
        );
        assert_eq!(context.services.len(), 13);
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "config-query/v1")
        );
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "storage-query/v1")
        );
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "storage-command/v1")
        );
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "volatile-state-query/v1")
        );
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "volatile-state-command/v1")
        );
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "logging-command/v1")
        );
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "cli-command/v1")
        );
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "provider-command/v1")
        );
        assert_eq!(
            context.settings.as_ref().and_then(|value| value.as_str()),
            Some("configured")
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn plugin_command_context_includes_capability_sets() {
        let config = BmuxConfig::default();
        let paths = ConfigPaths::new(
            std::path::PathBuf::from("/config"),
            std::path::PathBuf::from("/runtime"),
            std::path::PathBuf::from("/data"),
            std::path::PathBuf::from("/state"),
        );
        let declaration = bmux_plugin::PluginDeclaration {
            id: bmux_plugin::PluginId::new("provider.plugin").expect("id should parse"),
            display_name: "Provider".to_string(),
            plugin_version: "0.1.0".to_string(),
            plugin_api: bmux_plugin_sdk::VersionRange::at_least(bmux_plugin_sdk::ApiVersion::new(
                1, 0,
            )),
            native_abi: bmux_plugin_sdk::VersionRange::at_least(bmux_plugin_sdk::ApiVersion::new(
                1, 0,
            )),
            entrypoint: bmux_plugin::PluginEntrypoint::Native,
            description: None,
            homepage: None,
            provider_priority: 0,
            execution_class: bmux_plugin::PluginExecutionClass::NativeStandard,
            concurrency: bmux_plugin::PluginConcurrencyConfig::Concurrent,
            owns_namespaces: std::collections::BTreeSet::new(),
            owns_paths: std::collections::BTreeSet::new(),
            optional_capabilities: std::collections::BTreeSet::new(),
            required_capabilities: std::collections::BTreeSet::from([
                bmux_plugin_sdk::HostScope::new("bmux.commands").expect("capability should parse"),
                bmux_plugin_sdk::HostScope::new("example.base.read")
                    .expect("capability should parse"),
            ]),
            provided_capabilities: std::collections::BTreeSet::from([
                bmux_plugin_sdk::HostScope::new("example.provider.read")
                    .expect("capability should parse"),
                bmux_plugin_sdk::HostScope::new("example.provider.write")
                    .expect("capability should parse"),
            ]),
            provided_features: std::collections::BTreeSet::new(),
            services: vec![
                bmux_plugin_sdk::PluginService {
                    capability: bmux_plugin_sdk::HostScope::new("example.provider.read")
                        .expect("capability should parse"),
                    kind: bmux_plugin_sdk::ServiceKind::Query,
                    interface_id: "provider-query/v1".to_string(),
                    concurrency: None,
                    reentrant_operations: std::collections::BTreeSet::new(),
                    access: None,
                    operation_access: std::collections::BTreeMap::new(),
                },
                bmux_plugin_sdk::PluginService {
                    capability: bmux_plugin_sdk::HostScope::new("example.provider.write")
                        .expect("capability should parse"),
                    kind: bmux_plugin_sdk::ServiceKind::Command,
                    interface_id: "provider-command/v1".to_string(),
                    concurrency: None,
                    reentrant_operations: std::collections::BTreeSet::new(),
                    access: None,
                    operation_access: std::collections::BTreeMap::new(),
                },
            ],
            commands: Vec::new(),
            event_subscriptions: Vec::new(),
            event_publications: Vec::new(),
            dependencies: Vec::new(),
            lifecycle: bmux_plugin::PluginLifecycle::default(),
            ready_signals: Vec::new(),
        };

        let context = plugin_command_context(
            &config,
            &paths,
            &declaration,
            "run-action",
            &["--name".to_string(), "editor".to_string()],
            service_descriptors_from_declarations([&declaration]),
            vec![
                "bmux.commands".to_string(),
                "example.base.read".to_string(),
                "example.provider.read".to_string(),
                "example.provider.write".to_string(),
            ],
            vec!["provider.plugin".to_string()],
            vec!["/plugins".to_string()],
            Vec::new(),
            Vec::new(),
            None,
            bmux_plugin_sdk::NativeCommandInvocationSource::Unknown,
        );

        assert_eq!(context.plugin_id, "provider.plugin");
        assert_eq!(context.command, "run-action");
        assert_eq!(
            context.required_capabilities,
            vec!["bmux.commands".to_string(), "example.base.read".to_string()]
        );
        assert_eq!(
            context.provided_capabilities,
            vec![
                "example.provider.read".to_string(),
                "example.provider.write".to_string()
            ]
        );
        assert_eq!(context.services.len(), 14);
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "config-query/v1")
        );
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "storage-query/v1")
        );
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "storage-command/v1")
        );
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "logging-command/v1")
        );
        assert!(
            context
                .services
                .iter()
                .any(|service| service.interface_id == "cli-command/v1")
        );
    }

    #[test]
    fn plugin_system_event_uses_system_kind_and_name() {
        let event = plugin_system_event("server_started");
        assert_eq!(event.kind.as_str(), "bmux.core/server_started");
        assert_eq!(
            event
                .payload
                .get("product")
                .and_then(serde_json::Value::as_str),
            Some("bmux")
        );
    }

    /// A teardown fake: which steps ran, and which step fails.
    struct FakeTeardown {
        id: &'static str,
        fail: Option<&'static str>,
        log: Arc<switchy_thread::sync::Mutex<Vec<String>>>,
    }

    impl FakeTeardown {
        fn step(&self, step: &str) -> bool {
            self.log.lock().unwrap().push(format!("{} {step}", self.id));
            self.fail == Some(step)
        }
    }

    impl PluginTeardown for FakeTeardown {
        fn plugin_id(&self) -> &str {
            self.id
        }

        fn cancel(&self) -> bmux_plugin_sdk::Result<()> {
            if self.step("cancel") {
                return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: "scope is closed or no longer retained".into(),
                });
            }
            Ok(())
        }

        fn drain(&self) -> impl std::future::Future<Output = bmux_plugin_sdk::Result<()>> + Send {
            std::future::ready(if self.step("drain") {
                Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: "drain refused".into(),
                })
            } else {
                Ok(())
            })
        }

        fn deactivates(&self) -> bool {
            true
        }

        fn deactivate(&self) -> impl std::future::Future<Output = Result<()>> + Send {
            std::future::ready(if self.step("deactivate") {
                Err(bmux_error::err!("failed deactivating plugin '{}'", self.id))
            } else {
                Ok(())
            })
        }
    }

    /// One plugin's failed cancellation (the shutdown race that closed a
    /// finished call scope) used to stop the whole teardown: no plugin was
    /// drained or deactivated, so every activation stayed retained until the
    /// runtime's bound abandoned them. Now that plugin's failure is reported
    /// with every other failure, and every other plugin still drains and
    /// deactivates; a plugin whose drain failed is not deactivated.
    #[switchy_async::test]
    async fn one_plugins_teardown_failure_leaves_the_others_torn_down() {
        let log = Arc::new(switchy_thread::sync::Mutex::new(Vec::new()));
        let plugin = |id, fail| FakeTeardown {
            id,
            fail,
            log: log.clone(),
        };
        let plugins = [
            plugin("first", None),
            plugin("cancel-fails", Some("cancel")),
            plugin("drain-fails", Some("drain")),
            plugin("last", None),
        ];
        // Each plugin contributes to a host point; teardown withdraws every
        // contribution, a plugin left active by its failed drain's too.
        let points = bmux_plugin::ExtensionPoints::new();
        bmux_plugin::host_connections::declare(&points).unwrap();
        for plugin in &plugins {
            points
                .contribute(
                    plugin.id,
                    <connections_point::Point as bmux_plugin_sdk::author::ExtensionPoint>::ID,
                    &bmux_plugin_sdk::encode_service_message(&connections_point::Data {
                        connected: false,
                        disconnected: true,
                        attachments: false,
                    })
                    .unwrap(),
                    Arc::new(UnusedInvoker),
                )
                .unwrap();
        }
        let contributions = points.set::<connections_point::Point>().unwrap();
        assert_eq!(contributions.snapshot().unwrap().len(), 4);
        let deactivated = switchy_thread::sync::Mutex::new(0);
        let error = tear_down_plugins(&plugins, &points, &|step| {
            if step == "plugin deactivated" {
                *deactivated.lock().unwrap() += 1;
            }
        })
        .await
        .expect_err("the failures are reported");
        let message = format!("{error:#}");
        assert!(
            message.contains("'cancel-fails' background cancellation failed: "),
            "{message}"
        );
        assert!(message.contains("scope is closed"), "{message}");
        assert!(
            message.contains("'drain-fails' background cleanup failed"),
            "{message}"
        );

        let log = log.lock().unwrap().clone();
        for id in ["first", "cancel-fails", "drain-fails", "last"] {
            assert!(
                log.contains(&format!("{id} drain")),
                "{id} drained: {log:?}"
            );
        }
        for id in ["last", "cancel-fails", "first"] {
            assert!(
                log.contains(&format!("{id} deactivate")),
                "{id} deactivated: {log:?}"
            );
        }
        assert!(
            !log.contains(&"drain-fails deactivate".to_string()),
            "{log:?}"
        );
        // Reverse load order.
        let order: Vec<_> = log
            .iter()
            .filter(|step| step.ends_with(" deactivate"))
            .collect();
        assert_eq!(
            order,
            [
                "last deactivate",
                "cancel-fails deactivate",
                "first deactivate"
            ]
        );
        assert_eq!(*deactivated.lock().unwrap(), 3);
        assert!(contributions.snapshot().unwrap().is_empty());
    }

    /// A contribution's behavior the teardown test never calls.
    struct UnusedInvoker;

    impl bmux_plugin::ExtensionInvoker for UnusedInvoker {
        fn invoke(
            &self,
            extension_point: &str,
            _payload: Vec<u8>,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>
        {
            panic!("teardown called the contribution to '{extension_point}'")
        }
    }

    #[test]
    fn plugin_event_from_server_event_maps_kind_and_payload() {
        let server_event = bmux_client::ServerEvent::ServerStarted;
        let event =
            plugin_event_from_server_event(&server_event).expect("plugin event should build");
        assert_eq!(event.kind.as_str(), "bmux.core/server_started");
        assert_eq!(
            event.payload,
            serde_json::to_value(server_event).expect("server event should encode")
        );
    }

    #[test]
    fn pane_output_and_the_servers_own_start_are_kept_from_plugins() {
        use bmux_pane_runtime_plugin_api::pane_runtime_events::{EVENT_KIND, PaneEvent};
        let pane = |event: &PaneEvent| ServerEvent::PluginBusEvent {
            kind: EVENT_KIND.as_str().to_owned(),
            payload: serde_json::to_vec(event).unwrap(),
        };
        let (session_id, pane_id) = (switchy_uuid::Uuid::nil(), switchy_uuid::Uuid::nil());
        for kept in [
            ServerEvent::ServerStarted,
            ServerEvent::ServerStopping,
            pane(&PaneEvent::OutputAvailable {
                session_id,
                pane_id,
            }),
        ] {
            assert!(is_kept_from_plugins(&kept), "{kept:?}");
        }
        for told in [
            pane(&PaneEvent::Exited {
                session_id,
                pane_id,
                reason: None,
            }),
            ServerEvent::PluginBusEvent {
                kind: "example.live/live-events".to_owned(),
                payload: b"{}".to_vec(),
            },
        ] {
            assert!(!is_kept_from_plugins(&told), "{told:?}");
        }
    }

    #[test]
    fn built_in_handler_mapping_stays_in_sync_for_core_native_commands() {
        let command = Command::Server {
            command: bmux_cli_schema::ServerCommand::WhoamiPrincipal { json: false },
        };
        assert_eq!(
            built_in_handler_for_command(&command),
            BuiltInHandlerId::ServerWhoamiPrincipal
        );
    }

    #[test]
    fn runtime_keybindings_deep_merge_defaults_and_overrides() {
        let mut config = BmuxConfig::default();
        config.keybindings.runtime.clear();
        config
            .keybindings
            .runtime
            .insert("o".to_string(), "quit".to_string());

        let root = temp_dir();
        let paths = ConfigPaths::new(
            root.join("config"),
            root.join("runtime"),
            root.join("data"),
            root.join("state"),
        );
        let (runtime, _global, _scroll) = merged_runtime_keybindings(&config, &paths);

        assert_eq!(runtime.get("o"), Some(&"quit".to_string()));
        assert_eq!(
            runtime.get("%"),
            Some(&"plugin:bmux.tabs:split-pane --direction vertical".to_string())
        );
        assert_eq!(runtime.get("["), Some(&"enter_scroll_mode".to_string()));
    }

    #[test]
    fn trace_filtering_applies_family_and_pane_constraints() {
        let events = vec![
            ProtocolTraceEvent {
                timestamp_ms: 1,
                pane_id: Some(1),
                profile: "xterm".to_string(),
                family: "csi".to_string(),
                name: "csi_primary_da".to_string(),
                direction: ProtocolDirection::Query,
                raw_hex: "1b5b63".to_string(),
                decoded: "\u{1b}[c".to_string(),
            },
            ProtocolTraceEvent {
                timestamp_ms: 2,
                pane_id: Some(2),
                profile: "xterm".to_string(),
                family: "osc".to_string(),
                name: "osc_color_query".to_string(),
                direction: ProtocolDirection::Reply,
                raw_hex: "1b5d31303b3f".to_string(),
                decoded: "...".to_string(),
            },
            ProtocolTraceEvent {
                timestamp_ms: 3,
                pane_id: Some(2),
                profile: "xterm".to_string(),
                family: "csi".to_string(),
                name: "csi_primary_da".to_string(),
                direction: ProtocolDirection::Reply,
                raw_hex: "1b5b3f313b3263".to_string(),
                decoded: "...".to_string(),
            },
        ];

        let by_family = filter_trace_events(&events, Some(TraceFamily::Csi), None, 50);
        assert_eq!(by_family.len(), 2);

        let by_pane = filter_trace_events(&events, None, Some(2), 50);
        assert_eq!(by_pane.len(), 2);

        let both = filter_trace_events(&events, Some(TraceFamily::Csi), Some(2), 50);
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].timestamp_ms, 3);
    }

    #[test]
    fn format_plugin_command_run_error_adds_policy_hint_when_denied() {
        let error = bmux_error::err!("session policy denied for this operation");
        let message = format_plugin_command_run_error("bmux.tabs", "kill", &error);
        assert!(message.contains("failed running plugin command 'bmux.tabs:kill'"));
        assert!(message.contains("operation denied by an active policy provider"));
        assert!(message.contains("authorized principal"));
    }

    #[test]
    fn format_plugin_command_run_error_keeps_generic_failures_without_hint() {
        let error = bmux_error::err!("unsupported service operation");
        let message = format_plugin_command_run_error("bmux.permissions", "grant", &error);
        assert!(message.contains("failed running plugin command 'bmux.permissions:grant'"));
        assert!(!message.contains("operation denied by session policy"));
    }

    #[test]
    fn unknown_external_command_message_points_to_plugin_list_help() {
        let message =
            unknown_external_command_message(&["session".to_string(), "roles".to_string()]);
        assert!(message.contains("unknown command 'session roles'"));
        assert!(message.contains("bmux plugin list"));
    }

    #[test]
    fn format_plugin_not_found_message_lists_available_plugins() {
        let message = format_plugin_not_found_message(
            "missing.plugin",
            &["bmux.tabs".to_string(), "bmux.permissions".to_string()],
        );
        assert!(message.contains("plugin 'missing.plugin' was not found"));
        assert!(message.contains("bmux.tabs, bmux.permissions"));
    }

    #[test]
    fn format_plugin_not_found_message_handles_empty_registry() {
        let empty: [&str; 0] = [];
        let message = format_plugin_not_found_message("missing.plugin", &empty);
        assert_eq!(message, "plugin 'missing.plugin' was not found");
    }

    #[test]
    fn format_plugin_not_enabled_message_points_to_plugins_enabled() {
        let message = format_plugin_not_enabled_message("bmux.tabs");
        assert!(message.contains("plugin 'bmux.tabs' is not enabled"));
        assert!(message.contains("plugins.disabled"));
        assert!(message.contains("plugins.enabled"));
    }

    #[test]
    fn format_plugin_argument_validation_error_adds_help_hint_for_missing_required() {
        let error = bmux_error::err!("missing required option '--session'");
        let message = format_plugin_argument_validation_error(
            &["session".to_string(), "roles".to_string()],
            &error,
        );
        assert!(message.contains("failed validating plugin command arguments for 'session roles'"));
        assert!(message.contains("missing required option '--session'"));
        assert!(message.contains("--help"));
    }

    #[test]
    fn format_plugin_argument_validation_error_keeps_non_required_errors_without_hint() {
        let error = bmux_error::err!("unknown option '--wat'");
        let message = format_plugin_argument_validation_error(
            &["session".to_string(), "roles".to_string()],
            &error,
        );
        assert!(message.contains("failed validating plugin command arguments for 'session roles'"));
        assert!(message.contains("unknown option '--wat'"));
        assert!(!message.contains("--help"));
    }

    #[test]
    fn plugin_fallback_retarget_context_id_returns_changed_context_when_no_effect_applied() {
        let before = Some(Uuid::from_u128(1));
        let after = Some(Uuid::from_u128(2));
        let attached = Some(Uuid::from_u128(1));

        assert_eq!(
            plugin_fallback_retarget_context_id(before, after, attached, false),
            after
        );
    }

    #[test]
    fn plugin_fallback_retarget_context_id_ignores_when_outcome_already_applied() {
        let before = Some(Uuid::from_u128(1));
        let after = Some(Uuid::from_u128(2));
        let attached = Some(Uuid::from_u128(2));

        assert_eq!(
            plugin_fallback_retarget_context_id(before, after, attached, true),
            None
        );
    }

    #[test]
    #[allow(clippy::iter_on_single_items)]
    fn plugin_fallback_new_context_id_returns_single_new_context() {
        let before = [Uuid::from_u128(1)]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        let after = [Uuid::from_u128(1), Uuid::from_u128(2)]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();

        assert_eq!(
            plugin_fallback_new_context_id(
                Some(&before),
                Some(&after),
                Some(Uuid::from_u128(1)),
                Some(Uuid::from_u128(1)),
                false,
            ),
            Some(Uuid::from_u128(2))
        );
    }

    #[test]
    #[allow(clippy::iter_on_single_items)]
    fn plugin_fallback_new_context_id_prefers_after_context_when_multiple_new() {
        let before = [Uuid::from_u128(1)]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        let after = [Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3)]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();

        assert_eq!(
            plugin_fallback_new_context_id(
                Some(&before),
                Some(&after),
                Some(Uuid::from_u128(1)),
                Some(Uuid::from_u128(3)),
                false,
            ),
            Some(Uuid::from_u128(3))
        );
    }

    #[test]
    #[allow(clippy::iter_on_single_items)]
    fn plugin_fallback_new_context_id_ignores_when_outcome_applied() {
        let before = [Uuid::from_u128(1)]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        let after = [Uuid::from_u128(1), Uuid::from_u128(2)]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();

        assert_eq!(
            plugin_fallback_new_context_id(
                Some(&before),
                Some(&after),
                Some(Uuid::from_u128(1)),
                Some(Uuid::from_u128(2)),
                true,
            ),
            None
        );
    }
}
