//! The host: a real server with the plugins that let devices on other machines use it.

use std::collections::{BTreeMap, BTreeSet};

use bmux_connections_plugin_api::{hosting_admin_state, hosting_commands};
use bmux_ipc::{InvokeServiceKind, IpcEndpoint};
use bmux_plugin_sdk::{HostScope, PluginService, RouteAccess, ServiceKind};
use bmux_plugin_test::{Mode, TestHost};
use bmux_server::BmuxServer;
use switchy_async::{sync::oneshot, time::timeout};
use switchy_fs::simulator::CrashPolicy;
use switchy_thread::sync::{Arc, Mutex, PoisonError};

use crate::program::{Program, SETTLE, Unfinished};

/// The host's machine.
pub const NODE: &str = "desktop";
/// The service devices call.
pub const CAPABILITY: &str = "simulation.notes";
pub const INTERFACE: &str = "simulation-notes/v1";
/// What a view-only device may call.
pub const READ: &str = "read";
/// What it may not.
pub const WRITE: &str = "write";

/// Where the plugins keep what they keep.
const DATA: &str = "/state/plugins";
const RUNTIME: &str = "/run/bmux";
const SOCKET: &str = "/run/bmux/server.sock";

/// The notes written, across servers: what remote calls did.
pub type Notes = Arc<Mutex<BTreeSet<Vec<u8>>>>;

/// A running server.
#[derive(Clone)]
pub struct Host {
    server: BmuxServer,
    program: Program,
    plugins: Arc<TestHost>,
}

/// Why something asked of the host's owner did not happen.
#[derive(Debug)]
pub enum OwnerError {
    /// The server ended first: whether it happened is unknown.
    Ended,
    /// The server refused, or failed.
    Failed(String),
}

impl Host {
    /// Start one, once it accepts clients.
    ///
    /// # Errors
    ///
    /// * What kept it from starting
    pub async fn start(notes: &Notes) -> Result<Self, String> {
        // As the process that owns the endpoint does: what a dead server left goes first.
        let _ = switchy_fs::sync::remove_file(SOCKET);
        let server = BmuxServer::new(IpcEndpoint::unix_socket(SOCKET));
        serve_notes(&server, notes).map_err(|error| format!("{error:#}"))?;
        let program = Program::on(NODE);
        let host = server.clone();
        let plugins = timeout(SETTLE, program.run(async move { load(&host).await }))
            .await
            .map_err(|_| "the plugins never loaded".to_owned())?
            .map_err(|error| error.to_string())??;
        let (ready, is_ready) = oneshot::channel();
        let accepting = server.clone();
        let running = program.clone();
        drop(switchy_async::task::spawn(async move {
            running
                .run(async move { accepting.run_with_readiness(ready).await })
                .await
        }));
        match timeout(SETTLE, is_ready).await {
            Ok(Ok(Ok(()))) => Ok(Self {
                server,
                program,
                plugins,
            }),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err("the server ended before it was ready".to_owned()),
            Err(_) => Err("the server was never ready".to_owned()),
        }
    }

