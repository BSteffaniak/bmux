//! A machine of the cluster: a disk of its own and, while it is up, a real server with the
//! plugins that make it a member.

use std::{future::Future, time::Duration};

use bmux_ipc::{InvokeServiceKind, IpcEndpoint};
use bmux_plugin_sdk::{HostServiceOwnedRequest, ServiceKind, author::ServiceClient};
use bmux_plugin_test::{Mode, TestHost};
use bmux_server::BmuxServer;
use remote::program::{Program, SETTLE, Unfinished};
use switchy_async::{sync::oneshot, time::timeout};
use switchy_fs::simulator::{CrashPolicy, Filesystem, with_filesystem};
use switchy_thread::sync::{Arc, Mutex, PoisonError};

/// Where the plugins keep what they keep.
const DATA: &str = "/state/plugins";
const RUNTIME: &str = "/run/bmux";
const CLUSTER: &str = "bmux.cluster";

/// Why something asked of a machine did not happen.
#[derive(Debug, Clone)]
pub enum AskError {
    /// Its server ended first: whether it happened is unknown.
    Ended,
    /// It refused, failed or took too long.
    Failed(String),
}

impl std::fmt::Display for AskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ended => f.write_str("the server ended"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

/// A machine's running server.
#[derive(Clone)]
pub struct Bmux {
    node: &'static str,
    disk: Arc<Filesystem>,
    server: BmuxServer,
    /// Its accept loop, which ends once a stopping server answered what it accepted.
    serving: Arc<Mutex<Option<Serving>>>,
    program: Program,
    plugins: Arc<TestHost>,
}

type Serving = switchy_async::task::JoinHandle<Result<(), String>>;

/// A new disk, with the directories every machine has.
///
/// # Errors
///
/// * If they cannot be made
pub fn new_disk() -> std::io::Result<Arc<Filesystem>> {
    let disk = Arc::new(Filesystem::new());
    with_filesystem(&disk, || {
        switchy_fs::sync::create_dir_all("/run")?;
        switchy_fs::sync::create_dir_all("/state")?;
        switchy_fs::sync::sync_directory("/")
    })?;
    Ok(disk)
}

impl Bmux {
    /// Start one on `node`, once it accepts clients.
    ///
    /// # Errors
    ///
    /// * What kept it from starting
    pub async fn start(node: &'static str, disk: &Arc<Filesystem>) -> Result<Self, String> {
        let program = Program::on_disk(node, Arc::clone(disk));
        // Of its own machine, which the simulated sockets do not tell apart.
        let socket = format!("{RUNTIME}/{node}.sock");
        let server = program.enter(|| {
            // As the process that owns the endpoint does: what a dead server left goes first.
            let _ = switchy_fs::sync::remove_file(&socket);
            BmuxServer::new(IpcEndpoint::unix_socket(&socket))
        });
        let host = server.clone();
        let plugins = timeout(SETTLE, program.run(async move { load(&host).await }))
            .await
            .map_err(|_| "the plugins never loaded".to_owned())?
            .map_err(|error| error.to_string())??;
        let (ready, is_ready) = oneshot::channel();
        let accepting = server.clone();
        let running = program.clone();
        let serving = switchy_async::task::spawn(async move {
            running
                .run(async move { accepting.run_with_readiness(ready).await })
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| format!("{error:#}"))
        });
        match timeout(SETTLE, is_ready).await {
            Ok(Ok(Ok(()))) => Ok(Self {
                node,
                disk: Arc::clone(disk),
                server,
                serving: Arc::new(Mutex::new(Some(serving))),
                program,
                plugins,
            }),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err("the server ended before it was ready".to_owned()),
            Err(_) => Err("the server was never ready".to_owned()),
        }
    }

    /// Run `work` in it, for at most `limit`.
    async fn run<T: Send + 'static>(
        &self,
        limit: Duration,
        work: impl Future<Output = Result<T, String>> + Send + 'static,
    ) -> Result<T, AskError> {
        match timeout(limit, self.program.run(work)).await {
            _ if self.program.has_ended() => Err(AskError::Ended),
            Ok(Ok(Ok(answer))) => Ok(answer),
            Ok(Ok(Err(error))) => Err(AskError::Failed(error)),
            Ok(Err(error @ Unfinished::Panicked(_))) => Err(AskError::Failed(error.to_string())),
            Ok(Err(Unfinished::Ended)) => Err(AskError::Ended),
            Err(_) => Err(AskError::Failed("no answer in time".to_owned())),
        }
    }

    /// Call one of its services, as its owner does.
    ///
    /// # Errors
    ///
    /// * If its server ended first, or refused
    pub async fn ask<C: ServiceClient, T, F>(
        &self,
        limit: Duration,
        ask: impl FnOnce(C) -> F,
    ) -> Result<T, AskError>
    where
        T: Send + 'static,
        F: Future<Output = bmux_plugin_sdk::author::Result<T>> + Send + 'static,
    {
        let asked = ask(self.plugins.remote());
        self.run(limit, async move {
            asked.await.map_err(|error| error.to_string())
        })
        .await
    }

    /// Run `bmux cluster ...` on it.
    ///
    /// # Errors
    ///
    /// * If its server ended first, or the command failed
    pub async fn command(
        &self,
        limit: Duration,
        command: &'static str,
        arguments: Vec<String>,
    ) -> Result<(), AskError> {
        // The command goes with the server that serves it.
        let plugins = Arc::downgrade(&self.plugins);
        self.run(limit, async move {
            let plugins = plugins.upgrade().ok_or("the server stopped")?;
            let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
            match plugins.cli_command(CLUSTER, command, &arguments).await {
                Ok(0) => Ok(()),
                Ok(code) => Err(format!("{command} exited with {code}")),
                Err(error) => Err(format!("{command}: {error}")),
            }
        })
        .await
    }

    /// The invite `cluster invite` printed last, if one was not taken yet.
    #[must_use]
    pub fn invite(&self) -> Option<String> {
        self.program
            .enter(bmux_cluster_plugin::simulator::take_invites)
            .pop()
    }

    /// End it where it is, alone or with its machine's power.
    ///
    /// # Errors
    ///
    /// * If the machine cannot come back
    pub fn crash(self, power: bool) -> std::io::Result<()> {
        let Self {
            node,
            disk,
            server,
            program,
            plugins,
            ..
        } = self;
        // Its sockets close without a word to anyone.
        switchy_network::node_down(node);
        program.end();
        program.enter(|| drop((plugins, server)));
        disk.crash(&if power {
            CrashPolicy::power_loss()
        } else {
            CrashPolicy::process_crash()
        });
        with_filesystem(&disk, || {
            if power && switchy_fs::exists(RUNTIME) {
                switchy_fs::sync::remove_dir_all(RUNTIME)?;
            }
            Ok::<_, std::io::Error>(())
        })?;
        switchy_network::node_up(node);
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
            serving,
            program,
            plugins,
            ..
        } = self;
        server.request_shutdown();
        // The requests it accepted finish first, as the plugins serve them.
        let serving = serving
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(serving) = serving {
            timeout(SETTLE, serving)
                .await
                .map_err(|_| "the server never stopped".to_owned())?
                .map_err(|error| error.to_string())??;
        }
        let plugins =
            Arc::try_unwrap(plugins).map_err(|_| "a call still holds the plugins".to_owned())?;
        let stopped = timeout(
            SETTLE,
            program.run(async move { plugins.shutdown().await.map_err(|error| error.to_string()) }),
        )
        .await;
        program.end();
        program.enter(|| drop(server));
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
        bmux_cluster_plugin::plugin_crate(),
    ] {
        host = host.load(plugin).await.map_err(|error| error.to_string())?;
    }
    let host = Arc::new(host.start().await.map_err(|error| error.to_string())?);
    route(server, &host).map_err(|error| error.to_string())?;
    Ok(host)
}

