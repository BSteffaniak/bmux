//! The simulated machine's server: a real `BmuxServer` on an executor of its own, as a server
//! process has, serving one journal.

use std::{path::Path, time::Duration};

use bmux_ipc::{InvokeServiceKind, IpcEndpoint};
use bmux_plugin_test::TestHost;
use bmux_server::BmuxServer;
use switchy_async::{runtime::Runtime, sync::oneshot, task::JoinHandle};
use switchy_thread::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
};

use crate::panes;

/// The journal's capability, interface and operations.
pub const CAPABILITY: &str = "simulation.journal";
pub const INTERFACE: &str = "simulation-journal/v1";
pub const APPEND: &str = "append";
pub const READ: &str = "read";

/// What outlasts a power cut.
const STATE: &str = "/state";
/// Where the journal is kept, across servers.
pub const JOURNAL: &str = "/state/journal";
/// The socket's private directory, which the server makes.
const RUNTIME: &str = "/run/bmux";
const SOCKET: &str = "/run/bmux/server.sock";
const PIPE: &str = r"\\.\pipe\bmux-simulation";

/// How long a server may take to be ready or to stop.
pub const SETTLE: Duration = Duration::from_mins(2);

/// The endpoint servers of this run use.
#[must_use]
pub fn endpoint(windows: bool) -> IpcEndpoint {
    if windows {
        IpcEndpoint::windows_named_pipe(PIPE)
    } else {
        IpcEndpoint::unix_socket(SOCKET)
    }
}

/// A running server process.
pub struct Process {
    server: BmuxServer,
    runtime: Runtime,
    running: JoinHandle<Result<(), String>>,
    plugins: Option<Arc<TestHost>>,
    /// Ends the task that drives the executor.
    stop: Arc<AtomicBool>,
}

impl Process {
    /// Start a server on `endpoint`, once it reports ready.
    ///
    /// # Errors
    ///
    /// * What kept it from starting
    pub async fn start(endpoint: &IpcEndpoint, with_panes: bool) -> Result<Self, String> {
        if let IpcEndpoint::UnixSocket(path) = endpoint {
            // As the process that owns the endpoint does: what a dead server left goes first.
            let _ = switchy_fs::sync::remove_file(path);
        }
        let server = BmuxServer::new(endpoint.clone());
        serve_journal(&server).map_err(|error| format!("{error:#}"))?;
        let runtime = Runtime::new();
        let stop = Arc::new(AtomicBool::new(false));
        let (pumped, stopped) = (runtime.clone(), Arc::clone(&stop));
        // On the run's executor, not the server's: it is the server's processor.
        drop(switchy_async::task::spawn(async move {
            while !stopped.load(Ordering::SeqCst) && !pumped.is_shut_down() {
                pumped.tick();
                switchy_async::task::yield_now().await;
            }
        }));
        // On the server's executor, where what they spawn then lives.
        let plugins = if with_panes {
            let host = server.clone();
            let loading = runtime
                .handle()
                .spawn(async move { panes::load(&host).await });
            match switchy_async::time::timeout(SETTLE, loading).await {
                Ok(Ok(loaded)) => Some(loaded?),
                Ok(Err(error)) => return Err(format!("the plugins panicked: {error}")),
                Err(_) => return Err("the plugins never loaded".to_string()),
            }
        } else {
            None
        };
        let (ready, is_ready) = oneshot::channel();
        let accepting = server.clone();
        let running = runtime.handle().spawn(async move {
            accepting
                .run_with_readiness(ready)
                .await
                .map_err(|error| format!("{error:#}"))
        });
        let process = Self {
            server,
            runtime,
            running,
            plugins,
            stop,
        };
        match switchy_async::time::timeout(SETTLE, is_ready).await {
            Ok(Ok(Ok(()))) => Ok(process),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err("the server ended before it was ready".to_string()),
            Err(_) => Err("the server was never ready".to_string()),
        }
    }

    /// Whether its accept loop still runs.
    #[must_use]
    pub fn is_running(&self) -> bool {
        !self.running.is_finished()
    }

