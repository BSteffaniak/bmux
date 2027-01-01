//! `TestHost`: run any [`Plugin`](bmux_plugin_sdk::author::Plugin) bundled
//! and as a real dynamic library, under the same assertions.
//!
//! The host is the real scoped loader (`bmux_plugin::DefinitionArtifact` /
//! `LoadedExecution`), one host event bus, and a service router standing in
//! for the server's. [`Mode::Bundled`] loads a crate's `plugin_definition()`
//! in process; [`Mode::Dylib`] packages the same crate with
//! `scripts/package-plugin.py` (its own `plugin!` entry, `dynamic-backend`)
//! and loads the library through plug-rt. Everything else is identical:
//!
//! - plugins activate in load order with the host's services, so their
//!   activations can call providers loaded before them and subscribe to
//!   their events;
//! - every call between plugins (and from the test through
//!   [`TestHost::remote`]) goes through the host as checked frames,
//!   attributed to the caller and checked against its granted
//!   capabilities;
//! - [`TestHost::command`] runs a command inside a callback entry of its
//!   own invocation, as a server does: the body's host calls go through
//!   that entry (a call outside it is refused), nested plugin commands
//!   (`plugin_command_run`) run as the entry's children, and
//!   [`TestHost::calls`] lists every call plugins made, as attributed;
//! - [`TestHost::client`] uses the bundled direct fast path (no
//!   serialization) in [`Mode::Bundled`] and the codec in [`Mode::Dylib`];
//! - [`TestHost::subscribe`] records a plugin's contract events from the
//!   host bus;
//! - [`TestHost::fake`] serves an interface from an in-test provider;
//! - each plugin owns the extension points under its id and reads them
//!   through its activation's port (`bmux_plugin::owned_extensions`), as in
//!   a server, in any load order;
//! - [`TestHost::start`] runs the plugins' host lifecycle startup steps and
//!   [`TestHost::shutdown`] their shutdown steps, as a server does;
//! - [`TestHost::virtual_clock`] puts the plugins' `rt::time` on a clock
//!   the test moves ([`TestHost::advance`]), in both modes.
//!
//! ```ignore
//! #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
//! async fn counter_contract() {
//!     bmux_plugin_test::both_modes(|mode| async move {
//!         let host = TestHost::new(mode).load(counter::plugin_crate()).await?;
//!         let commands = host.client::<counter_commands::v1::Client>();
//!         assert_eq!(commands.incr(2).await?, 2);
//!         host.shutdown().await
//!     })
//!     .await
//!     .unwrap();
//! }
//! ```
//!
//! Dylib mode needs `python3` (3.11+) and builds each crate once per test
//! process into `<target>/plugin-dylib`.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod fresh_dir;
mod package;
mod routes;

use std::future::Future;
use std::sync::Arc;

use bmux_plugin::{
    DefinitionArtifact, EventBus, ExtensionInvoker, ExtensionPoints, ExtensionSet, LoadedExecution,
};
pub use bmux_plugin_runtime::rt::clock::VirtualClock;
use bmux_plugin_runtime::{PluginConcurrencyConfig, PluginRuntimeScopeId};
use bmux_plugin_sdk::abi::{NativeOperation, NativeOutcome};
pub use bmux_plugin_sdk::author::PluginCrate;
use bmux_plugin_sdk::author::{
    self, ContractEvent, EventClient, ExtensionPoint, Provides, ServiceClient, Subscription,
};
use bmux_plugin_sdk::definition::{ComponentRole, PluginHostServices};
use bmux_plugin_sdk::{NativeLifecycleContext, PluginInvocationId, TypedServiceRegistry};
pub use bmux_test_tmp::scratch_dir;
pub use routes::{CallRecord, HostCallDeadline};
use routes::{Dispatch, Routes, settle};

/// Result of test-host operations: the author error type, so test bodies
/// `?` generated client calls and host operations alike.
pub type Result<T> = author::Result<T>;

fn fail(details: impl Into<String>) -> author::Error {
    author::Error::failed(details)
}

/// How the plugins under test are packaged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// In process, from the crate's `plugin_definition()`.
    Bundled,
    /// A real dynamic library built by the shared packager.
    Dylib,
}

impl Mode {
    /// Both modes, bundled first.
    pub const BOTH: [Self; 2] = [Self::Bundled, Self::Dylib];
}