/// Route other machines' calls to what the plugins provide, each made for the client that sent
/// it and only as its service allows.
fn route(server: &BmuxServer, host: &Arc<TestHost>) -> Result<(), String> {
    for service in host.provided_services() {
        let kind = match service.kind {
            ServiceKind::Command => InvokeServiceKind::Command,
            ServiceKind::Query => InvokeServiceKind::Query,
            ServiceKind::Event => continue,
        };
        let (to, service_kind) = (Arc::downgrade(host), service.kind);
        server
            .register_checked_service_handler_with_metadata(
                service.capability.as_str(),
                kind,
                service.interface_id.as_str(),
                "*",
                move |route, context, payload| {
                    let to = to.clone();
                    async move {
                        let services = to
                            .upgrade()
                            .ok_or_else(|| std::io::Error::other("the plugins are gone"))?
                            .services_as_client(context.client_id().0);
                        let answer = services
                            .call_service_async(HostServiceOwnedRequest::new(
                                route.capability,
                                service_kind,
                                route.interface_id,
                                route.operation,
                                payload,
                            ))
                            .await
                            .map_err(|error| std::io::Error::other(error.to_string()))?;
                        Ok(answer.into())
                    }
                },
            )
            .map_err(|error| format!("{error:#}"))?;
        server
            .declare_service_access(service)
            .map_err(|error| format!("{error:#}"))?;
    }
    Ok(())
}