    /// Ask the host's owner for something, as its command line does.
    ///
    /// # Errors
    ///
    /// * If the server ended first, or refused
    pub async fn owner<T, F>(
        &self,
        ask: impl FnOnce(hosting_commands::v1::Client, hosting_admin_state::v1::Client) -> F,
    ) -> Result<T, OwnerError>
    where
        T: Send + 'static,
        F: Future<Output = bmux_plugin_sdk::author::Result<T>> + Send + 'static,
    {
        let asked = ask(self.plugins.remote_as_person(), self.plugins.remote());
        match self.program.run(asked).await {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(_)) | Err(_) if self.program.has_ended() => Err(OwnerError::Ended),
            Ok(Err(error)) => Err(OwnerError::Failed(error.to_string())),
            Err(error @ Unfinished::Panicked(_)) => Err(OwnerError::Failed(error.to_string())),
            Err(Unfinished::Ended) => Err(OwnerError::Ended),
        }
    }

    /// End it where it is, alone or with its machine's power.
    ///
    /// # Errors
    ///
    /// * If the machine cannot come back
    pub fn crash(self, power: bool) -> std::io::Result<()> {
        // Its sockets close without a word to anyone.
        switchy_network::node_down(NODE);
        let Self {
            server,
            program,
            plugins,
        } = self;
        program.end();
        program.enter(|| drop((plugins, server)));
        // With its power, or by the service manager that sees it die.
        switchy_pty::simulator::kill_all();
        let policy = if power {
            CrashPolicy::power_loss()
        } else {
            CrashPolicy::process_crash()
        };
        switchy_fs::simulator::current_filesystem().crash(&policy);
        if power && switchy_fs::exists(RUNTIME) {
            switchy_fs::sync::remove_dir_all(RUNTIME)?;
        }
        switchy_network::node_up(NODE);
        Ok(())
    }

    /// Ask it to stop, and wait until it has.
    ///
    /// # Errors
    ///
    /// * If it does not
    pub async fn stop(self) -> Result<(), String> {
        let Self {
            server,
            program,
            plugins,
        } = self;
        server.request_shutdown();
        let plugins =
            Arc::try_unwrap(plugins).map_err(|_| "a call still holds the plugins".to_owned())?;
        let stopped = timeout(
            SETTLE,
            program.run(async move { plugins.shutdown().await.map_err(|error| error.to_string()) }),
        )
        .await;
        program.end();
        stopped
            .map_err(|_| "the plugins never stopped".to_owned())?
            .map_err(|error| error.to_string())?
    }
}

/// Load the plugins, as a server program does before it accepts clients.
async fn load(server: &BmuxServer) -> Result<Arc<TestHost>, String> {
    let mut host = TestHost::in_data_dir(Mode::Bundled, DATA.into())
        .on_server(server.plugin_event_bus(), server.extension_points())
        .map_err(|error| error.to_string())?
        .host_port(server.host_port_binder());
    for plugin in [
        bmux_permissions_plugin::plugin_crate(),
        bmux_connections_plugin::plugin_crate(),
    ] {
        host = host.load(plugin).await.map_err(|error| error.to_string())?;
    }
    Ok(Arc::new(
        host.start().await.map_err(|error| error.to_string())?,
    ))
}

/// What devices call: a note is written before its call is answered.
fn serve_notes(server: &BmuxServer, notes: &Notes) -> bmux_error::Result<()> {
    for (operation, kind, service_kind, access) in [
        (
            READ,
            InvokeServiceKind::Query,
            ServiceKind::Query,
            RouteAccess::Observe,
        ),
        (
            WRITE,
            InvokeServiceKind::Command,
            ServiceKind::Command,
            RouteAccess::Input,
        ),
    ] {
        let notes = Arc::clone(notes);
        server.register_service_handler(
            CAPABILITY,
            kind,
            INTERFACE,
            operation,
            move |_route, _context, note| {
                let notes = Arc::clone(&notes);
                async move {
                    if operation == WRITE {
                        notes
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(note.clone());
                    }
                    Ok(note)
                }
            },
        )?;
        server.declare_service_access(&PluginService {
            capability: HostScope::new(CAPABILITY)?,
            kind: service_kind,
            interface_id: INTERFACE.to_owned(),
            concurrency: None,
            reentrant_operations: BTreeSet::new(),
            access: Some(access),
            operation_access: BTreeMap::new(),
        })?;
    }
    Ok(())
}

/// Set up the machine: its directories, and the environment its programs start with.
///
/// # Errors
///
/// * If the directories cannot be made
pub fn prepare_machine() -> std::io::Result<()> {
    switchy_env::simulator::isolate(
        [
            ("BMUX_CONFIG_DIR", "/etc/bmux"),
            ("BMUX_DATA_DIR", "/state/data"),
            ("BMUX_LOG_DIR", "/state/logs"),
            ("BMUX_RUNTIME_DIR", RUNTIME),
            ("BMUX_STATE_DIR", "/state/bmux"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    switchy_fs::sync::create_dir_all("/run")?;
    switchy_fs::sync::create_dir_all("/state")?;
    switchy_fs::sync::sync_directory("/")
}