/// Let the simulated clock of a test outside a simulation move a millisecond at a time.
///
/// Its steps are otherwise as long as the seed says, often longer than any time a test waits, so
/// that whatever is to happen in time comes too late. Call it before anything takes the time:
/// what was taken before is of no use after. It does nothing unless this is a simulator build.
#[cfg_attr(not(feature = "simulator"), allow(clippy::missing_const_for_fn))]
pub fn clock_in_milliseconds() {
    #[cfg(feature = "simulator")]
    if switchy_time::simulator::step_multiplier() != 1 {
        switchy_time::simulator::set_step_multiplier(1);
    }
}

/// Run `test` once per [`Mode`], bundled first; the first failure names
/// its mode.
///
/// A simulator build runs the bundled mode only: a dynamic library is built with the real
/// clock, tasks and files, which a simulated host cannot share.
///
/// # Errors
/// The first mode whose run failed, with that mode in the message.
pub async fn both_modes<F, Fut>(test: F) -> Result<()>
where
    F: Fn(Mode) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    clock_in_milliseconds();
    for mode in Mode::BOTH {
        if cfg!(feature = "simulator") && mode == Mode::Dylib {
            continue;
        }
        test(mode)
            .await
            .map_err(|error| fail(format!("{mode:?}: {error}")))?;
    }
    Ok(())
}

/// One loaded plugin.
struct Loaded {
    id: String,
    /// The manifest the artifact declares (a dylib's own, embedded one).
    manifest: Option<String>,
    execution: Arc<LoadedExecution>,
    /// The bundled typed registry (direct fast path); dylibs have none.
    typed: Option<TypedServiceRegistry>,
}

/// A host for plugin tests. See the crate docs.
pub struct TestHost {
    mode: Mode,
    runtime: PluginRuntimeScopeId,
    bus: Arc<EventBus>,
    routes: Arc<Routes>,
    extensions: Arc<ExtensionPoints>,
    plugins: Vec<Loaded>,
    /// The services they provide, in load order.
    provided: Vec<bmux_plugin_sdk::PluginService>,
    /// Host ports offered to plugins loaded afterwards: to every plugin, or
    /// to the one plugin id named.
    ports: Vec<(Option<String>, Arc<bmux_plugin::ActivationBinder>)>,
    /// Plugin settings by plugin id, as a configuration's `[plugins.settings]`.
    settings: std::collections::BTreeMap<String, bmux_toml::Value>,
    /// This host's installation data directory.
    data_dir: std::path::PathBuf,
    /// The data directory when it is this host's own, removed with it. Owned
    /// through [`bmux_test_tmp::FixtureDir`], so a later test run sweeps it when
    /// this process dies (or leaks the host) before removing it.
    owned_data_dir: Option<bmux_test_tmp::FixtureDir>,
    /// The plugins' shutdown steps, registered by [`TestHost::start`].
    shutdown_steps: Option<bmux_plugin_runtime::shutdown::ShutdownRegistry>,
    /// The clock plugins loaded afterwards read through `rt::time`, when the
    /// test drives it ([`TestHost::virtual_clock`]).
    clock: Option<VirtualClock>,
}

impl Drop for TestHost {
    fn drop(&mut self) {
        if let Some(dir) = &self.owned_data_dir {
            let _ = dir.remove();
        }
    }
}

/// Identity of calls the test itself makes.
pub const TEST_CALLER: &str = "bmux.test-host";

fn lifecycle(
    plugin_id: &str,
    routes: &Routes,
    settings: Option<&bmux_toml::Value>,
) -> Result<NativeLifecycleContext> {
    let mut context: NativeLifecycleContext = serde_json::from_value(serde_json::json!({
        "plugin_id": plugin_id,
        "host": routes::host_metadata(),
        "connection": routes.connection(),
    }))
    .map_err(|error| fail(error.to_string()))?;
    context.settings = settings.cloned();
    Ok(context)
}