    /// Die where it is, as a killed process does: its tasks stop and its connections close.
    pub fn crash(self) {
        self.runtime.shutdown_now();
        self.stop.store(true, Ordering::SeqCst);
        bmux_playbook_plugin::simulation::killed(|| drop(self.plugins));
        drop(self.server);
        panes::close_terminals();
        switchy_pty::simulator::close_pipes();
        close_files();
    }

    /// Ask it to stop, and wait until it has.
    ///
    /// # Errors
    ///
    /// * What it failed with, or that it did not stop
    pub async fn stop(mut self) -> Result<(), String> {
        self.server.request_shutdown();
        let ended = switchy_async::time::timeout(SETTLE, &mut self.running).await;
        // However that goes, the process ends then.
        let unloaded = if let Some(plugins) = self.plugins.take() {
            let unloading = self
                .runtime
                .handle()
                .spawn(async move { panes::unload(plugins).await });
            match switchy_async::time::timeout(SETTLE, unloading).await {
                Ok(Ok(unloaded)) => unloaded,
                Ok(Err(error)) => Err(format!("unloading the plugins panicked: {error}")),
                Err(_) => Err("the plugins never unloaded".to_string()),
            }
        } else {
            Ok(())
        };
        self.runtime.shutdown_now();
        self.stop.store(true, Ordering::SeqCst);
        switchy_pty::simulator::close_pipes();
        close_files();
        unloaded?;
        match ended {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(format!("the server panicked: {error}")),
            Err(_) => Err("the server did not stop".to_string()),
        }
    }
}

/// The journal: every entry on disk before it is answered.
fn serve_journal(server: &BmuxServer) -> Result<(), impl std::fmt::Display + use<>> {
    let writing = Arc::new(Mutex::new(()));
    server
        .register_service_handler(
            CAPABILITY,
            InvokeServiceKind::Command,
            INTERFACE,
            APPEND,
            move |_route, _context, entry| {
                let writing = Arc::clone(&writing);
                async move {
                    // Some entries take the server a while.
                    let delay = crate::draw(4) * 5;
                    if delay > 0 {
                        switchy_async::time::sleep(Duration::from_millis(delay)).await;
                    }
                    let _one = writing.lock().unwrap_or_else(PoisonError::into_inner);
                    append(Path::new(JOURNAL), &entry)?;
                    Ok(entry)
                }
            },
        )
        .and_then(|()| {
            server.register_service_handler(
                CAPABILITY,
                InvokeServiceKind::Query,
                INTERFACE,
                READ,
                |_route, _context, _payload| async { Ok(read()) },
            )
        })
}

fn append(path: &Path, entry: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    let mut line = entry.to_vec();
    line.push(b'\n');
    let mut file = switchy_fs::sync::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(&line)?;
    file.sync_all()?;
    // The first entry made the file.
    switchy_fs::sync::sync_directory(STATE)
}

/// The journal's contents.
#[must_use]
pub fn read() -> Vec<u8> {
    switchy_fs::sync::read(JOURNAL).unwrap_or_default()
}

/// Set up the machine: its directories, and the environment its processes start with.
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
        .map(|(name, value)| (name.to_string(), value.to_string())),
    );
    switchy_fs::sync::create_dir_all("/run")?;
    switchy_fs::sync::create_dir_all(STATE)?;
    // Every directory is in a repository, for the simulated `git` to tell of.
    switchy_fs::sync::create_dir_all("/.git")?;
    switchy_fs::sync::sync_directory("/")
}

/// Close every file and release its lock, as the system does for a process that ends: a thread
/// it stopped at the wrong moment never does. The server's are all there are, as clients hold
/// none open.
fn close_files() {
    switchy_fs::simulator::current_filesystem()
        .crash(&switchy_fs::simulator::CrashPolicy::process_crash());
}

/// Cut the power: what was not made durable is lost or kept in part, and what lives in memory
/// (the runtime directory) is gone.
///
/// # Errors
///
/// * If the runtime directory cannot be cleared
pub fn cut_power() -> std::io::Result<()> {
    switchy_fs::simulator::current_filesystem()
        .crash(&switchy_fs::simulator::CrashPolicy::power_loss());
    if switchy_fs::exists(RUNTIME) {
        switchy_fs::sync::remove_dir_all(RUNTIME)?;
    }
    Ok(())
}