/// The optional capabilities a plugin's embedded manifest declares.
fn optional_capabilities(manifest: Option<&str>) -> Result<Vec<String>> {
    let Some(manifest) = manifest else {
        return Ok(Vec::new());
    };
    let manifest: bmux_toml::Value =
        bmux_toml::from_str(manifest).map_err(|error| fail(error.to_string()))?;
    Ok(manifest
        .get("optional_capabilities")
        .and_then(bmux_toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(bmux_toml::Value::as_str)
        .map(str::to_owned)
        .collect())
}

impl TestHost {
    /// An empty host in `mode`, declaring the host lifecycle and
    /// connections points.
    ///
    /// # Panics
    /// Never in practice: a fresh host declares the point once.
    #[must_use]
    pub fn new(mode: Mode) -> Self {
        let dir = fresh_dir::data_dir();
        let mut host = Self::over(mode, dir.path().to_path_buf(), false);
        host.owned_data_dir = Some(dir);
        host
    }

    /// An empty host on an existing installation data directory, kept when
    /// the host goes, with what its plugins stored: a host restarted on another
    /// one's data, say.
    ///
    /// # Panics
    /// Never in practice: a fresh host declares the point once.
    #[must_use]
    pub fn in_data_dir(mode: Mode, data_dir: std::path::PathBuf) -> Self {
        Self::over(mode, data_dir, true)
    }

    fn over(mode: Mode, data_dir: std::path::PathBuf, stores_files: bool) -> Self {
        // A simulation loads no library and starts no real bmux: nothing to keep digests of.
        #[cfg(not(feature = "simulator"))]
        bmux_test_tmp::share_executable_digests();
        let extensions = Arc::new(ExtensionPoints::new());
        bmux_plugin::host_lifecycle::declare(&extensions)
            .expect("a fresh host declares the lifecycle point once");
        bmux_plugin::host_connections::declare(&extensions)
            .expect("a fresh host declares the connections point once");
        Self {
            mode,
            runtime: PluginRuntimeScopeId::new(),
            bus: Arc::new(EventBus::new()),
            routes: Arc::new(Routes::new(data_dir.clone(), stores_files)),
            extensions,
            plugins: Vec::new(),
            provided: Vec::new(),
            ports: Vec::new(),
            settings: std::collections::BTreeMap::new(),
            data_dir,
            owned_data_dir: None,
            shutdown_steps: None,
            clock: None,
        }
    }

    /// Load plugins beside a real server: they publish on its event `bus` and contribute to the
    /// `extensions` it declared and consults, instead of ones of this host's own. Offer them
    /// its host ports as well ([`Self::host_port`]), before loading any. This declares the
    /// lifecycle point, as the program that runs a server does.
    ///
    /// # Errors
    /// The lifecycle point is already declared.
    pub fn on_server(
        mut self,
        bus: Arc<EventBus>,
        extensions: Arc<ExtensionPoints>,
    ) -> Result<Self> {
        bmux_plugin::host_lifecycle::declare(&extensions)?;
        self.bus = bus;
        self.extensions = extensions;
        Ok(self)
    }

    /// The services loaded plugins provide, for a server to route to this host.
    #[must_use]
    pub fn provided_services(&self) -> &[bmux_plugin_sdk::PluginService] {
        &self.provided
    }

    /// The host's event bus, which every loaded plugin's activation
    /// publishes on and subscribes to (a dynamic one over plug-rt): a test
    /// standing in for what else publishes on a host's bus uses it.
    #[must_use]
    pub fn bus(&self) -> Arc<EventBus> {
        Arc::clone(&self.bus)
    }

    /// Run the `rt::time` of plugins loaded afterwards on a virtual clock
    /// instead of the real one, in either mode: their `Instant::now()`
    /// stands still, and their sleeps, intervals and timeouts fire only when
    /// the test moves the clock with [`Self::advance`]. Everything the host
    /// and the test do keeps real time (call deadlines, teardown, the test's
    /// own waits).
    ///
    /// The clock is the activation scope's: plugin code reads it while the
    /// host polls it (activation, commands, services, extension calls) and
    /// in tasks it spawns through `rt::spawn`. A service the test calls
    /// through [`Self::client`]'s bundled direct path runs in the test's own
    /// task, outside any plugin scope; call it through [`Self::remote`] to
    /// put its handler on the clock. `switchy_async::time` used directly
    /// keeps the real clock in both modes.
    #[must_use]
    pub fn virtual_clock(mut self) -> Self {
        self.clock = Some(VirtualClock::new());
        self
    }

    /// The virtual clock, when [`Self::virtual_clock`] enabled it.
    #[must_use]
    pub const fn clock(&self) -> Option<&VirtualClock> {
        self.clock.as_ref()
    }

    fn virtual_clock_or_fail(&self) -> Result<&VirtualClock> {
        self.clock
            .as_ref()
            .ok_or_else(|| fail("the test host has no virtual clock (TestHost::virtual_clock)"))
    }

    /// Move the virtual clock forward by `duration` in one jump: every
    /// plugin timer whose deadline it reaches fires (in deadline order) and
    /// its task is woken; timers due at the same new time complete together.
    /// The woken tasks run afterwards, on the host's runtime: wait for what
    /// they do (an event, the next timer: [`Self::wait_for_timers`]), never
    /// for time.
    ///
    /// # Errors
    /// The host has no virtual clock.
    pub fn advance(&self, duration: std::time::Duration) -> Result<()> {
        self.virtual_clock_or_fail()?.advance(duration);
        Ok(())
    }

    /// Move the virtual clock to the earliest deadline a plugin timer waits
    /// for, firing it (and every timer due with it) as [`Self::advance`];
    /// returns how far the clock moved.
    ///
    /// # Errors
    /// The host has no virtual clock, or no plugin timer waits.
    pub fn advance_to_next_timer(&self) -> Result<std::time::Duration> {
        self.virtual_clock_or_fail()?
            .advance_to_next()
            .ok_or_else(|| fail("no plugin timer waits on the virtual clock"))
    }

    /// Wait until plugins wait on at least `count` timers of the virtual
    /// clock (sleeps, interval ticks or timeouts polled and not yet fired):
    /// a plugin reached the timer the test is about to fire.
    ///
    /// # Errors
    /// The host has no virtual clock.
    pub async fn wait_for_timers(&self, count: usize) -> Result<()> {
        self.virtual_clock_or_fail()?.wait_for_timers(count).await;
        Ok(())
    }

    /// This host's installation data directory (plugins' `data_dir`).
    #[must_use]
    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    /// Give plugin `plugin_id` these settings when it activates.
    #[must_use]
    pub fn settings(mut self, plugin_id: &str, settings: bmux_toml::Value) -> Self {
        self.settings.insert(plugin_id.to_owned(), settings);
        self
    }

    /// Accept admitted streams from plugins loaded afterwards, as a server
    /// does: `ingress` receives them, with their bindings. A bundled
    /// activation takes it from its host ports; a dynamic one reaches it
    /// through the host's stream admission service.
    #[must_use]
    pub fn stream_ingress(
        self,
        ingress: bmux_plugin::stream_admission::StreamIngressHandle,
    ) -> Self {
        self.host_port(Arc::new(move |_scope, capabilities| {
            bmux_plugin::stream_admission::offer(capabilities, ingress.clone()).map_err(|error| {
                bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: error.message,
                }
            })
        }))
    }

    /// Offer plugins loaded afterwards the host's wire-event `sink`, as a
    /// server does (see [`bmux_plugin::wire_events`]).
    #[must_use]
    pub fn wire_events(self, sink: Arc<dyn bmux_plugin_sdk::WireEventSink>) -> Self {
        self.host_port(Arc::new(move |_scope, capabilities| {
            bmux_plugin::wire_events::offer(capabilities, Arc::clone(&sink)).map_err(|error| {
                bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: error.message,
                }
            })
        }))
    }

    /// Offer plugins loaded afterwards the principals bound to connected
    /// clients, as a server does (see [`bmux_plugin::connection_principals`]).
    #[must_use]
    pub fn principals(self, lookup: bmux_plugin::connection_principals::PrincipalLookup) -> Self {
        self.host_port(Arc::new(move |_scope, capabilities| {
            bmux_plugin::connection_principals::offer(capabilities, Arc::clone(&lookup)).map_err(
                |error| bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: error.message,
                },
            )
        }))
    }

    /// Offer plugins loaded afterwards the capabilities negotiated with
    /// connected clients, as a server does (see
    /// [`bmux_plugin::connection_capabilities`]).
    #[must_use]
    pub fn connection_capabilities(
        self,
        lookup: bmux_plugin::connection_capabilities::CapabilitiesLookup,
    ) -> Self {
        self.host_port(Arc::new(move |_scope, capabilities| {
            bmux_plugin::connection_capabilities::offer(capabilities, Arc::clone(&lookup)).map_err(
                |error| bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: error.message,
                },
            )
        }))
    }

    /// Offer plugins loaded afterwards the host ports `binder` offers each
    /// activation (see [`bmux_plugin::host_ports`]), in either mode.
    #[must_use]
    pub fn host_port(mut self, binder: Arc<bmux_plugin::ActivationBinder>) -> Self {
        self.ports.push((None, binder));
        self
    }

    /// Offer the activations of plugin `plugin_id` loaded afterwards, and no
    /// other plugin's, the host ports `binder` offers, in either mode (as a
    /// server offers the recording bridge to the recording plugin alone).
    #[must_use]
    pub fn host_port_for(
        mut self,
        plugin_id: &str,
        binder: Arc<bmux_plugin::ActivationBinder>,
    ) -> Self {
        self.ports.push((Some(plugin_id.to_owned()), binder));
        self
    }

    /// Declare extension point `E`, as a host program does; plugins loaded
    /// afterwards may contribute to it. Contributions to points the host
    /// does not declare fail `load`.
    ///
    /// # Errors
    /// `E` is already declared.
    pub fn extension_point<E: ExtensionPoint>(self) -> Result<Self> {
        self.extensions.declare::<E>()?;
        Ok(self)
    }

    /// The contributions to a declared extension point: a sorted snapshot
    /// and a change stream; each entry calls its contributor's behavior
    /// across the packaging boundary.
    ///
    /// # Errors
    /// `E` is not declared.
    pub fn extensions<E: ExtensionPoint>(&self) -> Result<ExtensionSet<E>> {
        self.extensions.set::<E>().map_err(Into::into)
    }

    /// Tell the loaded plugins `client` connected, bound to `principal`, as
    /// a server does once a connection's handshake completes
    /// (`bmux.host.connections/v1`).
    ///
    /// # Errors
    /// The connections point is not declared.
    pub async fn connect(
        &self,
        client: switchy_uuid::Uuid,
        principal: switchy_uuid::Uuid,
    ) -> Result<()> {
        bmux_plugin::host_connections::Connections::new(&self.extensions)?
            .connected(client, principal)
            .await;
        Ok(())
    }

    /// Tell the loaded plugins `client`'s connection ended, as a server
    /// does.
    ///
    /// # Errors
    /// The connections point is not declared.
    pub async fn disconnect(&self, client: switchy_uuid::Uuid) -> Result<()> {
        bmux_plugin::host_connections::Connections::new(&self.extensions)?
            .disconnected(client)
            .await;
        Ok(())
    }

    /// The host's directories (configuration, runtime, state), as every
    /// activation and command in this host receives them.
    #[must_use]
    pub fn connection(&self) -> bmux_plugin_sdk::HostConnectionInfo {
        self.routes.connection()
    }

    /// The packaging mode of this host's plugins.
    #[must_use]
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    /// The deadline every host-service call reached this host with, in
    /// arrival order: what a plugin's calls carry across the packaging
    /// boundary (in-process when bundled, the native ABI as a dylib).
    #[must_use]
    pub fn host_call_deadlines(&self) -> Vec<HostCallDeadline> {
        self.routes.deadlines()
    }

    /// Serve the interface `I` from `provider` in the test (a fake provider
    /// of a dependency), reached through its checked adapter in both modes.
    ///
    /// # Errors
    /// Another provider already serves `I`.
    pub fn fake<I: ?Sized + Provides<P>, P: Send + Sync + 'static>(
        self,
        provider: P,
    ) -> Result<Self> {
        self.routes
            .add_fake(I::portable(Arc::new(provider), author::Call::detached()))?;
        Ok(self)
    }

    /// Load and activate one plugin crate in this host's mode. Providers it
    /// serves become routable before its activation runs.
    ///
    /// # Errors
    /// Packaging, loading, creation or activation failed.
    pub async fn load(mut self, plugin: PluginCrate) -> Result<Self> {
        let artifact = match self.mode {
            Mode::Bundled => Arc::new(DefinitionArtifact::from_definition(plugin.definition())),
            Mode::Dylib => package::dylib_artifact(plugin.manifest())?,
        };
        let metadata = artifact.metadata().clone();
        let declarations = plugin.definition().declarations()?;
        let required = &metadata.required_capabilities;
        let execution = self.clock.clone().map_or_else(
            || artifact.create(self.runtime, ComponentRole::Backend, required),
            |clock| artifact.create_on_clock(self.runtime, ComponentRole::Backend, required, clock),
        )?;
        execution.bind_event_bus(&self.bus)?;
        // What it requires (optional requirements included, as a server
        // grants them), plus what it provides itself.
        let granted: std::collections::BTreeSet<String> = metadata
            .required_capabilities
            .iter()
            .cloned()
            .chain(optional_capabilities(metadata.manifest_toml.as_deref())?)
            .chain(
                declarations
                    .services
                    .iter()
                    .map(|service| service.capability.as_str().to_owned()),
            )
            .collect();
        execution.bind_host_dispatch(Arc::new(Dispatch {
            caller: metadata.plugin_id.clone(),
            granted: granted.clone(),
            routes: Arc::clone(&self.routes),
            client: None,
            parent: None,
        }))?;
        self.routes.add_plugin(
            &metadata.plugin_id,
            &execution,
            &declarations.services,
            granted,
        )?;
        self.provided.extend(declarations.services.iter().cloned());
        for (plugin, ports) in &self.ports {
            if plugin
                .as_deref()
                .is_none_or(|plugin| plugin == metadata.plugin_id)
            {
                execution.bind_activation_binder(Arc::clone(ports))?;
            }
        }
        // The plugin owns the extension points under its id, as in a server.
        execution.bind_activation_binder(bmux_plugin::owned_extensions::binder(
            Arc::clone(&self.extensions),
            metadata.plugin_id.clone(),
        ))?;
        self.extensions.adopt_owner(&metadata.plugin_id);
        let id = execution.begin_activation(
            lifecycle(
                &metadata.plugin_id,
                &self.routes,
                self.settings.get(&metadata.plugin_id),
            )?,
            PluginConcurrencyConfig::Concurrent,
        )?;
        match settle(&execution, id).await? {
            NativeOutcome::Unit => {}
            NativeOutcome::Error { message, .. } => {
                return Err(fail(format!(
                    "activating '{}': {message}",
                    metadata.plugin_id
                )));
            }
            other => return Err(fail(format!("unexpected activation outcome {other:?}"))),
        }
        let typed = match self.mode {
            Mode::Bundled => Some(Self::typed_registry(
                &execution,
                &metadata.plugin_id,
                &self.routes,
            )?),
            Mode::Dylib => None,
        };
        let id = execution.begin(NativeOperation::Registrations)?;
        let registrations = match settle(&execution, id).await? {
            NativeOutcome::Registrations(registrations) => registrations,
            NativeOutcome::Error { message, .. } => return Err(fail(message)),
            other => return Err(fail(format!("unexpected registrations {other:?}"))),
        };
        let invoker: Arc<dyn ExtensionInvoker> = Arc::new(Invoker(Arc::downgrade(&execution)));
        self.plugins.push(Loaded {
            id: metadata.plugin_id.clone(),
            manifest: metadata.manifest_toml.clone(),
            execution,
            typed,
        });
        self.extensions
            .contribute_registrations(&metadata.plugin_id, &registrations, &invoker)?;
        Ok(self)
    }

    fn typed_registry(
        execution: &LoadedExecution,
        plugin_id: &str,
        routes: &Routes,
    ) -> Result<TypedServiceRegistry> {
        let host = routes::host_metadata();
        let connection = routes.connection();
        let settings = std::collections::BTreeMap::new();
        execution
            .collect_typed_services(bmux_plugin_sdk::TypedServiceRegistrationContext {
                plugin_id,
                host_service_port: None,
                host_kernel_bridge: None,
                required_capabilities: &[],
                provided_capabilities: &[],
                services: &[],
                available_capabilities: &[],
                enabled_plugins: &[],
                plugin_search_roots: &[],
                host: &host,
                connection: &connection,
                plugin_settings_map: &settings,
            })
            .map_err(Into::into)
    }

    /// The manifest loaded plugin `plugin_id` declares: the bundled
    /// definition's, or the one embedded in (and published from) its dylib.
    #[must_use]
    pub fn manifest(&self, plugin_id: &str) -> Option<&str> {
        self.plugins
            .iter()
            .find(|plugin| plugin.id == plugin_id)
            .and_then(|plugin| plugin.manifest.as_deref())
    }

    /// Host services for calls the test makes: attributed to
    /// [`TEST_CALLER`], with every capability, and subscriptions on the
    /// host bus.
    #[must_use]
    pub fn services(&self) -> PluginHostServices {
        let routes = Arc::clone(&self.routes);
        let streams = Arc::clone(&self.routes);
        let bus = Arc::clone(&self.bus);
        PluginHostServices::new(|request| {
            Err(routes::failure(format!(
                "the test host serves '{}' asynchronously only",
                request.interface
            )))
        })
        .with_async(move |request| routes.call(TEST_CALLER, None, request))
        .with_async_streaming(move |request, stream| {
            streams.stream(TEST_CALLER, None, request, stream)
        })
        .with_event_subscriptions(move |kind, state| {
            bmux_plugin::subscribe_event_payloads(&bus, kind, state)
        })
    }

    /// Host services for calls the test makes on behalf of the connected
    /// client `client`: as [`Self::services`], with the calls attributed to
    /// that client, as the server attributes calls arriving on a client's
    /// connection (providers read it as `Call::caller_client_id`).
    #[must_use]
    pub fn services_as_client(&self, client: switchy_uuid::Uuid) -> PluginHostServices {
        self.services_from(TEST_CALLER, Some(client))
    }

    fn services_from(
        &self,
        caller: &'static str,
        client: Option<switchy_uuid::Uuid>,
    ) -> PluginHostServices {
        let routes = Arc::clone(&self.routes);
        PluginHostServices::new(|request| {
            Err(routes::failure(format!(
                "the test host serves '{}' asynchronously only",
                request.interface
            )))
        })
        .with_async(move |request| routes.call_from(caller, client, None, request))
    }

    /// A typed client through the host whose calls are attributed to the
    /// connected client `client` ([`Self::services_as_client`]).
    #[must_use]
    pub fn remote_as_client<C: ServiceClient>(&self, client: switchy_uuid::Uuid) -> C {
        C::connect(self.services_as_client(client))
    }

    /// A typed client through the host for the person who uses it: no plugin
    /// makes its calls.
    #[must_use]
    pub fn remote_as_person<C: ServiceClient>(&self) -> C {
        C::connect(self.services_from(bmux_plugin_sdk::HOST_CALLER, None))
    }

    /// A typed client for a provided interface. Bundled: the provider's
    /// registered handle, called directly with no serialization. Dylib:
    /// checked frames through the host, as any consumer.
    #[must_use]
    pub fn client<C: ServiceClient>(&self) -> C {
        let descriptor = C::DESCRIPTOR;
        let direct = self.plugins.iter().find_map(|plugin| {
            let handle = plugin.typed.as_ref()?.get(
                &bmux_plugin_sdk::HostScope::new(descriptor.capability.as_str()).ok()?,
                descriptor.kind,
                descriptor.interface_id.as_str(),
            )?;
            C::direct(handle).ok()
        });
        direct.unwrap_or_else(|| self.remote())
    }

    /// A typed client through the host in either mode (checked frames).
    #[must_use]
    pub fn remote<C: ServiceClient>(&self) -> C {
        C::connect(self.services())
    }

    /// A typed events client over the host bus.
    #[must_use]
    pub fn events<C: EventClient>(&self) -> C {
        C::connect(self.services())
    }

    /// Record contract events `E` from the host bus from now on (a state
    /// channel yields its current value first). The channel must exist: its
    /// publisher declared `emits::<E>()` and is loaded.
    ///
    /// # Errors
    /// The channel is not registered.
    pub fn subscribe<E: ContractEvent + serde::de::DeserializeOwned>(
        &self,
    ) -> author::Result<Subscription<E>> {
        author::subscribe(&self.services(), &E::KIND, E::DELIVERY)
    }

    fn plugin(&self, plugin_id: &str) -> Result<&Loaded> {
        self.plugins
            .iter()
            .find(|plugin| plugin.id == plugin_id)
            .ok_or_else(|| fail(format!("plugin '{plugin_id}' is not loaded")))
    }

    /// Run one plugin command with CLI-style arguments; returns its exit code.
    ///
    /// # Errors
    /// The plugin is not loaded or the command failed.
    pub async fn command(&self, plugin_id: &str, command: &str, arguments: &[&str]) -> Result<i32> {
        self.run_command(
            plugin_id,
            command,
            arguments,
            bmux_plugin_sdk::NativeCommandInvocationSource::default(),
        )
        .await
    }

    /// Run one plugin command as a standalone CLI invocation does
    /// (`bmux <plugin> <command>`): the command may own the terminal and
    /// print. Returns its exit code.
    ///
    /// # Errors
    /// The plugin is not loaded or the command failed.
    pub async fn cli_command(
        &self,
        plugin_id: &str,
        command: &str,
        arguments: &[&str],
    ) -> Result<i32> {
        self.run_command(
            plugin_id,
            command,
            arguments,
            bmux_plugin_sdk::NativeCommandInvocationSource::Cli,
        )
        .await
    }

    async fn run_command(
        &self,
        plugin_id: &str,
        command: &str,
        arguments: &[&str],
        invocation_source: bmux_plugin_sdk::NativeCommandInvocationSource,
    ) -> Result<i32> {
        self.plugin(plugin_id)?;
        let context = routes::command_context(
            plugin_id,
            command,
            arguments
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect(),
            invocation_source,
            self.routes.connection(),
        );
        match self.routes.run_command(plugin_id, context, None).await? {
            NativeOutcome::Command(outcome) => match outcome.error {
                Some(error) => Err(author::Error::new(outcome.exit_code, error)),
                None => Ok(outcome.exit_code),
            },
            NativeOutcome::Error { message, .. } => Err(fail(message)),
            other => Err(fail(format!("unexpected command outcome {other:?}"))),
        }
    }

    /// Every call the loaded plugins made through the host so far, in
    /// order, as the host attributed each one.
    ///
    /// # Errors
    /// The host's routes are poisoned.
    pub fn calls(&self) -> Result<Vec<CallRecord>> {
        Ok(self.routes.calls()?)
    }

    /// Start the host as a server does once its plugins are active: run
    /// every plugin's host lifecycle startup step (`bmux.host.lifecycle/v1`)
    /// and register its shutdown step, which [`TestHost::shutdown`] runs
    /// before deactivating plugins.
    ///
    /// # Errors
    /// Already started, or a startup step failed (named with its plugin).
    pub async fn start(mut self) -> Result<Self> {
        if self.shutdown_steps.is_some() {
            return Err(fail("the test host already started"));
        }
        let startup = bmux_plugin_runtime::startup::StartupRegistry::default();
        let shutdown = bmux_plugin_runtime::shutdown::ShutdownRegistry::default();
        bmux_plugin::host_lifecycle::register(&self.extensions, &startup, &shutdown)?;
        self.shutdown_steps = Some(shutdown);
        let failures = startup.run().await;
        if failures.is_empty() {
            Ok(self)
        } else {
            Err(fail(format!("startup failed: {}", failures.join("; "))))
        }
    }

    /// Run the plugins' shutdown steps (after [`TestHost::start`]), then
    /// deactivate and destroy every plugin in reverse load order, draining
    /// the tasks their activations own.
    ///
    /// # Errors
    /// A shutdown step failed, or teardown failed or left activation-owned
    /// work behind.
    pub async fn shutdown(mut self) -> Result<()> {
        if let Some(steps) = self.shutdown_steps.take() {
            steps
                .run()
                .await
                .map_err(|error| fail(format!("shutdown steps failed: {error}")))?;
        }
        while let Some(plugin) = self.plugins.pop() {
            self.extensions.withdraw(&plugin.id);
            let execution = &plugin.execution;
            execution.cancel_background_tasks()?;
            execution.drain_background_tasks().await?;
            let id = execution
                .begin_deactivation(lifecycle(
                    &plugin.id,
                    &self.routes,
                    self.settings.get(&plugin.id),
                )?)
                .await?;
            settle(execution, id)
                .await
                .map_err(|error| fail(format!("deactivating '{}': {error}", plugin.id)))?;
            execution.destroy().await?;
            let leftover = execution.pending_background_work();
            if !leftover.is_empty() {
                return Err(fail(format!(
                    "'{}' left activation work behind: {leftover:?}",
                    plugin.id
                )));
            }
        }
        Ok(())
    }

    /// Plugin ids in load order.
    #[must_use]
    pub fn plugins(&self) -> Vec<&str> {
        self.plugins
            .iter()
            .map(|plugin| plugin.id.as_str())
            .collect()
    }
}

/// Calls a loaded instance's contribution behavior through its extension
/// port (in process or across the dylib boundary).
struct Invoker(std::sync::Weak<LoadedExecution>);

impl ExtensionInvoker for Invoker {
    fn invoke(
        &self,
        extension_point: &str,
        payload: Vec<u8>,
    ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        let execution = self.0.upgrade();
        let contract = extension_point.to_owned();
        Box::pin(async move {
            let execution =
                execution.ok_or_else(|| routes::failure("the contributing instance is gone"))?;
            let id = execution.begin(NativeOperation::Extension {
                invocation_id: PluginInvocationId::new(),
                contract,
                payload,
            })?;
            match settle(&execution, id).await? {
                NativeOutcome::Bytes(bytes) => Ok(bytes),
                NativeOutcome::Error { message, .. } => Err(routes::failure(message)),
                other => Err(routes::failure(format!(
                    "unexpected extension outcome {other:?}"
                ))),
            }
        })
    }
}
