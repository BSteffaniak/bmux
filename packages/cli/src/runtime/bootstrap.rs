use crate::connection::CliAttachEndpointConnector;
use bmux_cli_schema::LogLevel;
use bmux_client::{BmuxClient, ClientError};
use bmux_clients_plugin_api::clients_state;
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_contexts_plugin_api::contexts_commands::{self, ContextAck as ContextAckRecord};
use bmux_diagnostic_log::{
    BackgroundGuard, BackgroundWriter, DiagnosticLogConfig, DiagnosticLogHandle, DiagnosticLogMode,
    DiagnosticLogWriter, QueueLimit,
};
use bmux_error::{Context, Result};
use bmux_recording_bootstrap::recording_plugin_config;
use bmux_recording_plugin_api::ManualRecordingStartOptions;
use bmux_recording_protocol::{RecordingEventKind, RecordingRollingStartOptions};
use bmux_server::BmuxServer;
use bmux_sessions_plugin_api::sessions_state::{self, SessionSummary};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::PathBuf;
use switchy_log::filter::Filter;
use switchy_log::fmt::{Clock, FmtLayer};
use switchy_log::registry::{Layer, Registry};
use switchy_log::{Level, LevelFilter, warn};
use switchy_process::Command as ProcessCommand;
use switchy_uuid::Uuid;

const BOOTSTRAP_RECORDING_START_ENV: &str = "BMUX_BOOTSTRAP_RECORDING_START";

use super::plugin_kernel::RuntimeLoggingHandle;
use super::{
    ConnectionContext, ConnectionPolicyScope, EFFECTIVE_LOG_LEVEL, LOG_CONTROL, STARTING_WAIT,
    activate_loaded_plugins, active_runtime_name, announce_stop_requested, cleanup_stale_pid_file,
    deactivate_loaded_plugins, deliver_host_events, dispatch_event, dispatch_stopping_event,
    event_level, load_enabled_plugins, map_client_connect_error, plugin_system_event,
    remove_server_pid_file, resolve_log_level, run_session_attach_with_client,
    scan_available_plugins, server_is_running, validate_enabled_plugins, write_server_pid_file,
    write_server_runtime_metadata,
};
use crate::runtime::diagnostics_layer::OperationalDiagnosticsLayer;

#[derive(Debug, Clone, Copy)]
pub(super) struct DefaultAttachOptions {
    /// Ask, whatever a start was set to always do.
    pub start_screen: bool,
}

#[allow(clippy::too_many_lines)] // Default attach bootstrap is a linear lifecycle; splitting would obscure cleanup ordering.
pub(super) async fn run_default_server_attach(
    options: DefaultAttachOptions,
    connection_context: ConnectionContext<'_>,
) -> Result<u8> {
    switchy_log::info!("attach.bootstrap.default_start");
    let settings = if let Ok(config) = BmuxConfig::load() {
        super::priority::apply_process_interactive_priority(&config.performance.scheduling);
        super::render_cli::limit_simd(&config.rendering);
        config.start
    } else {
        bmux_config::StartConfig::default()
    };
    // Bare `bmux` attaches locally unless `--target` is given explicitly;
    // `BMUX_TARGET` and `connections.default_target` do not redirect it.
    let attach_connection_context = connection_context
        .target_override
        .map_or(ConnectionContext::new(Some("local")), |target| {
            ConnectionContext::new(Some(target))
        });
    let selected = crate::connection::SelectedTarget::resolve(attach_connection_context).await?;
    let mut client = if selected.is_local() {
        ensure_server_running_for_default_attach(ConnectionContext::new(Some("local")), None)
            .await?;
        crate::connection::apply_stale_build_policy(ConnectionPolicyScope::Normal)?;
        #[cfg(unix)]
        let paths = ConfigPaths::default();
        #[cfg(unix)]
        let identity = crate::connection::read_server_runtime_metadata()?;
        let client = selected.connect("bmux-cli-default-attach").await?;
        #[cfg(unix)]
        if client.negotiated_protocol().is_some_and(|p| {
            p.capabilities
                .iter()
                .any(|c| c == bmux_ipc::CAPABILITY_LOCAL_TERMINAL_V1)
        }) {
            let identity = identity.context("local terminal server identity unavailable")?;
            bmux_error::ensure!(
                crate::connection::read_server_runtime_metadata()?.as_ref() == Some(&identity),
                "local terminal server changed during handshake"
            );
            return super::bare_terminal::attach(&paths).await;
        }
        client
    } else {
        // The local stale-build policy is about this machine's server; a
        // remote host runs its own build.
        selected.connect("bmux-cli-default-attach").await?
    };
    let server = selected.is_local().then(running_server).flatten();
    let target = match super::start::choose(&mut client, &settings, options.start_screen).await {
        Ok(Some(target)) => target,
        Ok(None) => return Ok(0),
        // The start screen may have been open for hours.
        Err(error) => {
            let Some(server) = server
                .filter(|server| server_was_stopped(&ConfigPaths::default().runtime_dir, server))
            else {
                return Err(error);
            };
            switchy_log::info!(pid = server.pid, %error, "attach.bootstrap.server_stopped");
            switchy_process::println!("{}", super::attach::connection_banner::STOPPED_MESSAGE);
            return Ok(0);
        }
    };
    switchy_log::info!(session_id = %target, "attach.bootstrap.target_resolved");
    let target = target.to_string();
    // A connector-backed client reconnects through its connector.
    let reconnect = selected
        .is_local()
        .then(|| default_attach_reconnect(server));
    run_session_attach_with_client(client, Some(target.as_str()), None, false, None, reconnect)
        .await
        .map(|outcome| outcome.status_code)
}

/// How long after a server was stopped on purpose a bare `bmux` waits for one to run again
/// (a service manager may restart it) before it ends.
const STOPPED_SERVER_PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);

/// The default local attach reconnects the way it connected: it starts the
/// server when none runs, unless the last one was stopped on purpose. That one
/// says so before the connection ends; when that does not arrive, the record of
/// its shutdown says it.
///
/// `server` is the one that the attachment was made on.
fn default_attach_reconnect(
    server: Option<crate::connection::ServerRuntimeMetadata>,
) -> super::attach::reconnect::AttachReconnect {
    use super::attach::reconnect::{AttachReconnect, ServerStopped};
    use switchy_thread::sync::{Arc, Mutex, PoisonError};
    let attached_to = Arc::new(Mutex::new(server));
    AttachReconnect::new(move |attempt| {
        let attached_to = Arc::clone(&attached_to);
        async move {
            let last = attached_to
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let stopped = attempt.server_stopped
                || last.is_some_and(|last| {
                    server_was_stopped(&ConfigPaths::default().runtime_dir, &last)
                });
            if !stopped {
                ensure_server_running_for_default_attach(
                    ConnectionContext::new(Some("local")),
                    None,
                )
                .await?;
            }
            let client = BmuxClient::connect_default("bmux-cli-default-attach-reconnect")
                .await
                .map_err(|error| {
                    let error = map_client_connect_error(error);
                    if stopped {
                        error.context(ServerStopped)
                    } else {
                        error
                    }
                })?;
            *attached_to.lock().unwrap_or_else(PoisonError::into_inner) = running_server();
            Ok(client.into())
        }
    })
    .ending_when_stopped(STOPPED_SERVER_PATIENCE)
}

fn running_server() -> Option<crate::connection::ServerRuntimeMetadata> {
    crate::connection::read_server_runtime_metadata()
        .ok()
        .flatten()
}

/// Whether `server` recorded in `runtime_dir` that it began an orderly shutdown, which nothing
/// takes back. A crash or a kill leaves no record, and that of another server does not count.
fn server_was_stopped(
    runtime_dir: &std::path::Path,
    server: &crate::connection::ServerRuntimeMetadata,
) -> bool {
    use bmux_plugin_runtime::shutdown_progress::ShutdownProgressSnapshot;
    switchy_fs::sync::read(runtime_dir.join("shutdown-progress.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ShutdownProgressSnapshot>(&bytes).ok())
        .is_some_and(|record| {
            record.pid == server.pid && record.started_at_epoch_ms == server.started_at_epoch_ms
        })
}

/// An explicit attach reconnects the way it connected, without starting a
/// server: a connector-backed client through its connector, any other to the
/// local server.
pub(super) fn explicit_attach_reconnect(
    client: &BmuxClient,
) -> super::attach::reconnect::AttachReconnect {
    if let Some(origin) = client.transport_origin() {
        return super::attach::runtime::connector_attach_reconnect(origin, None);
    }
    super::attach::reconnect::AttachReconnect::new(move |_| async move {
        Ok(BmuxClient::connect_default("bmux-cli-attach-reconnect")
            .await
            .map_err(map_client_connect_error)?
            .into())
    })
}

pub(super) async fn ensure_server_running_for_default_attach(
    connection_context: ConnectionContext<'_>,
    startup_recording: Option<ManualRecordingStartOptions>,
) -> Result<()> {
    if server_is_running(connection_context).await? {
        switchy_log::info!("attach.bootstrap.server_already_running");
        return Ok(());
    }

    switchy_log::info!("attach.bootstrap.server_start_required");
    // Daemon mode spawns the server process; it loads no plugins here.
    let _ = run_server_start(
        true,
        false,
        None,
        RecordingRollingStartOptions::default(),
        None,
        startup_recording,
        None,
    )
    .await?;
    if !server_is_running(connection_context).await? {
        bmux_error::bail!("bmux server failed to start for default attach")
    }
    switchy_log::info!("attach.bootstrap.server_started");
    Ok(())
}

pub(super) async fn resolve_default_attach_target(client: &mut BmuxClient) -> Result<Uuid> {
    let sessions = typed_list_sessions_for_bootstrap(client).await?;

    // Fresh-server path: no sessions means no contexts either. Create
    // a context via contexts-plugin; it allocates a session atomically
    // (contexts own session lifecycle). The returned ack carries the
    // new session id, which is what the attach runtime needs.
    //
    // Going through `create-context` (rather than `new-session` +
    // press-`c`-later) gives the user a ready-to-use tab on first
    // attach with zero UX steps. The alternative — a bare session with
    // no context — landed the user in an empty view and required them
    // to manually create a tab before anything was interactive.
    if sessions.is_empty() {
        let name = next_default_tab_name(&sessions);
        let ack = typed_create_context_for_bootstrap(client, Some(name)).await?;
        let session_id = ack.session_id.ok_or_else(|| {
            bmux_error::err!(
                "contexts-plugin create-context returned no session_id; contexts-plugin \
                 is required to allocate a session atomically"
            )
        })?;
        return Ok(session_id);
    }

    let _client_id = clients_state::client::current_client(client)
        .await?
        .map_err(|err| bmux_error::err!("clients-state current-client failed: {err:?}"))?;
    let writable_sessions = sessions.clone();

    if writable_sessions.is_empty() {
        let name = next_default_tab_name(&sessions);
        let ack = typed_create_context_for_bootstrap(client, Some(name)).await?;
        let session_id = ack.session_id.ok_or_else(|| {
            bmux_error::err!(
                "contexts-plugin create-context returned no session_id; contexts-plugin \
                 is required to allocate a session atomically"
            )
        })?;
        return Ok(session_id);
    }

    let mut sorted = writable_sessions;
    sorted.sort_by(|left, right| {
        let left_key = left.name.as_deref().unwrap_or("");
        let right_key = right.name.as_deref().unwrap_or("");
        left_key.cmp(right_key).then_with(|| left.id.cmp(&right.id))
    });

    let session = sorted
        .into_iter()
        .next()
        .expect("non-empty sessions should have first entry");
    Ok(session.id)
}

/// Typed dispatch wrapper for `sessions-state:list-sessions` via
/// `BmuxClient::invoke_service_raw`. Replaces the deprecated
/// `BmuxClient::list_sessions` convenience method that predated the
/// typed plugin contract.
pub(super) async fn typed_list_sessions_for_bootstrap(
    client: &mut BmuxClient,
) -> Result<Vec<SessionSummary>> {
    sessions_state::client::list_sessions(client)
        .await
        .context("sessions-state list-sessions dispatch failed")
}

/// Typed dispatch wrapper for `contexts-commands:create-context`.
///
/// Used by the default-attach bootstrap to atomically create a
/// context-and-session pair on a fresh server. Going through
/// contexts-plugin (which owns context lifecycle) instead of calling
/// sessions-plugin directly ensures the user lands in a usable tab
/// without having to press `c` manually.
async fn typed_create_context_for_bootstrap(
    client: &mut BmuxClient,
    name: Option<String>,
) -> Result<ContextAckRecord> {
    contexts_commands::client::create_context(client, name, BTreeMap::new())
        .await
        .context("contexts-commands create-context dispatch failed")?
        .map_err(|err| bmux_error::err!("failed to create context: {err:?}"))
}

pub(super) fn next_default_tab_name(sessions: &[SessionSummary]) -> String {
    let mut next = 1_u32;
    loop {
        let candidate = format!("tab-{next}");
        if sessions
            .iter()
            .all(|session| session.name.as_deref() != Some(candidate.as_str()))
        {
            return candidate;
        }
        next = next.saturating_add(1);
    }
}

fn open_server_startup_log(runtime_dir: &std::path::Path) -> Result<switchy_fs::sync::File> {
    ConfigPaths::local_ipc_policy()
        .prepare_private_directory(runtime_dir, false)
        .with_context(|| {
            format!(
                "failed creating server runtime directory: {}",
                runtime_dir.display()
            )
        })?;
    let startup_log = runtime_dir.join("server-startup.log");
    #[cfg_attr(not(unix), allow(unused_mut, reason = "only Unix has the flags below"))]
    let mut options = switchy_fs::sync::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true);
    #[cfg(unix)]
    {
        options = options.mode(0o600).nofollow(true).nonblocking(true);
    }
    if let Ok(metadata) = switchy_fs::sync::symlink_metadata(&startup_log) {
        bmux_error::ensure!(metadata.is_file(), "startup log is not a regular file");
    }
    options.open(&startup_log).with_context(|| {
        format!(
            "failed opening server startup diagnostics: {}",
            startup_log.display()
        )
    })
}

fn startup_diagnostics_tail(path: &std::path::Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = switchy_fs::sync::File::open(path) else {
        return "startup diagnostics unavailable".into();
    };
    let length = file.metadata().map_or(0, |metadata| metadata.len());
    let _ = file.seek(SeekFrom::Start(length.saturating_sub(8192)));
    let mut bytes = Vec::new();
    let _ = file.take(8192).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

// Simulated processes start the same way on every host.
#[cfg(any(unix, feature = "simulator"))]
type DaemonChild = switchy_process::Child;
#[cfg(all(windows, not(feature = "simulator")))]
use bmux_windows_launch::detached::Child as DaemonChild;

/// Start the background server detached from the caller, with null stdin and
/// stdout and `stderr` as its standard error.
#[cfg_attr(
    windows,
    allow(
        clippy::needless_pass_by_ref_mut,
        reason = "the Unix backend configures the command"
    )
)]
fn spawn_daemon(
    command: &mut ProcessCommand,
    stderr: switchy_fs::sync::File,
) -> std::io::Result<DaemonChild> {
    #[cfg(any(unix, feature = "simulator"))]
    {
        use switchy_process::unix::CommandExt as _;
        // Terminal Ctrl-C targets the foreground process group, not the daemon.
        command
            .stdin(switchy_process::Stdio::null())
            .stdout(switchy_process::Stdio::null())
            .stderr(switchy_process::Stdio::from(stderr))
            .process_group(0)
            .spawn()
    }
    // Outside the caller's SSH job and console lifetime, inheriting none of
    // its handles. Failure to detach is explicit; never retry attached.
    #[cfg(all(windows, not(feature = "simulator")))]
    {
        spawn_windows_daemon(command, stderr, bmux_windows_launch::detached::Job::Outside).map_err(
            |error| {
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    && bmux_windows_launch::detached::caller_job_forbids_breakaway()
                {
                    std::io::Error::new(
                        error.kind(),
                        "the program that started bmux does not let background programs outlive \
                         it (its job object forbids breakaway); start the server from an \
                         ordinary terminal, or run it in the foreground with `bmux server start`",
                    )
                } else {
                    error
                }
            },
        )
    }
}

#[cfg(all(windows, not(feature = "simulator")))]
fn spawn_windows_daemon(
    command: &ProcessCommand,
    stderr: switchy_fs::sync::File,
    job: bmux_windows_launch::detached::Job,
) -> std::io::Result<DaemonChild> {
    use bmux_windows_launch::detached::{Environment, Start, spawn};
    spawn(
        command,
        &Start {
            stdin: None,
            stderr: &stderr.into(),
            environment: Environment::Changed,
            job,
        },
    )
}

/// How long to wait before looking for the starting server again: a small part of the time
/// waited so far, so that a ready server is seen at once and a slow one is not asked all the time.
///
/// The server could report instead that it is ready, but not as simply on every system: a Windows
/// server inherits only its standard handles, and a wrapper may stand between it and its starter.
fn startup_poll_delay(waited: std::time::Duration) -> std::time::Duration {
    (waited / 50).clamp(
        std::time::Duration::from_millis(5),
        std::time::Duration::from_millis(100),
    )
}

#[cfg_attr(
    windows,
    allow(
        clippy::needless_pass_by_ref_mut,
        reason = "a Unix daemon is a std child, whose status queries need it mutable"
    )
)]
async fn observe_daemon_startup<F, Fut, Interrupt>(
    child: &mut DaemonChild,
    startup_log: &std::path::Path,
    mut probe: F,
    interrupt: Interrupt,
) -> Result<bool>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
    Interrupt: std::future::Future<Output = std::io::Result<()>>,
{
    let wait = async {
        let started = switchy_async::time::Instant::now();
        let mut last_report = started;
        loop {
            if let Some(status) = child
                .try_wait()
                .context("failed checking background server")?
            {
                bmux_error::bail!(
                    "background server exited with {status}; startup diagnostics: {}\n{}",
                    startup_log.display(),
                    startup_diagnostics_tail(startup_log)
                );
            }
            // Only a probe is bounded. A slow or unresponsive probe cannot prevent
            // checking child exit, printing diagnostics, or cancelling the wait.
            if let Ok(result) =
                switchy_async::time::timeout(super::SERVER_STATUS_TIMEOUT, probe()).await
                && result?
            {
                return Ok(true);
            }
            if last_report.elapsed() >= std::time::Duration::from_secs(5) {
                switchy_process::eprintln!(
                    "bmux server is still starting (pid {}); waiting for readiness; Ctrl-C stops waiting without stopping the daemon; startup diagnostics: {}",
                    child.id(),
                    startup_log.display(),
                );
                last_report = switchy_async::time::Instant::now();
            }
            switchy_async::time::sleep(startup_poll_delay(started.elapsed())).await;
        }
    };
    switchy_async::select! {
        result = wait => result,
        signal = interrupt => {
            signal.context("failed listening for startup wait interruption")?;
            Ok(false)
        }
    }
}

fn server_start_child_arguments(
    rolling_enabled_override: Option<bool>,
    rolling_options: &RecordingRollingStartOptions,
    pane_shell_integration_override: Option<bool>,
) -> Vec<String> {
    let mut arguments = vec![
        "--runtime".to_string(),
        active_runtime_name(),
        "server".to_string(),
        "start".to_string(),
        "--foreground-internal".to_string(),
    ];
    if let Some(path) = bmux_config::ConfigLoadOverrides::for_process().cli_config_path {
        arguments.splice(
            0..0,
            ["--config".to_string(), path.to_string_lossy().into_owned()],
        );
    }
    arguments.extend(rolling_start_override_args(
        rolling_enabled_override,
        rolling_options,
        pane_shell_integration_override,
    ));
    arguments
}

#[cfg(test)]
#[test]
fn server_start_future_size_diagnostic() {
    let mut starting = super::plugin_runtime::StartingPlugins::default();
    switchy_process::eprintln!(
        "server_start_inner bytes={}",
        super::dispatch::future_size(|| {
            run_server_start_inner(
                false,
                true,
                None,
                RecordingRollingStartOptions::default(),
                None,
                None,
                None,
                &mut starting,
            )
        })
    );
    switchy_process::eprintln!(
        "plugin_bridge bytes={}",
        super::dispatch::future_size(|| {
            deliver_host_events(
                crate::runtime::plugin_runtime::LivePlugins::new(Vec::new()),
                BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket("size")).host_events(|_| true),
                super::plugin_runtime::Start::after_steps(
                    &bmux_plugin_runtime::startup::StartupRegistry::default(),
                )
                .expect("a start"),
                super::plugin_runtime::StateReplaced::default(),
            )
        })
    );
}

// Keep the server lifecycle future off callers stack frames.
pub(super) fn run_server_start(
    daemon: bool,
    foreground_internal: bool,
    rolling_enabled_override: Option<bool>,
    rolling_options: RecordingRollingStartOptions,
    pane_shell_integration_override: Option<bool>,
    startup_recording: Option<ManualRecordingStartOptions>,
    runtime_owner: Option<crate::runtime_owner::RuntimeOwner>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u8>> + Send>> {
    let mut starting = super::plugin_runtime::StartingPlugins::default();
    super::dispatch::startup_future_marker(
        "server_start.before_construct",
        super::dispatch::future_size(|| {
            run_server_start_inner(
                daemon,
                foreground_internal,
                rolling_enabled_override,
                rolling_options.clone(),
                pane_shell_integration_override,
                startup_recording.clone(),
                runtime_owner.clone(),
                &mut starting,
            )
        }),
    );
    Box::pin(async move {
        let result = Box::pin(run_server_start_inner(
            daemon,
            foreground_internal,
            rolling_enabled_override,
            rolling_options,
            pane_shell_integration_override,
            startup_recording,
            runtime_owner,
            &mut starting,
        ))
        .await;
        if result.is_err() {
            Box::pin(starting.give_up()).await;
        }
        result
    })
}

/// Unknown and dynamically supplied plugins cannot opt into an unmediated
/// local shell. The coexistence declaration must come from packaged metadata.
#[cfg(unix)]
fn keeps_a_local_shell(plugin: &super::plugin_runtime::ProductionPlugin) -> bool {
    plugin.registered.bundled_static
        && plugin
            .registered
            .manifest
            .provided_features
            .iter()
            .any(|f| f.as_str() == "core.local_terminal.compatible.v1")
}

// `run_server_start`'s arguments, one per command-line option, and what it gives up.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn run_server_start_inner(
    daemon: bool,
    foreground_internal: bool,
    rolling_enabled_override: Option<bool>,
    rolling_options: RecordingRollingStartOptions,
    pane_shell_integration_override: Option<bool>,
    startup_recording: Option<ManualRecordingStartOptions>,
    runtime_owner: Option<crate::runtime_owner::RuntimeOwner>,
    starting: &mut super::plugin_runtime::StartingPlugins,
) -> Result<u8> {
    super::dispatch::startup_future_marker("server_start.first_poll", 0);
    let local_connection_context = ConnectionContext::new(Some("local"));
    let paths = ConfigPaths::default();
    // Retain the launcher's inherited startup fence before any endpoint or
    // plugin work. Dropping closes our copy; never unlock the shared description.
    let _companion_startup_fence =
        super::startup_ownership::inherit_companion_startup_fence(&paths, foreground_internal)?;
    let _managed_executable =
        super::startup_ownership::attest_managed_executable(foreground_internal)?;
    let managed_idle_policy = super::managed_companion::ManagedIdlePolicy::capture()?;
    let launch_owner = if foreground_internal {
        super::launch_owner::capture()?
    } else {
        None
    };
    let launch_lease = if foreground_internal {
        super::launch_lease::capture(&paths.runtime_dir)?
    } else {
        None
    };
    // Directory preparation can only tighten safe default-path permissions; it
    // never grants the launcher endpoint or lifetime-claim mutation authority.
    paths.ensure_runtime_dir()?;
    #[cfg(unix)]
    if !daemon || foreground_internal {
        let strict = bmux_ipc::transport::UnixSecurityPolicy {
            create_parents: false,
            ..bmux_ipc::transport::UnixSecurityPolicy::strict()
        };
        if let Err(error) = strict.prepare_parent(&paths.server_socket()) {
            switchy_log::warn!(%error, "local IPC uses private modes and same-user peer authentication, but runtime ancestors permit path replacement; continuing on the selected runtime path");
        }
    }
    // The daemon launcher owns no claim or endpoint mutation authority.
    let startup_ownership = if daemon && !foreground_internal {
        None
    } else {
        let ownership = super::startup_ownership::StartupOwnership::acquire(&paths)?;
        ownership.prepare_endpoint().await?;
        cleanup_stale_pid_file().await?;
        Some(std::sync::Arc::new(ownership))
    };
    let startup_recording = match startup_recording {
        Some(options) => Some(options),
        None => startup_recording_from_env()?,
    };
    if server_is_running(local_connection_context).await? {
        switchy_process::println!("bmux server is already running");
        return Ok(1);
    }

    let active = super::slot::active_config();
    let source = bmux_config::live::BmuxConfigSource::new(&active.paths, &active.overrides);
    let live_settings = source.live_settings();
    let config_files = source
        .open()
        .map_err(|problem| bmux_error::err!("{problem}"))?;
    for problem in config_files.source().started_with() {
        warn!("the server starts without a setting that is not right: {problem}");
    }
    let live_config = config_files.live();
    let config_changes = live_config.subscribe();
    let config = live_config.current().value().clone();
    let base_rolling_settings = bmux_server::rolling_recording_settings_from_config(&config);
    let effective_rolling_settings =
        bmux_server::apply_rolling_start_options(&base_rolling_settings, &rolling_options);
    let effective_rolling_enabled = bmux_recording_bootstrap::rolling_auto_start(
        config.recording.enabled,
        rolling_enabled_override,
        &rolling_options,
        &effective_rolling_settings,
    )?;
    if daemon && !foreground_internal {
        let executable =
            switchy_env::current_exe().context("failed to resolve bmux executable path")?;
        let log_level = EFFECTIVE_LOG_LEVEL
            .with(|level| level.get().copied())
            .unwrap_or(Level::INFO);
        // The level goes to the server as an argument, not as `BMUX_LOG_LEVEL`:
        // panes inherit the server's environment, and a level in every pane's
        // environment would send each bmux command's log lines to its terminal.
        let mut child_args = vec![
            std::ffi::OsString::from("--log-level"),
            std::ffi::OsString::from(match log_level {
                Level::ERROR => "error",
                Level::WARN => "warn",
                Level::INFO => "info",
                Level::DEBUG => "debug",
                Level::TRACE => "trace",
            }),
        ];
        child_args.extend(
            server_start_child_arguments(
                rolling_enabled_override,
                &rolling_options,
                pane_shell_integration_override,
            )
            .into_iter()
            .map(std::ffi::OsString::from),
        );
        let (spawn_program, spawn_args) =
            super::priority::wrap_daemon_command_for_interactive_scope(
                &executable,
                &child_args,
                &config.performance.scheduling,
            );
        let used_scope_wrapper = spawn_program.as_os_str() != executable.as_os_str();
        let startup_log = paths.runtime_dir.join("server-startup.log");
        let (mut child, spawned_with_scope) = spawn_daemon_with_fallback(
            &spawn_program,
            &spawn_args,
            &executable,
            &child_args,
            used_scope_wrapper,
            startup_recording.as_ref(),
            &paths.runtime_dir,
        )?;

        // Wait until verified readiness, process exit, or explicit user cancellation.
        let observed = observe_daemon_startup(
            &mut child,
            &startup_log,
            || server_is_running(local_connection_context),
            switchy_async::signal::ctrl_c(),
        )
        .await;
        let ready = match observed {
            Ok(ready) => ready,
            Err(error)
                if spawned_with_scope
                    && child.try_wait().ok().flatten().is_some()
                    && !server_is_running(local_connection_context)
                        .await
                        .unwrap_or(false) =>
            {
                switchy_log::debug!(
                    %error,
                    "scoped background server exited before readiness; retrying direct spawn"
                );
                let mut direct = build_daemon_process_command(
                    executable.as_os_str(),
                    &child_args,
                    startup_recording.as_ref(),
                )?;
                let startup_output = open_server_startup_log(&paths.runtime_dir)?;
                child = spawn_daemon(&mut direct, startup_output)
                    .context("failed to spawn background server")?;
                observe_daemon_startup(
                    &mut child,
                    &startup_log,
                    || server_is_running(local_connection_context),
                    switchy_async::signal::ctrl_c(),
                )
                .await?
            }
            Err(error) => return Err(error),
        };
        if !ready {
            switchy_process::eprintln!(
                "Stopped waiting for daemon startup (pid {}); readiness is unconfirmed; daemon left running; startup diagnostics: {}",
                child.id(),
                startup_log.display(),
            );
            return Ok(130);
        }

        switchy_process::println!("bmux server started in daemon mode (pid {})", child.id());
        return Ok(0);
    }

    super::open_files::raise();
    super::priority::apply_process_interactive_priority(&config.performance.scheduling);
    super::render_cli::limit_simd(&config.rendering);
    switchy_log::info!("server.startup.plugins.scan.begin");
    let registry = scan_available_plugins(&config, &paths)?;
    switchy_log::info!(
        plugin_count = registry.iter().count(),
        "server.startup.plugins.scan.complete"
    );
    validate_enabled_plugins(&config, &registry)?;
    super::plugin_runtime::initialize_server_command_state(
        &config,
        &paths,
        &registry,
        runtime_owner.as_ref(),
    )?;
    // Construct the actual runtime authority before provider factories. Besides
    // supplying explicit ports, this prevents constructor fallback handles from
    // overwriting authoritative handles published by activated providers.
    let server = BmuxServer::from_loaded_config(&paths, &config, pane_shell_integration_override);
    // The recording plugin's configuration (paths, rolling defaults,
    // auto-start, startup recording) and the producers' sink, offered as
    // host ports: the recording plugin alone is offered the bridge, a bundled
    // definition installs into the same sink.
    let recording_ports =
        super::recording_bridge::RecordingHostPorts::new(&recording_plugin_config(
            &config,
            &paths,
            effective_rolling_enabled,
            &effective_rolling_settings,
            startup_recording.clone(),
        ))?;
    #[cfg(feature = "bundled-plugin-recording")]
    let mut provider_definitions = std::collections::BTreeMap::new();
    #[cfg(not(feature = "bundled-plugin-recording"))]
    let provider_definitions = std::collections::BTreeMap::new();
    #[cfg(feature = "bundled-plugin-recording")]
    provider_definitions.insert(
        "bmux.recording".to_string(),
        super::plugin_runtime::recording_binding::definition(
            recording_plugin_config(
                &config,
                &paths,
                effective_rolling_enabled,
                &effective_rolling_settings,
                startup_recording,
            ),
            recording_ports.sink(),
            server.plugin_event_bus(),
        ),
    );
    #[cfg(not(feature = "bundled-plugin-recording"))]
    drop(startup_recording);
    // The pane runtime's terminal, which this server selects, reaches it as
    // its activation settings.
    let config = with_pane_runtime_terminal(config, &paths, pane_shell_integration_override)?;
    switchy_log::info!("server.startup.plugins.load.begin");
    let loading = super::plugin_runtime::PluginLoading::new(
        super::plugin_runtime::HostSelection {
            registrations: server.activation_registrations(),
            recording: Some(recording_ports),
        },
        provider_definitions,
        runtime_owner.clone(),
    );
    let live_plugins = super::plugin_runtime::LivePlugins::new(load_enabled_plugins(
        &config, &paths, &registry, &loading,
    )?);
    starting.loaded(
        &server,
        startup_ownership.as_ref(),
        &live_plugins,
        &config,
        &paths,
    );
    let facts = super::plugin_runtime::LiveFacts::new(super::plugin_kernel::HostFacts::new(
        &config,
        &paths,
        &registry,
        runtime_owner.as_ref(),
    )?);
    // The set startup activates; nothing changes it before the server runs.
    let loaded_plugins = live_plugins.snapshot();
    switchy_log::info!(
        plugin_count = loaded_plugins.len(),
        "server.startup.plugins.load.complete"
    );
    super::dispatch::startup_future_marker("plugins.before_activate", 0);
    let plugin_events = server.plugin_event_bus();
    let host_ports = server.host_port_binder();
    // Plugins own the extension points under their ids; each reads its own
    // (a snapshot owner its participants) in either packaging mode. The
    // server's own points are already declared on the same set.
    let extension_points = server.extension_points();
    // Plugins' startup and shutdown steps, run by the server's registries.
    bmux_plugin::host_lifecycle::declare(&extension_points)?;
    for plugin in loaded_plugins.iter() {
        plugin.bind_owned_extensions(&extension_points);
        plugin.bind_lifecycle_authority(server.host_service_context())?;
        if !plugin.bind_host_handles(&plugin_events, &host_ports)? {
            switchy_log::info!(
                plugin_id = plugin.declaration.id.as_str(),
                "process-packaged plugin activates without the host's ports; \
                 its declared event publications reach the event bus"
            );
        }
    }
    // Route every declared provider before activation so a plugin's
    // `activate` (and work it starts there) reaches providers that are
    // already active through the host's own dispatch. A provider that is
    // not active yet rejects the invocation; nothing is queued or replayed.
    super::plugin_kernel::register_plugin_command_bridge(&server, &live_plugins, &facts)?;
    for plugin in loaded_plugins.iter() {
        super::plugin_kernel::register_plugin_routes(
            &server,
            &plugin.declaration,
            &live_plugins,
            &facts,
        )?;
    }
    let mut plugin_host = super::plugin_runtime::PluginHost::new(
        &server,
        (
            config.clone(),
            super::plugin_runtime::ConfigChanges {
                changes: config_changes,
                settings: live_settings,
                adapt: Box::new({
                    let paths = paths.clone();
                    move |config| {
                        with_pane_runtime_terminal(config, &paths, pane_shell_integration_override)
                    }
                }),
            },
        ),
        &paths,
        loading,
        live_plugins.clone(),
        facts,
    )?;
    super::plugin_kernel::register_plugin_changes(
        &server,
        &live_plugins,
        &plugin_host.changes(),
        plugin_host.problems(),
        plugin_host.refusals(),
    )?;
    let state_replaced = super::plugin_runtime::StateReplaced::default();
    super::plugin_kernel::register_host_events(&server, &live_plugins, &state_replaced)?;
    register_express_interactive_service_routes(&server)?;
    let host_events = super::plugin_runtime::plugin_host_events(&server, &live_plugins);
    let left_out = Box::pin(activate_loaded_plugins(
        &loaded_plugins,
        &loaded_plugins,
        &config,
        &paths,
    ))
    .await?;
    plugin_host.leave_out(left_out);
    // The rest of the startup is about those that are active.
    let loaded_plugins = live_plugins.snapshot();
    for plugin in loaded_plugins.iter() {
        plugin
            .contribute_extensions(&extension_points)
            .await
            .map_err(|error| {
                bmux_error::err!(
                    "plugin '{}' extension contributions: {error}",
                    plugin.declaration.id.as_str()
                )
            })?;
    }
    // Before the host collects the plugins' startup steps, so that it runs
    // theirs with the others.
    plugin_host.start_installed().await?;
    bmux_plugin::host_lifecycle::register(
        &extension_points,
        &server.startup_registry(),
        &server.shutdown_registry(),
    )?;
    // After the plugins' own steps, the last one tells them all.
    let start = super::plugin_runtime::Start::after_steps(&server.startup_registry())
        .map_err(bmux_error::Error::msg)?;
    super::dispatch::startup_future_marker("plugins.after_activate", 0);
    // A plugin that does not handle an event has a problem, not the server.
    dispatch_event(
        &loaded_plugins,
        plugin_system_event("server_starting"),
        STARTING_WAIT,
    )
    .await;
    for plugin in loaded_plugins.iter() {
        forward_plugin_publications(&server, &plugin.declaration);
    }
    write_server_pid_file(switchy_process::id())?;
    write_server_runtime_metadata(switchy_process::id())?;
    let server_identity = crate::connection::read_server_runtime_metadata()?
        .context("server metadata missing after publication")?;
    server
        .shutdown_progress()
        .configure(
            paths.runtime_dir.join("shutdown-progress.json"),
            server_identity.pid,
            server_identity.started_at_epoch_ms,
        )
        .map_err(bmux_error::Error::msg)?;
    let ownership = startup_ownership
        .as_ref()
        .context("foreground startup has no lifetime claim")?;
    let managed_idle_context = managed_idle_policy
        .as_ref()
        .map(|_| super::plugin_kernel::OwnedKernelContext::new(server.host_service_context()))
        .transpose()?;
    let managed_idle_caller = managed_idle_context
        .as_ref()
        .map(|context| {
            super::plugin_runtime::managed_companion_caller(
                &loaded_plugins,
                &config,
                &paths,
                context.bridge(),
                server.host_service_context(),
            )
        })
        .transpose()?;
    let (server_ready_tx, server_ready_rx) = switchy_async::sync::oneshot::channel();
    let managed_idle = async {
        let ready = matches!(server_ready_rx.await, Ok(Ok(())));
        if !ready {
            return std::future::pending::<()>().await;
        }
        let Some(caller) = managed_idle_caller.as_ref() else {
            return std::future::pending::<()>().await;
        };
        match super::managed_companion::watch(managed_idle_policy, Some(caller)).await {
            Ok(()) => server.request_shutdown(),
            Err(error) => {
                switchy_log::error!(error = %format!("{error:#}"), "managed companion idle watcher disabled; shutdown not authorized");
            }
        }
        std::future::pending::<()>().await;
    };
    switchy_async::pin!(managed_idle);
    // Raced against the run, which either ends by asking for an ordinary shutdown.
    let owner_exit = async {
        switchy_async::select! {
            () = super::launch_owner::exited(launch_owner) => {
                switchy_log::info!("the process this server belongs to has exited; shutting down");
            }
            () = super::launch_lease::expired(launch_lease) => {
                switchy_log::info!("nobody used this server for its idle limit; shutting down");
            }
        }
        server.request_shutdown();
        std::future::pending::<()>().await;
    };
    switchy_async::pin!(owner_exit);
    let listener = ownership.bind_endpoint(server.endpoint())?;
    #[cfg(unix)]
    let neutral = if live_plugins.snapshot().iter().all(keeps_a_local_shell) {
        Some(super::bare_terminal::Listener::bind(&paths)?)
    } else {
        None
    };
    #[cfg(unix)]
    if neutral.is_some() {
        server.advertise_local_terminal();
    }
    // Before the server says it is ready. Until here a signal ends the process:
    // nothing has changed that the last server did not save.
    let (signalled_tx, signalled_rx) = switchy_async::sync::oneshot::channel();
    let signalled = move || {
        let _ = signalled_tx.send(switchy_time::now());
    };
    if let Err(error) = super::shutdown_signals::watch(signalled) {
        warn!("signals will end the server without a final save: {error}");
    }
    let stop_when_signalled = async {
        if let Ok(at) = signalled_rx.await {
            announce_stop_requested(&live_plugins.snapshot(), at).await;
            server.request_shutdown();
        }
        std::future::pending::<()>().await;
    };
    switchy_async::pin!(stop_when_signalled);
    let mut server_loop = Box::pin(server.run_with_listener(listener, Some(server_ready_tx)));
    let single_terminal = async {
        #[cfg(unix)]
        if let Some(listener) = neutral.as_ref() {
            let shell = config
                .general
                .default_shell
                .clone()
                .or_else(|| switchy_env::var("SHELL").ok())
                .unwrap_or_else(|| "/bin/sh".into());
            return listener.serve(&shell).await;
        }
        std::future::pending::<Result<()>>().await
    };
    let (plugins_stopping_tx, mut plugin_changes_shutdown_rx) =
        switchy_async::sync::watch::channel(false);
    let host_events = deliver_host_events(
        live_plugins.clone(),
        host_events,
        start.clone(),
        state_replaced,
    );
    switchy_async::pin!(host_events);
    // Changes since the configuration was read are found, too.
    let config_watch = super::config_watch::watch(config_files)
        .inspect_err(|error| warn!("configuration changes need a restart: {error}"))
        .ok();
    let mut plugin_changes = Box::pin(plugin_host.serve(&start, &mut plugin_changes_shutdown_rx));
    let run_result = switchy_async::select! {
        result = single_terminal => result,
        () = &mut managed_idle => unreachable!("idle watcher remains pending after shutdown request"),
        () = &mut owner_exit => unreachable!("owner watcher remains pending after shutdown request"),
        () = &mut stop_when_signalled => unreachable!("remains pending after shutdown request"),
        result = &mut server_loop => result,
        () = &mut host_events => unreachable!("host events are delivered until shutdown"),
        () = &mut plugin_changes => unreachable!("plugin changes are served until shutdown"),
    };
    let _ = plugins_stopping_tx.send(true);
    // Cancellation must release the server's listeners before plugin teardown,
    // which can take time. A pinned reference would keep the future alive.
    drop(managed_idle_context);
    drop(server_loop);
    // A plugin being changed is running or stopped before teardown looks.
    plugin_changes.await;
    drop(config_watch);
    let config = plugin_host.config();
    // Stop what runs now, which may no longer be what startup activated.
    let loaded_plugins = live_plugins.snapshot();
    dispatch_stopping_event(&loaded_plugins).await;
    switchy_log::info!("shutdown plugin teardown started");
    starting.leave();
    // The run ended with what the lifecycle participants saved, or failed.
    let saved = run_result.is_ok();
    bmux_plugin_runtime::begin_shutdown();
    let shutdown_result = Box::pin(deactivate_loaded_plugins(
        &loaded_plugins,
        &loaded_plugins,
        &server.extension_points(),
        &config,
        &paths,
        &server.shutdown_progress(),
    ))
    .await;
    if shutdown_result.is_err() {
        // Reported here; the runtime's release need not wait for it again.
        bmux_plugin_runtime::give_up_shutdown();
    }
    let result = match (run_result, shutdown_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(run), Err(teardown)) => Err(bmux_error::err!(
            "shutdown failed: {run:#}; plugin teardown failed: {teardown:#}"
        )),
    };
    let receipt = serde_json::json!({
        "pid": server_identity.pid,
        "started_at_epoch_ms": server_identity.started_at_epoch_ms,
        "error": result.as_ref().err().map(|error| format!("{error:#}")),
        "saved": saved,
    });
    let receipt_path = paths.runtime_dir.join("shutdown-result.json");
    bmux_plugin::filesystem::replace(&receipt_path, &serde_json::to_vec(&receipt)?)?;
    // Do not erase ownership metadata published by a replacement instance.
    if crate::connection::read_server_runtime_metadata()?.as_ref() == Some(&server_identity) {
        remove_server_pid_file()?;
    }
    if let Err(error) = server
        .shutdown_progress()
        .advance("cleanup result published; waiting for process exit")
    {
        switchy_log::warn!(%error, "shutdown progress publication failed");
    }
    match result {
        Err(error) if saved => {
            // Nothing is lost and the server is gone, so this is a stop that
            // worked: a service manager told otherwise would start it again.
            switchy_log::error!(
                "shutdown completed with everything saved, but a plugin could not be cleaned up: {error:#}"
            );
            Ok(0)
        }
        result => {
            switchy_log::info!(error = ?result.as_ref().err(), "shutdown completed");
            result.map(|()| 0)
        }
    }
}

fn build_daemon_process_command(
    program: &std::ffi::OsStr,
    args: &[std::ffi::OsString],
    startup_recording: Option<&ManualRecordingStartOptions>,
) -> Result<ProcessCommand> {
    let mut command = ProcessCommand::new(program);
    command.args(args);
    if let Some(startup_recording) = startup_recording {
        set_startup_recording_env(&mut command, startup_recording)?;
    }
    Ok(command)
}

/// Forward every event publication `plugin` opted into
/// `forward_to_streaming_clients`. A forwarder lives until it is stopped or
/// replaced, or the server drops (see `spawn_plugin_bus_forwarder`).
#[allow(clippy::too_many_lines)] // One arm per typed channel.
pub(super) fn forward_plugin_publications(
    server: &BmuxServer,
    plugin: &bmux_plugin::PluginDeclaration,
) {
    for publication in &plugin.event_publications {
        if !publication.forward_to_streaming_clients {
            continue;
        }
        let kind = &publication.kind;
        let spawn_result = match (kind.as_str(), publication.delivery) {
                (k, bmux_plugin_sdk::PluginEventDelivery::State)
                    if k == bmux_scene_protocol::scene_protocol::STATE_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_state_forwarder::<
                        bmux_scene_protocol::scene_protocol::DecorationScene,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::Broadcast)
                    if k == bmux_contexts_plugin_api::contexts_events::EVENT_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_forwarder::<
                        bmux_contexts_plugin_api::contexts_events::ContextEvent,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::Broadcast)
                    if k == bmux_contexts_plugin_api::contexts_selection_events::EVENT_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_forwarder::<
                        bmux_contexts_plugin_api::contexts_selection_events::ClientSelectionEvent,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::Broadcast)
                    if k == bmux_sessions_plugin_api::sessions_events::EVENT_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_forwarder::<
                        bmux_sessions_plugin_api::sessions_events::SessionEvent,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::Broadcast)
                    if k == bmux_clients_plugin_api::clients_events::EVENT_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_forwarder::<
                        bmux_clients_plugin_api::clients_events::ClientEvent,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::Broadcast)
                    if k == bmux_control_catalog_plugin_api::control_catalog_events::EVENT_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_forwarder::<
                        bmux_control_catalog_plugin_api::control_catalog_events::CatalogEvent,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::Broadcast)
                    if k == bmux_performance_plugin_api::EVENT_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_forwarder::<bmux_performance_plugin_api::PerformanceEvent>(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::Broadcast)
                    if k == bmux_recording_plugin_api::recording_events::EVENT_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_forwarder::<
                        bmux_recording_plugin_api::recording_events::RecordingEvent,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::Broadcast)
                    if k == bmux_recording_plugin_api::recording_failure_events_v1::EVENT_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_forwarder::<
                        bmux_recording_plugin_api::recording_failure_events_v1::FailureEvent,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::Broadcast)
                    if k == bmux_pane_runtime_plugin_api::pane_runtime_events::EVENT_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_forwarder::<
                        bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::State)
                    if k == bmux_tabs_plugin_api::tabs_list::STATE_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_state_forwarder::<
                        bmux_tabs_plugin_api::tabs_list::TabListSnapshot,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::State)
                    if k == bmux_workspaces_plugin_api::whole_sessions_list_v1::STATE_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_state_forwarder::<
                        bmux_workspaces_plugin_api::whole_sessions_list_v1::SessionListSnapshot,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::State)
                    if k == bmux_tabs_plugin_api::tabs_status::STATE_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_state_forwarder::<
                        bmux_tabs_plugin_api::tabs_status::TabStatusSnapshot,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::State)
                    if k == bmux_tabs_plugin_api::tabs_bells::STATE_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_state_forwarder::<
                        bmux_tabs_plugin_api::tabs_bells::TabBellsSnapshot,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::State)
                    if k == bmux_tabs_plugin_api::tabs_notifications_v1::STATE_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_state_forwarder::<
                        bmux_tabs_plugin_api::tabs_notifications_v1::TabNotificationsSnapshot,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::State)
                    if k == bmux_tab_bar_plugin_api::status_items_list::STATE_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_state_forwarder::<
                        bmux_tab_bar_plugin_api::status_items_list::StatusItemSnapshot,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::State)
                    if k == bmux_tab_bar_plugin_api::notifications_list::STATE_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_state_forwarder::<
                        bmux_tab_bar_plugin_api::notifications_list::NotificationSnapshot,
                    >(kind)
                }
                (k, bmux_plugin_sdk::PluginEventDelivery::State)
                    if k == bmux_appearance::RUNTIME_APPEARANCE_STATE_KIND.as_str() =>
                {
                    server.spawn_plugin_bus_state_forwarder::<bmux_appearance::RuntimeAppearance>(
                        kind,
                    )
                }
                // Any other declared state kind is forwarded as serialized
                // JSON (the form plugins publish through the host services).
                (_, bmux_plugin_sdk::PluginEventDelivery::State) => {
                    server.spawn_plugin_bus_json_state_forwarder(kind)
                }
                // Streams (presentation streams) are forwarded as the plugin
                // published them, in order.
                (_, bmux_plugin_sdk::PluginEventDelivery::Stream) => {
                    server.spawn_plugin_bus_stream_forwarder(kind)
                }
                _ => {
                    switchy_log::warn!(
                        plugin_id = plugin.id.as_str(),
                        kind = kind.as_str(),
                        delivery = ?publication.delivery,
                        "no plugin-bus forwarder specialization registered for this kind; \
                         streaming clients will miss emissions until one is added in bootstrap",
                    );
                    continue;
                }
            };
        if let Err(error) = spawn_result {
            switchy_log::warn!(
                plugin_id = plugin.id.as_str(),
                kind = publication.kind.as_str(),
                error = %error,
                "failed to spawn plugin-bus forwarder; streaming clients will miss emissions for this kind",
            );
        }
    }
}

fn spawn_daemon_with_fallback(
    wrapped_program: &std::ffi::OsStr,
    wrapped_args: &[std::ffi::OsString],
    direct_program: &std::path::Path,
    direct_args: &[std::ffi::OsString],
    used_scope_wrapper: bool,
    startup_recording: Option<&ManualRecordingStartOptions>,
    runtime_dir: &std::path::Path,
) -> Result<(DaemonChild, bool)> {
    let mut primary =
        build_daemon_process_command(wrapped_program, wrapped_args, startup_recording)?;
    let startup_output = open_server_startup_log(runtime_dir)?;
    match spawn_daemon(&mut primary, startup_output) {
        Ok(child) => Ok((child, used_scope_wrapper)),
        Err(error) if used_scope_wrapper => {
            switchy_log::debug!(
                %error,
                wrapper = %PathBuf::from(wrapped_program).display(),
                "scoped daemon spawn failed; falling back to direct spawn"
            );
            let mut fallback = build_daemon_process_command(
                direct_program.as_os_str(),
                direct_args,
                startup_recording,
            )?;
            let fallback_output = open_server_startup_log(runtime_dir)?;
            let child = spawn_daemon(&mut fallback, fallback_output)
                .context("failed to spawn background server")?;
            Ok((child, false))
        }
        Err(error) => Err(error).context("failed to spawn background server"),
    }
}

fn set_startup_recording_env(
    command: &mut ProcessCommand,
    options: &ManualRecordingStartOptions,
) -> Result<()> {
    let value =
        serde_json::to_string(options).context("failed to encode startup recording config")?;
    command.env(BOOTSTRAP_RECORDING_START_ENV, value);
    Ok(())
}

fn startup_recording_from_env() -> Result<Option<ManualRecordingStartOptions>> {
    let Ok(value) = switchy_env::var(BOOTSTRAP_RECORDING_START_ENV) else {
        return Ok(None);
    };
    serde_json::from_str(&value)
        .map(Some)
        .context("failed to decode startup recording config")
}

/// Register latency-critical interactive service routes on the server's
/// dedicated per-connection express lane so keystrokes, focus changes,
/// tab/context activations, attach retargets, and paced-frame acknowledgements
/// do not queue behind slower ordered commands.
fn register_express_interactive_service_routes(server: &BmuxServer) -> Result<()> {
    for (interface_id, operation) in express_interactive_service_routes() {
        server.mark_service_route_express(interface_id, operation)?;
    }
    Ok(())
}

/// The `(interface, operation)` routes [`register_express_interactive_service_routes`]
/// puts on the express lane. Attach clients send typed keystrokes as one-way
/// `pane-direct-input` requests, so that route is the keystroke path itself.
const fn express_interactive_service_routes() -> [(&'static str, &'static str); 8] {
    [
        (
            bmux_pane_runtime_plugin_api::attach_runtime_commands::INTERFACE_ID_STR,
            "attach-input",
        ),
        (
            bmux_pane_runtime_plugin_api::pane_runtime_commands::INTERFACE_ID_STR,
            "pane-direct-input",
        ),
        (
            bmux_pane_runtime_plugin_api::attach_runtime_commands::INTERFACE_ID_STR,
            "attach-retarget-context",
        ),
        (
            bmux_pane_runtime_plugin_api::attach_paced_frames_v1::INTERFACE_ID_STR,
            "applied",
        ),
        (
            bmux_pane_runtime_plugin_api::pane_runtime_commands::INTERFACE_ID_STR,
            "focus-pane",
        ),
        (
            bmux_pane_runtime_plugin_api::pane_runtime_commands::INTERFACE_ID_STR,
            "focus-floating-pane",
        ),
        (
            bmux_contexts_plugin_api::contexts_activation_v1::INTERFACE_ID_STR,
            "activate",
        ),
        ("workspaces-activation-v1", "activate-tab"),
    ]
}

/// `config` with the pane runtime's `terminal` activation settings this
/// server selects: the shell and terminal its panes run, and where shell
/// integration lives (when enabled). They replace any the configuration set.
///
/// # Errors
/// The settings do not encode, or the pane runtime's settings are not a
/// table.
fn with_pane_runtime_terminal(
    mut config: BmuxConfig,
    paths: &ConfigPaths,
    pane_shell_integration_override: Option<bool>,
) -> Result<BmuxConfig> {
    use bmux_pane_runtime_plugin_api::{PaneImageSettings, PaneRuntimePluginConfig};
    let images = &config.behavior.images;
    let plugin_config = PaneRuntimePluginConfig {
        shell: resolve_pane_runtime_shell(&config),
        pane_term: resolve_pane_runtime_term(&config),
        // Execution-side protocol support is independent of whether a frontend
        // negotiates semantic paste capture with its outer terminal.
        bracketed_paste: true,
        shell_integration_root: pane_shell_integration_override
            .unwrap_or(config.behavior.pane_shell_integration)
            .then(|| paths.state_dir().join("runtime").join("shell-integration")),
        scrollback_rows: config.general.scrollback_limit,
        colors: reported_terminal_colors(&config.behavior.terminal_colors),
        images: PaneImageSettings {
            enabled: images.enabled,
            max_image_bytes: images.max_image_bytes,
            max_images_per_pane: images.max_images_per_pane,
            max_pane_image_bytes: images.max_pane_image_bytes,
            max_total_image_bytes: images.max_total_image_bytes,
            compression_level: config.behavior.compression.level,
        },
    };
    let terminal = bmux_toml::to_value(&plugin_config).map_err(|error| {
        bmux_error::err!("pane runtime terminal settings do not encode: {error}")
    })?;
    let settings = config
        .plugins
        .settings
        .entry("bmux.pane_runtime".to_owned())
        .or_insert_with(|| bmux_toml::Value::Table(bmux_toml::Table::new()));
    let bmux_toml::Value::Table(settings) = settings else {
        bmux_error::bail!("`plugins.settings.\"bmux.pane_runtime\"` must be a table");
    };
    settings.insert("terminal".to_owned(), terminal);
    Ok(config)
}

/// The colors panes report to programs (`behavior.terminal_colors`); a malformed color is
/// reported once and left to the profile.
fn reported_terminal_colors(
    colors: &bmux_config::TerminalColorsConfig,
) -> bmux_terminal_protocol::ReportedColors {
    bmux_terminal_protocol::ReportedColors::parse(
        colors.foreground.as_deref(),
        colors.background.as_deref(),
        &colors.palette,
    )
    .unwrap_or_else(|error| {
        switchy_log::warn!(%error, "behavior.terminal_colors ignored");
        bmux_terminal_protocol::ReportedColors::default()
    })
}

fn resolve_pane_runtime_shell(config: &BmuxConfig) -> String {
    if let Some(shell) = config.general.default_shell.as_ref()
        && !shell.trim().is_empty()
    {
        return shell.clone();
    }
    // Git Bash and MSYS export `SHELL` as a POSIX path native Windows cannot run.
    if let Ok(shell) = switchy_env::var("SHELL")
        && !shell.trim().is_empty()
        && !(cfg!(windows) && shell.starts_with('/'))
    {
        return shell;
    }
    if cfg!(windows) {
        windows_default_shell(
            switchy_env::var_os("PATH").as_deref(),
            switchy_env::var_os("COMSPEC"),
        )
    } else {
        "/bin/sh".to_string()
    }
}

/// The shell Windows terminals default to: PowerShell 7, then Windows
/// PowerShell, then the command interpreter (`COMSPEC`, else `cmd.exe`).
fn windows_default_shell(
    path: Option<&std::ffi::OsStr>,
    comspec: Option<std::ffi::OsString>,
) -> String {
    let found = |program: &str| {
        path.into_iter()
            .flat_map(std::env::split_paths)
            .map(|directory| directory.join(program))
            .find(|candidate| switchy_fs::is_absolute(candidate) && candidate.is_file())
    };
    ["pwsh.exe", "powershell.exe"]
        .into_iter()
        .find_map(found)
        .and_then(|program| program.into_os_string().into_string().ok())
        .or_else(|| {
            comspec
                .and_then(|comspec| comspec.into_string().ok())
                .filter(|comspec| !comspec.trim().is_empty())
        })
        .unwrap_or_else(|| "cmd.exe".to_string())
}

fn resolve_pane_runtime_term(config: &BmuxConfig) -> String {
    const FALLBACKS: &[&str] = &["xterm-256color", "screen-256color"];
    let configured = config.behavior.pane_term.trim();
    let candidate = if configured.is_empty() {
        "xterm-256color"
    } else {
        configured
    };
    if check_terminfo_available(candidate) {
        return candidate.to_string();
    }
    for fallback in FALLBACKS {
        if *fallback != candidate && check_terminfo_available(fallback) {
            warn!(
                "pane TERM '{}' terminfo not installed; falling back to '{}'",
                candidate, fallback
            );
            return (*fallback).to_string();
        }
    }
    warn!(
        "pane TERM '{}' terminfo not installed and no fallback found; using as-is",
        candidate
    );
    candidate.to_string()
}

fn check_terminfo_available(term: &str) -> bool {
    switchy_process::Command::new("infocmp")
        .arg(term)
        .stdout(switchy_process::Stdio::null())
        .stderr(switchy_process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn rolling_start_override_args(
    rolling_enabled_override: Option<bool>,
    options: &RecordingRollingStartOptions,
    pane_shell_integration_override: Option<bool>,
) -> Vec<String> {
    let mut args = Vec::new();

    if let Some(enabled) = rolling_enabled_override {
        args.push(if enabled {
            "--rolling-recording".to_string()
        } else {
            "--no-rolling-recording".to_string()
        });
    }

    if let Some(window_secs) = options.window_secs {
        args.push("--rolling-window-secs".to_string());
        args.push(window_secs.to_string());
    }

    if let Some(event_kinds) = options.event_kinds.as_deref() {
        for kind in event_kinds {
            args.push("--rolling-event-kind".to_string());
            args.push(recording_event_kind_flag_value(*kind).to_string());
        }
    }

    push_bool_override_flag(
        &mut args,
        options.capture_input,
        "--rolling-capture-input",
        "--no-rolling-capture-input",
    );
    push_bool_override_flag(
        &mut args,
        options.capture_output,
        "--rolling-capture-output",
        "--no-rolling-capture-output",
    );
    push_bool_override_flag(
        &mut args,
        options.capture_events,
        "--rolling-capture-events",
        "--no-rolling-capture-events",
    );
    push_bool_override_flag(
        &mut args,
        options.capture_protocol_replies,
        "--rolling-capture-protocol-replies",
        "--no-rolling-capture-protocol-replies",
    );
    push_bool_override_flag(
        &mut args,
        options.capture_images,
        "--rolling-capture-images",
        "--no-rolling-capture-images",
    );
    push_bool_override_flag(
        &mut args,
        pane_shell_integration_override,
        "--pane-shell-integration",
        "--no-pane-shell-integration",
    );

    args
}

fn push_bool_override_flag(
    args: &mut Vec<String>,
    value: Option<bool>,
    positive: &str,
    negative: &str,
) {
    if let Some(value) = value {
        args.push(if value {
            positive.to_string()
        } else {
            negative.to_string()
        });
    }
}

const fn recording_event_kind_flag_value(kind: RecordingEventKind) -> &'static str {
    match kind {
        RecordingEventKind::PaneInputRaw => "pane-input-raw",
        RecordingEventKind::PaneOutputRaw => "pane-output-raw",
        RecordingEventKind::ProtocolReplyRaw => "protocol-reply-raw",
        RecordingEventKind::PaneImage => "pane-image",
        RecordingEventKind::ServerEvent => "server-event",
        RecordingEventKind::RequestStart => "request-start",
        RecordingEventKind::RequestDone => "request-done",
        RecordingEventKind::RequestError => "request-error",
        RecordingEventKind::Custom => "custom",
    }
}

pub(super) async fn run_session_attach(
    target: Option<&str>,
    follow: Option<&str>,
    global: bool,
    connection_context: ConnectionContext<'_>,
) -> Result<u8> {
    switchy_log::info!(
        target = target.unwrap_or(""),
        follow = follow.unwrap_or(""),
        global,
        "attach.bootstrap.explicit_start"
    );
    if let Ok(config) = BmuxConfig::load() {
        super::priority::apply_process_interactive_priority(&config.performance.scheduling);
        super::render_cli::limit_simd(&config.rendering);
    }
    let provider = super::attach::provider::resolve(target)?;
    if !provider.requires_fallback_client() {
        let reopen = provider.reopener(None);
        let session = provider
            .open(
                None,
                bmux_client::AttachProviderOpenContext {
                    fallback_client: None,
                    endpoint_connector: Some(std::sync::Arc::new(CliAttachEndpointConnector)),
                    viewport: bmux_terminal::terminal::size().ok(),
                },
            )
            .await?;
        return Box::pin(
            super::attach::runtime::run_session_attach_with_provider_session(
                session, target, follow, global, None, None, reopen,
            ),
        )
        .await
        .map(|outcome| outcome.status_code);
    }
    let selected = crate::connection::SelectedTarget::resolve(connection_context).await?;
    // The stale-build policy is about this machine's server.
    if selected.is_local() {
        crate::connection::apply_stale_build_policy(ConnectionPolicyScope::Normal)?;
    }
    let client = selected.connect("bmux-cli-attach").await?;
    switchy_log::info!("attach.bootstrap.explicit_connected");
    let reconnect = explicit_attach_reconnect(&client);
    run_session_attach_with_client(client, target, follow, global, None, Some(reconnect))
        .await
        .map(|outcome| outcome.status_code)
}

/// A readable attach failure that keeps the client error, so the attach loop
/// can still tell a slow server from a lost connection (see
/// [`crate::connection::ReadableClientError`]).
pub(super) fn map_attach_client_error(error: ClientError) -> bmux_error::Error {
    let message = match &error {
        ClientError::ServerError {
            code: bmux_ipc::ErrorCode::AlreadyExists,
            ..
        } => "attach failed: session already has an active attached client".to_string(),
        ClientError::ServerError { message, .. } => format!("attach failed: {message}"),
        _ => return map_client_connect_error(error),
    };
    crate::connection::readable_client_error(message, error)
}

pub(super) fn map_cli_client_error(error: ClientError) -> bmux_error::Error {
    map_client_connect_error(error)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LogProcessScope {
    Server,
    Client,
    Command,
}

fn log_initialized(scope: LogProcessScope, mode: DiagnosticLogMode, file_only: bool) {
    switchy_log::info!(
        scope = ?scope,
        mode = ?mode,
        file_only,
        pid = switchy_process::id(),
        "logging.initialized"
    );
}

/// Start logging as `config` says, or as the configuration on disk does.
pub(super) fn init_logging(
    config: Option<&BmuxConfig>,
    verbose: bool,
    cli_level: Option<LogLevel>,
    file_only: bool,
    scope: LogProcessScope,
) -> Option<RuntimeLoggingHandle> {
    let configured = switchy_env::var_os("BMUX_LOG_LEVEL");
    let level = resolve_log_level(
        verbose,
        cli_level,
        configured.as_ref().and_then(|level| level.to_str()),
    );
    let event_level = event_level(level);
    let _ = EFFECTIVE_LOG_LEVEL.with(|level| level.set(event_level));

    let paths = resolve_logging_paths();
    let runtime_level = match level {
        LogLevel::Error => "error",
        LogLevel::Warn => "warn",
        LogLevel::Info => "info",
        LogLevel::Debug => "debug",
        LogLevel::Trace => "trace",
    };
    let config = config.map_or_else(
        || Cow::Owned(BmuxConfig::load().unwrap_or_default()),
        Cow::Borrowed,
    );
    let mode = log_mode_for_scope(&config, scope);
    let stderr_level = stderr_log_level(
        file_only,
        verbose || log_level_requested(super::script_name::arguments(), configured),
        event_level,
    );
    if mode == DiagnosticLogMode::Segmented {
        match init_segmented_logging(&paths, &config, scope, runtime_level, stderr_level) {
            Ok(handle) => {
                if let RuntimeLoggingHandle::Diagnostic {
                    handle: control_handle,
                    ..
                } = &handle
                {
                    let _ = LOG_CONTROL.with(|control| control.set(control_handle.control()));
                }
                log_initialized(scope, mode, file_only);
                return Some(handle);
            }
            Err(error) => {
                switchy_process::eprintln!(
                    "bmux warning: failed to initialize segmented logging: {error}"
                );
            }
        }
        return None;
    }

    let mut log_config = moosicbox_log_runtime::switchy_init::InitConfig::new(&paths);
    log_config.default_env_filter = Some(default_log_filter(runtime_level));
    // The library's stderr sink logs at the file's level; this one is filtered on
    // its own (see `stderr_log_level`). Its file sink never rotates.
    log_config.sinks.stderr = false;
    let mut background = Vec::new();
    let mut file = None;
    if mode == DiagnosticLogMode::Unified {
        let opened = moosicbox_log_runtime::ensure_paths(&paths)
            .map_err(Into::into)
            .and_then(|()| unified_file_layer(log_files(&paths, &config, scope, mode)));
        match opened {
            Ok((layer, queued, handle)) => {
                log_config.extra_layers.push(Box::new(layer));
                background.push(queued);
                file = Some(handle);
            }
            Err(error) => {
                switchy_process::eprintln!(
                    "bmux warning: failed to initialize file logging: {error}"
                );
                return None;
            }
        }
    }
    if let Some(level) = stderr_level {
        let (layer, queued) = stderr_layer(level, scope);
        log_config.extra_layers.push(Box::new(layer));
        background.extend(queued);
    }
    let (writers, background): (Vec<_>, Vec<_>) = background.into_iter().unzip();
    match moosicbox_log_runtime::switchy_init::init(log_config) {
        Ok(handle) => {
            flush_on_panic(writers);
            log_initialized(scope, mode, file_only);
            return Some(RuntimeLoggingHandle::Moosicbox {
                _handle: handle,
                _file: file,
                _background: background,
            });
        }
        Err(error) => {
            switchy_process::eprintln!("bmux warning: failed to initialize file logging: {error}");
        }
    }
    None
}

/// The level a command's log lines reach the terminal at, or `None` for none.
///
/// Commands that enter raw terminal mode (attach, connect, join, etc.) never
/// write to stderr: it would corrupt the TUI. Other commands show warnings and
/// errors; their informational lines go only to the log file unless a level was
/// asked for (`--log-level`, `--verbose`, `BMUX_LOG_LEVEL`), so a command's own
/// output is not interleaved with startup records.
const fn stderr_log_level(file_only: bool, requested: bool, level: Level) -> Option<Level> {
    if file_only {
        None
    } else if requested {
        Some(level)
    } else {
        Some(Level::WARN)
    }
}

/// Whether the command line or environment asked for a log level.
fn log_level_requested(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    env_level: Option<std::ffi::OsString>,
) -> bool {
    env_level.is_some_and(|level| !level.is_empty())
        || args.into_iter().any(|arg| {
            arg.to_str().is_some_and(|arg| {
                arg == "--log-level"
                    || arg.starts_with("--log-level=")
                    || arg == "--verbose"
                    || arg == "-v"
            })
        })
}

/// The layer writing to standard error, and its queue if it has one.
///
/// The background server's standard error is a file, so its lines are queued: a
/// slow disk must not hold up the thread that logs. A command's lines are
/// written at once, in order with its own output.
fn stderr_layer(
    level: Level,
    scope: LogProcessScope,
) -> (FmtLayer, Option<(BackgroundWriter, BackgroundGuard)>) {
    use switchy_process::IsTerminal as _;
    let queue = match scope {
        LogProcessScope::Server => BackgroundWriter::start(
            "bmux-stderr-log",
            QueueLimit::default(),
            switchy_process::stderr(),
            |count| format!("bmux: {count} log lines were dropped here\n").into_bytes(),
        )
        .ok(),
        LogProcessScope::Client | LogProcessScope::Command => None,
    };
    let layer = match &queue {
        Some((writer, _)) => {
            let writer = writer.clone();
            FmtLayer::new(move || writer.clone())
        }
        None => FmtLayer::new(switchy_process::stderr),
    };
    (
        layer
            .with_timer(Clock(switchy_time::now))
            .with_ansi(switchy_process::stderr().is_terminal())
            .with_level(LevelFilter::from_level(level)),
        queue,
    )
}

/// Write out what `writers` have queued when a thread panics, so that the last
/// lines before a crash reach the disk. Waits a moment at most.
#[cfg(not(feature = "simulator"))]
fn flush_on_panic(writers: Vec<BackgroundWriter>) {
    const WAIT: std::time::Duration = std::time::Duration::from_millis(500);
    if writers.is_empty() {
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        previous(panic);
        let deadline = switchy_time::Instant::now() + WAIT;
        for writer in &writers {
            writer.flush(deadline.saturating_duration_since(switchy_time::Instant::now()));
        }
    }));
}

/// A simulation's processes share one hook, which is not theirs to change: it would write out the
/// logs of every process there was, of other machines and runs too, for whichever panics.
#[cfg(feature = "simulator")]
fn flush_on_panic(_writers: Vec<BackgroundWriter>) {}

const fn log_mode_for_scope(config: &BmuxConfig, scope: LogProcessScope) -> DiagnosticLogMode {
    match scope {
        LogProcessScope::Server => config_log_mode(config.logs.server.mode),
        LogProcessScope::Client => config_log_mode(config.logs.client.mode),
        LogProcessScope::Command => DiagnosticLogMode::Unified,
    }
}

const fn config_log_mode(mode: bmux_config::DiagnosticLogModeConfig) -> DiagnosticLogMode {
    match mode {
        bmux_config::DiagnosticLogModeConfig::Segmented => DiagnosticLogMode::Segmented,
        bmux_config::DiagnosticLogModeConfig::Unified => DiagnosticLogMode::Unified,
        bmux_config::DiagnosticLogModeConfig::Off => DiagnosticLogMode::Off,
    }
}

/// Where a process logs to, and how much of it is kept.
fn log_files(
    paths: &moosicbox_log_runtime::LogRuntimePaths,
    config: &BmuxConfig,
    scope: LogProcessScope,
    mode: DiagnosticLogMode,
) -> DiagnosticLogConfig {
    const MIB: u64 = 1024 * 1024;
    let logs = &config.logs;
    let (kind, run_dir, unified_prefix, limits) = match scope {
        LogProcessScope::Client => ("client", "clients", "bmux-client", logs.client_limits()),
        LogProcessScope::Server => ("server", "server", "bmux", logs.server_limits()),
        // A server that writes to the same file sets its limits.
        LogProcessScope::Command
            if config_log_mode(logs.server.mode) == DiagnosticLogMode::Unified =>
        {
            ("command", "commands", "bmux", logs.server_limits())
        }
        LogProcessScope::Command => ("command", "commands", "bmux", logs.command_limits()),
    };
    let (root_dir, file_prefix) = if mode == DiagnosticLogMode::Segmented {
        (paths.log_dir.join(run_dir), kind)
    } else {
        (paths.log_dir.clone(), unified_prefix)
    };
    DiagnosticLogConfig {
        root_dir,
        kind: kind.to_owned(),
        file_prefix: file_prefix.to_owned(),
        run_id: format!("{}-{}", switchy_process::id(), Uuid::new_v4()),
        mode,
        segment_bytes: (limits.segment_mb as u64).saturating_mul(MIB),
        retention_days: limits.retention_days,
        max_total_bytes: (limits.max_total_mb as u64).saturating_mul(MIB),
        prune_interval: std::time::Duration::from_secs(logs.prune_interval_secs),
        subject_id: None,
    }
}

/// The layer writing to the file that processes share, its queue, and the
/// handle of the file, to be dropped after the queue.
fn unified_file_layer(
    config: DiagnosticLogConfig,
) -> bmux_error::Result<(
    FmtLayer,
    (BackgroundWriter, BackgroundGuard),
    DiagnosticLogHandle,
)> {
    // What is queued is written at once, and must fit a segment, with the line
    // that reports what was dropped.
    let half = usize::try_from(config.segment_limit().bytes / 2).unwrap_or(usize::MAX);
    let limit = QueueLimit {
        lines: 128_000,
        bytes: QueueLimit::default().bytes.min(half),
    };
    let (file, handle) = DiagnosticLogWriter::start(config)?;
    let queue = BackgroundWriter::start("bmux-log", limit, file, |count| {
        format!("bmux: {count} log lines were dropped here\n").into_bytes()
    })?;
    let writer = queue.0.clone();
    let layer = FmtLayer::new(move || writer.clone())
        .with_timer(Clock(switchy_time::now))
        .with_ansi(false)
        .with_target(false);
    Ok((layer, queue, handle))
}

fn init_segmented_logging(
    paths: &moosicbox_log_runtime::LogRuntimePaths,
    config: &BmuxConfig,
    scope: LogProcessScope,
    runtime_level: &str,
    stderr_level: Option<Level>,
) -> bmux_error::Result<RuntimeLoggingHandle> {
    let files = log_files(paths, config, scope, DiagnosticLogMode::Segmented);
    let (writer, handle) = DiagnosticLogWriter::start(files)?;
    let (non_blocking_writer, guard) = moosicbox_log_runtime::writer::non_blocking(writer);
    let filter = Filter::try_new(&default_log_filter(runtime_level))?;
    let mut layers: Vec<Box<dyn Layer>> = vec![Box::new(
        FmtLayer::new(non_blocking_writer).with_timer(Clock(switchy_time::now)),
    )];
    let mut background = Vec::new();
    if let Some(level) = stderr_level {
        let (layer, queued) = stderr_layer(level, scope);
        layers.push(Box::new(layer));
        background.extend(queued);
    }
    if let Some((diagnostics, guard)) =
        OperationalDiagnosticsLayer::new(config.diagnostics.clone(), &paths.state_dir)
    {
        background.push((diagnostics.writer().clone(), guard));
        layers.push(Box::new(diagnostics));
    }
    let (writers, background): (Vec<_>, Vec<_>) = background.into_iter().unzip();
    moosicbox_log_runtime::switchy_init::install(Registry::new(filter, layers))?;
    flush_on_panic(writers);
    Ok(RuntimeLoggingHandle::Diagnostic {
        _guard: guard,
        handle,
        _background: background,
    })
}

fn resolve_logging_paths() -> moosicbox_log_runtime::LogRuntimePaths {
    let mut paths =
        moosicbox_log_runtime::resolve_paths(&moosicbox_log_runtime::LogRuntimePathsConfig {
            app_name: "bmux",
            state_dir_env: "BMUX_STATE_DIR",
            log_dir_env: "BMUX_LOG_DIR",
        });

    if switchy_env::var_os("BMUX_LOG_DIR").is_none()
        && let Some(state_dir) = switchy_env::var_os("BMUX_STATE_DIR")
    {
        paths.log_dir = PathBuf::from(state_dir).join("logs");
    }

    paths
}

/// The log filter when `RUST_LOG` names none: bmux's own targets, plus
/// `switchy_p2p`'s, whose relay refusals and fallbacks (`p2p.iroh.relay.*`)
/// tell why remote connections reach a host the way they do.
fn default_log_filter(runtime_level: &str) -> String {
    format!("bmux={runtime_level},switchy_p2p={runtime_level}")
}

#[cfg(test)]
mod tests {
    #[allow(clippy::wildcard_imports)]
    use super::*;
    use crate::runtime::session_cli::attach_quit_failure_status;
    use bmux_client::ClientError;
    use bmux_ipc::ErrorCode;
    use bmux_ipc::transport::IpcTransportError;

    #[test]
    fn typed_keystrokes_ride_the_express_lane() {
        let routes = express_interactive_service_routes();
        assert!(routes.contains(&(
            bmux_pane_runtime_plugin_api::pane_runtime_commands::INTERFACE_ID_STR,
            "pane-direct-input",
        )));
        assert!(routes.contains(&(
            bmux_pane_runtime_plugin_api::attach_runtime_commands::INTERFACE_ID_STR,
            "attach-input",
        )));
        let unique: std::collections::BTreeSet<_> = routes.iter().collect();
        assert_eq!(unique.len(), routes.len());
    }

    #[test]
    fn the_default_log_filter_keeps_relay_refusals_and_fallbacks() {
        let filter = Filter::try_new(&default_log_filter("info")).unwrap();
        let event = |target, level| {
            switchy_log::Metadata::new(
                "event",
                target,
                level,
                Some(target),
                None,
                None,
                &[],
                switchy_log::Kind::Event,
            )
        };
        for (target, level) in [
            ("switchy_p2p::iroh::fallback", Level::WARN),
            ("switchy_p2p::iroh::fallback", Level::INFO),
            ("bmux_cli::runtime", Level::INFO),
        ] {
            assert!(filter.enabled(&event(target, level)), "{target} {level:?}");
        }
        assert!(!filter.enabled(&event("switchy_p2p::iroh", Level::DEBUG)));
        assert!(!filter.enabled(&event("iroh::endpoint", Level::WARN)));
    }

    #[test]
    fn command_logs_reach_stderr_only_as_warnings_unless_a_level_is_asked_for() {
        assert_eq!(
            stderr_log_level(false, false, Level::INFO),
            Some(Level::WARN)
        );
        assert_eq!(
            stderr_log_level(false, true, Level::DEBUG),
            Some(Level::DEBUG)
        );
        assert_eq!(stderr_log_level(true, true, Level::DEBUG), None);
        assert_eq!(stderr_log_level(true, false, Level::INFO), None);
    }

    #[test]
    fn a_log_level_is_asked_for_by_flag_or_environment() {
        let args = |list: &[&str]| {
            list.iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
        };
        assert!(!log_level_requested(
            args(&["bmux", "remote", "status"]),
            None
        ));
        assert!(!log_level_requested(args(&["bmux"]), Some("".into())));
        assert!(log_level_requested(args(&["bmux"]), Some("debug".into())));
        assert!(log_level_requested(
            args(&["bmux", "--log-level", "info", "remote", "status"]),
            None
        ));
        assert!(log_level_requested(
            args(&["bmux", "--log-level=trace"]),
            None
        ));
        assert!(log_level_requested(args(&["bmux", "-v", "list"]), None));
        assert!(log_level_requested(args(&["bmux", "--verbose"]), None));
    }

    /// The records BMUX writes in each logging setup, as the pinned output below expects.
    fn emit_pinned_records() {
        let error = std::io::Error::other("disk on fire");
        switchy_log::info!(target: "bmux", "pin plain");
        switchy_log::debug!(
            count = 3_usize,
            name = "quoted",
            shown = %"display",
            list = ?vec![1, 2],
            flag = true,
            "pin fields {}",
            1
        );
        switchy_log::trace!("pin trace");
        switchy_log::warn!(%error, "pin warned");
        switchy_log::error!(error = %error, bmux.component = "pin.component", "pin error");
        switchy_log::warn!(target: "attach.image", "pin custom target");
        switchy_log::warn!(target: "iroh::net", "pin third party");
        let span = switchy_log::info_span!("pin_op", id = 7, late = switchy_log::field::Empty);
        let entered = span.enter();
        switchy_log::warn!("pin in span");
        span.record("late", "recorded");
        switchy_log::info!(step = 2, "pin after record");
        let inner = switchy_log::trace_span!("pin_inner", depth = 1);
        inner.in_scope(|| switchy_log::error!("pin inner"));
        let debug_span = switchy_log::debug_span!("pin_debug_span", k = "v");
        debug_span.in_scope(|| switchy_log::warn!("pin in debug span"));
        drop(entered);
        switchy_log::info!("pin control \x1b[31m red");
    }

    /// Logs `emit_pinned_records` in a fresh process with `env`; what reached stderr, the
    /// log files and the diagnostics file, timestamps removed.
    fn pinned_output(scope: &str, env: &[(&str, &str)]) -> String {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mut command = switchy_process::Command::new(switchy_env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "runtime::bootstrap::tests::logging_output_is_pinned",
                "--nocapture",
            ])
            .env("BMUX_TEST_PINNED_LOG_CHILD", scope)
            .env("BMUX_CONFIG_DIR", root.path().join("config"))
            .env("BMUX_STATE_DIR", root.path().join("state"))
            .env("BMUX_LOG_DIR", root.path().join("logs"))
            .env_remove("RUST_LOG")
            .env_remove("MOOSICBOX_LOG")
            .env_remove("BMUX_LOG_LEVEL")
            .env_remove("NO_COLOR");
        for (key, value) in env {
            command.env(key, value);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let pinned = |text: &str| {
            text.lines()
                .filter(|line| line.contains("pin "))
                .map(|line| {
                    let line = line.split_once(' ').map_or(line, |(timestamp, rest)| {
                        if timestamp.ends_with('Z') { rest } else { line }
                    });
                    let mut line = line.to_owned();
                    if let Some(start) = line.find("\"timestamp_ms\":") {
                        let end = start + line[start..].find(',').unwrap();
                        line.replace_range(start..end, "\"timestamp_ms\":_");
                    }
                    line
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut sections = vec![format!(
            "stderr:\n{}",
            pinned(&String::from_utf8(output.stderr).unwrap())
        )];
        let mut files = Vec::new();
        let mut pending = vec![root.path().to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        files.sort();
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            if text.contains("pin ") {
                let name = file.strip_prefix(root.path()).unwrap().to_string_lossy();
                let name = name.replace('\\', "/");
                // Run directories and segment names carry the process id and a fresh UUID.
                let mut name = name.split('_').next().unwrap().to_owned();
                if let Some(start) = name.find("runs/") {
                    let end = start + 5 + name[start + 5..].find('/').unwrap();
                    name.replace_range(start + 5..end, "<run>");
                }
                sections.push(format!("{name}:\n{}", pinned(&text)));
            }
        }
        sections.join("\n")
    }

    #[test]
    fn logging_output_is_pinned() {
        if let Some(scope) = switchy_env::var_os("BMUX_TEST_PINNED_LOG_CHILD") {
            let (level, file_only, scope) = match scope.to_str().unwrap() {
                "command" => (LogLevel::Info, false, LogProcessScope::Command),
                "server" => (LogLevel::Debug, true, LogProcessScope::Server),
                other => panic!("unknown scope {other}"),
            };
            let _logging_guard = init_logging(None, false, Some(level), file_only, scope)
                .expect("initialize logging");
            emit_pinned_records();
            return;
        }
        let actual = [
            ("command", &[][..]),
            ("command", &[("BMUX_LOG_LEVEL", "debug")][..]),
            ("command", &[("RUST_LOG", "warn,bmux_cli=trace")][..]),
            ("server", &[][..]),
        ]
        .map(|(scope, env)| format!("=== {scope} {env:?}\n{}", pinned_output(scope, env)))
        .join("\n");
        if let Some(path) = switchy_env::var_os("BMUX_TEST_PINNED_LOG_WRITE") {
            std::fs::write(path, &actual).unwrap();
        }
        if links_can_be_made() {
            assert_eq!(actual, PINNED_LOG_OUTPUT);
        } else {
            eprintln!("without the links to the latest log: this user may make none");
            assert_eq!(actual, without_links(PINNED_LOG_OUTPUT));
        }
    }

    /// Windows lets only administrators make links, and everyone in its developer mode. The logs
    /// do without them then.
    fn links_can_be_made() -> bool {
        #[cfg(windows)]
        {
            let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
            std::os::windows::fs::symlink_file("target", root.path().join("link")).is_ok()
        }
        #[cfg(not(windows))]
        true
    }

    /// `pinned` without the files that are reached through a link.
    fn without_links(pinned: &str) -> String {
        let mut linked = false;
        let kept = pinned.lines().filter(|line| {
            if line.starts_with("===") || line.ends_with(':') {
                linked = line.contains("/latest");
            }
            !linked
        });
        kept.collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn logs_without_links_are_those_of_the_run() {
        let kept = without_links(PINNED_LOG_OUTPUT);
        assert!(!kept.contains("/latest"));
        let files = |pinned: &str| {
            let names = pinned.lines().filter(|line| line.ends_with(':'));
            names.map(str::to_owned).collect::<Vec<_>>()
        };
        let mut expected = files(PINNED_LOG_OUTPUT);
        expected.retain(|name| !name.contains("/latest"));
        assert_eq!(files(&kept), expected);
        assert!(kept.contains("logs/server/runs/<run>/server:\n INFO bmux: pin plain\n"));
        assert!(kept.ends_with(PINNED_LOG_OUTPUT.lines().last().unwrap()));
    }

    /// Written by tracing-subscriber 0.3.23, before BMUX logged through `switchy_log`.
    const PINNED_LOG_OUTPUT: &str = r#"=== command []
stderr:
 WARN bmux_cli::runtime::bootstrap::tests: pin warned error=disk on fire
ERROR bmux_cli::runtime::bootstrap::tests: pin error error=disk on fire bmux.component="pin.component"
 WARN bmux_cli::runtime::bootstrap::tests: pin in span
ERROR bmux_cli::runtime::bootstrap::tests: pin inner
 WARN bmux_cli::runtime::bootstrap::tests: pin in debug span
logs/bmux.log:
 INFO pin plain
 WARN pin warned error=disk on fire
ERROR pin error error=disk on fire bmux.component="pin.component"
 WARN pin_op{id=7}: pin in span
 INFO pin_op{id=7 late="recorded"}: pin after record step=2
ERROR pin_op{id=7 late="recorded"}: pin inner
 WARN pin_op{id=7 late="recorded"}: pin in debug span
 INFO pin control \x1b[31m red
=== command [("BMUX_LOG_LEVEL", "debug")]
stderr:
 INFO bmux: pin plain
 WARN bmux_cli::runtime::bootstrap::tests: pin warned error=disk on fire
ERROR bmux_cli::runtime::bootstrap::tests: pin error error=disk on fire bmux.component="pin.component"
 WARN pin_op{id=7}: bmux_cli::runtime::bootstrap::tests: pin in span
 INFO pin_op{id=7 late="recorded" late="recorded"}: bmux_cli::runtime::bootstrap::tests: pin after record step=2
ERROR pin_op{id=7 late="recorded" late="recorded"}: bmux_cli::runtime::bootstrap::tests: pin inner
 WARN pin_op{id=7 late="recorded" late="recorded"}: bmux_cli::runtime::bootstrap::tests: pin in debug span
 INFO bmux_cli::runtime::bootstrap::tests: pin control \x1b[31m red
logs/bmux.log:
 INFO pin plain
 WARN pin warned error=disk on fire
ERROR pin error error=disk on fire bmux.component="pin.component"
 WARN pin_op{id=7}: pin in span
 INFO pin_op{id=7 late="recorded" late="recorded"}: pin after record step=2
ERROR pin_op{id=7 late="recorded" late="recorded"}: pin inner
 WARN pin_op{id=7 late="recorded" late="recorded"}: pin in debug span
 INFO pin control \x1b[31m red
=== command [("RUST_LOG", "warn,bmux_cli=trace")]
stderr:
 WARN bmux_cli::runtime::bootstrap::tests: pin warned error=disk on fire
ERROR bmux_cli::runtime::bootstrap::tests: pin error error=disk on fire bmux.component="pin.component"
 WARN attach.image: pin custom target
 WARN iroh::net: pin third party
 WARN bmux_cli::runtime::bootstrap::tests: pin in span
ERROR bmux_cli::runtime::bootstrap::tests: pin inner
 WARN bmux_cli::runtime::bootstrap::tests: pin in debug span
logs/bmux.log:
DEBUG pin fields 1 count=3 name="quoted" shown=display list=[1, 2] flag=true
TRACE pin trace
 WARN pin warned error=disk on fire
ERROR pin error error=disk on fire bmux.component="pin.component"
 WARN pin custom target
 WARN pin third party
 WARN pin_op{id=7}: pin in span
 INFO pin_op{id=7 late="recorded"}: pin after record step=2
ERROR pin_op{id=7 late="recorded"}:pin_inner{depth=1}: pin inner
 WARN pin_op{id=7 late="recorded"}:pin_debug_span{k="v"}: pin in debug span
 INFO pin control \x1b[31m red
=== server []
stderr:

logs/server/latest/latest.log:
 INFO bmux: pin plain
DEBUG bmux_cli::runtime::bootstrap::tests: pin fields 1 count=3 name="quoted" shown=display list=[1, 2] flag=true
 WARN bmux_cli::runtime::bootstrap::tests: pin warned error=disk on fire
ERROR bmux_cli::runtime::bootstrap::tests: pin error error=disk on fire bmux.component="pin.component"
 WARN pin_op{id=7}: bmux_cli::runtime::bootstrap::tests: pin in span
 INFO pin_op{id=7 late="recorded"}: bmux_cli::runtime::bootstrap::tests: pin after record step=2
ERROR pin_op{id=7 late="recorded"}: bmux_cli::runtime::bootstrap::tests: pin inner
 WARN pin_op{id=7 late="recorded"}:pin_debug_span{k="v"}: bmux_cli::runtime::bootstrap::tests: pin in debug span
 INFO bmux_cli::runtime::bootstrap::tests: pin control \x1b[31m red
logs/server/latest/server:
 INFO bmux: pin plain
DEBUG bmux_cli::runtime::bootstrap::tests: pin fields 1 count=3 name="quoted" shown=display list=[1, 2] flag=true
 WARN bmux_cli::runtime::bootstrap::tests: pin warned error=disk on fire
ERROR bmux_cli::runtime::bootstrap::tests: pin error error=disk on fire bmux.component="pin.component"
 WARN pin_op{id=7}: bmux_cli::runtime::bootstrap::tests: pin in span
 INFO pin_op{id=7 late="recorded"}: bmux_cli::runtime::bootstrap::tests: pin after record step=2
ERROR pin_op{id=7 late="recorded"}: bmux_cli::runtime::bootstrap::tests: pin inner
 WARN pin_op{id=7 late="recorded"}:pin_debug_span{k="v"}: bmux_cli::runtime::bootstrap::tests: pin in debug span
 INFO bmux_cli::runtime::bootstrap::tests: pin control \x1b[31m red
logs/server/runs/<run>/latest.log:
 INFO bmux: pin plain
DEBUG bmux_cli::runtime::bootstrap::tests: pin fields 1 count=3 name="quoted" shown=display list=[1, 2] flag=true
 WARN bmux_cli::runtime::bootstrap::tests: pin warned error=disk on fire
ERROR bmux_cli::runtime::bootstrap::tests: pin error error=disk on fire bmux.component="pin.component"
 WARN pin_op{id=7}: bmux_cli::runtime::bootstrap::tests: pin in span
 INFO pin_op{id=7 late="recorded"}: bmux_cli::runtime::bootstrap::tests: pin after record step=2
ERROR pin_op{id=7 late="recorded"}: bmux_cli::runtime::bootstrap::tests: pin inner
 WARN pin_op{id=7 late="recorded"}:pin_debug_span{k="v"}: bmux_cli::runtime::bootstrap::tests: pin in debug span
 INFO bmux_cli::runtime::bootstrap::tests: pin control \x1b[31m red
logs/server/runs/<run>/server:
 INFO bmux: pin plain
DEBUG bmux_cli::runtime::bootstrap::tests: pin fields 1 count=3 name="quoted" shown=display list=[1, 2] flag=true
 WARN bmux_cli::runtime::bootstrap::tests: pin warned error=disk on fire
ERROR bmux_cli::runtime::bootstrap::tests: pin error error=disk on fire bmux.component="pin.component"
 WARN pin_op{id=7}: bmux_cli::runtime::bootstrap::tests: pin in span
 INFO pin_op{id=7 late="recorded"}: bmux_cli::runtime::bootstrap::tests: pin after record step=2
ERROR pin_op{id=7 late="recorded"}: bmux_cli::runtime::bootstrap::tests: pin inner
 WARN pin_op{id=7 late="recorded"}:pin_debug_span{k="v"}: bmux_cli::runtime::bootstrap::tests: pin in debug span
 INFO bmux_cli::runtime::bootstrap::tests: pin control \x1b[31m red
state/diagnostics/events.jsonl:
{"timestamp_ms":_,"level":"WARN","target":"bmux_cli::runtime::bootstrap::tests","component":"bmux_cli::runtime::bootstrap::tests","message":"pin warned","fields":{"error":"disk on fire","message":"pin warned"}}
{"timestamp_ms":_,"level":"ERROR","target":"bmux_cli::runtime::bootstrap::tests","component":"pin.component","message":"pin error","fields":{"bmux.component":"pin.component","error":"disk on fire","message":"pin error"}}
{"timestamp_ms":_,"level":"WARN","target":"bmux_cli::runtime::bootstrap::tests","component":"bmux_cli::runtime::bootstrap::tests","message":"pin in span","fields":{"id":"7","message":"pin in span"}}
{"timestamp_ms":_,"level":"ERROR","target":"bmux_cli::runtime::bootstrap::tests","component":"bmux_cli::runtime::bootstrap::tests","message":"pin inner","fields":{"id":"7","message":"pin inner"}}
{"timestamp_ms":_,"level":"WARN","target":"bmux_cli::runtime::bootstrap::tests","component":"bmux_cli::runtime::bootstrap::tests","message":"pin in debug span","fields":{"id":"7","k":"v","message":"pin in debug span"}}"#;

    #[test]
    fn a_panic_leaves_the_servers_last_lines_on_disk() {
        // The logger and the panic hook are process-global; and the child dies
        // without dropping its logging handle, as in a crash.
        if switchy_env::var_os("BMUX_TEST_PANIC_LOG_CHILD").is_some() {
            let _logging_guard = init_logging(
                None,
                false,
                Some(LogLevel::Info),
                false,
                LogProcessScope::Server,
            )
            .expect("initialize server logging");
            let crashed = switchy_thread::thread::spawn(|| {
                for number in 0..500 {
                    switchy_log::warn!(target: "bmux", number, "before the crash");
                }
                panic!("crash");
            });
            assert!(crashed.join().is_err());
            std::process::abort();
        }
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let output = switchy_process::Command::new(switchy_env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                "runtime::bootstrap::tests::a_panic_leaves_the_servers_last_lines_on_disk",
            ])
            .env("BMUX_TEST_PANIC_LOG_CHILD", "1")
            .env("BMUX_CONFIG_DIR", root.path().join("config"))
            .env("BMUX_STATE_DIR", root.path().join("state"))
            .env("BMUX_LOG_DIR", root.path().join("logs"))
            .env_remove("RUST_LOG")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.matches("before the crash").count(), 500, "{stderr}");
        let events =
            std::fs::read_to_string(root.path().join("state/diagnostics/events.jsonl")).unwrap();
        assert_eq!(events.lines().count(), 500, "{events}");
    }

    #[test]
    fn command_logging_flushes_final_record_on_return() {
        // The tracing subscriber is process-global; use a fresh process so no
        // other test can install it or retain this command's logging handle.
        if switchy_env::var_os("BMUX_TEST_COMMAND_LOG_CHILD").is_some() {
            let _logging_guard = init_logging(
                None,
                false,
                Some(LogLevel::Info),
                true,
                LogProcessScope::Command,
            )
            .expect("initialize command file logging");
            switchy_log::info!(target: "bmux", "command-log-final-record");
            return;
        }
        // The writer's flush on return is bounded (1 s for its worker thread
        // to write the last batch), so a child starved by a loaded machine
        // (this crate's ~900 tests run at once) can lose the record. A
        // record is never written twice; one of a few runs must flush it.
        let mut counts = Vec::new();
        for _ in 0..3 {
            let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
            let status = switchy_process::Command::new(switchy_env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runtime::bootstrap::tests::command_logging_flushes_final_record_on_return",
                ])
                .env("BMUX_TEST_COMMAND_LOG_CHILD", "1")
                .env("BMUX_CONFIG_DIR", root.path().join("config"))
                .env("BMUX_STATE_DIR", root.path().join("state"))
                .env("BMUX_LOG_DIR", root.path().join("logs"))
                .env_remove("RUST_LOG")
                .status()
                .unwrap();
            assert!(status.success());
            let log = std::fs::read_to_string(root.path().join("logs/bmux.log")).unwrap();
            let count = log.matches("command-log-final-record").count();
            assert!(count <= 1, "the final record was written {count} times");
            counts.push(count);
            if count == 1 {
                return;
            }
        }
        panic!("no run flushed the final record: {counts:?}");
    }

    #[test]
    fn windows_default_shell_prefers_powershell_then_command_interpreter() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let (pwsh_dir, legacy_dir) = (root.path().join("pwsh"), root.path().join("legacy"));
        std::fs::create_dir_all(&pwsh_dir).unwrap();
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(legacy_dir.join("powershell.exe"), b"").unwrap();
        let comspec = || Some(std::ffi::OsString::from(r"C:\Windows\System32\cmd.exe"));

        let path = std::env::join_paths([&legacy_dir, &pwsh_dir]).unwrap();
        assert_eq!(
            windows_default_shell(Some(&path), comspec()),
            legacy_dir.join("powershell.exe").to_string_lossy()
        );
        std::fs::write(pwsh_dir.join("pwsh.exe"), b"").unwrap();
        assert_eq!(
            windows_default_shell(Some(&path), comspec()),
            pwsh_dir.join("pwsh.exe").to_string_lossy()
        );

        let empty = std::env::join_paths([root.path()]).unwrap();
        assert_eq!(
            windows_default_shell(Some(&empty), comspec()),
            r"C:\Windows\System32\cmd.exe"
        );
        assert_eq!(windows_default_shell(None, None), "cmd.exe");
        // Relative PATH entries are never searched.
        let relative = std::env::join_paths(["pwsh"]).unwrap();
        assert_eq!(windows_default_shell(Some(&relative), None), "cmd.exe");
    }

    #[switchy_async::test]
    async fn daemon_observation_preserves_starting_owner_then_accepts_readiness_and_exit() {
        use crate::runtime::startup_ownership::StartupOwnership;
        use std::time::Duration;
        use switchy_time::Instant;

        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let paths = ConfigPaths::new(
            root.path().join("config"),
            root.path().join("runtime"),
            root.path().join("data"),
            root.path().join("state"),
        );
        let mut command = ProcessCommand::new(switchy_env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "runtime::startup_ownership::tests::lifecycle_child_before_readiness",
            ])
            .env("BMUX_LIFETIME_TEST_ROOT", root.path());
        let stderr = switchy_fs::sync::File::create(root.path().join("child-stderr.log")).unwrap();
        #[cfg(any(unix, feature = "simulator"))]
        let mut child = spawn_daemon(&mut command, stderr).unwrap();
        // The test runner's job forbids the production breakaway.
        #[cfg(all(windows, not(feature = "simulator")))]
        let mut child = spawn_windows_daemon(
            &command,
            stderr,
            bmux_windows_launch::detached::Job::Callers,
        )
        .unwrap();
        #[cfg(unix)]
        {
            // The actual detachment used by production shields the child from
            // terminal-generated SIGINT sent to the launcher's foreground group.
            let group = unsafe { libc::getpgid(i32::try_from(child.id()).unwrap()) };
            assert_eq!(group, i32::try_from(child.id()).unwrap());
            assert_ne!(group, unsafe { libc::getpgrp() });
        }
        bmux_test_support::wait::until_async(
            "the detached child to claim",
            || {
                assert!(child.try_wait().unwrap().is_none());
                root.path().join("child-claimed").exists()
            },
            || switchy_async::time::sleep(bmux_test_support::wait::POLL_INTERVAL),
        )
        .await;
        let log = root.path().join("startup.log");
        // No overall deadline: pending probes keep waiting until explicit cancellation.
        let pending = observe_daemon_startup(
            &mut child,
            &log,
            std::future::pending::<Result<bool>>,
            async {
                switchy_async::time::sleep(Duration::from_millis(40)).await;
                Ok(())
            },
        )
        .await
        .unwrap();
        assert!(!pending);
        assert!(child.try_wait().unwrap().is_none());
        assert!(StartupOwnership::acquire(&paths).is_err());
        let started = Instant::now();
        assert!(
            observe_daemon_startup(
                &mut child,
                &log,
                || std::future::ready(Ok(started.elapsed() >= Duration::from_secs(6))),
                std::future::pending(),
            )
            .await
            .unwrap()
        );
        assert!(started.elapsed() >= Duration::from_secs(6));
        assert!(StartupOwnership::acquire(&paths).is_err());
        let mut attempts = 0;
        assert!(
            observe_daemon_startup(
                &mut child,
                &log,
                || {
                    attempts += 1;
                    std::future::ready(Ok(attempts >= 3))
                },
                std::future::pending(),
            )
            .await
            .unwrap()
        );
        assert_eq!(attempts, 3);
        assert!(StartupOwnership::acquire(&paths).is_err());
        std::fs::write(root.path().join("release-child"), b"").unwrap();
        assert!(child.wait().unwrap().success());
        std::fs::write(&log, "fixture startup diagnostics").unwrap();
        let error = observe_daemon_startup(
            &mut child,
            &log,
            || async { Ok(true) },
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("background server exited"));
        assert!(error.to_string().contains("fixture startup diagnostics"));
        assert!(StartupOwnership::acquire(&paths).is_ok());
    }

    #[test]
    fn a_starting_server_is_looked_for_often_at_first_and_less_when_it_is_slow() {
        for (waited, delay) in [(0, 5), (250, 5), (1_000, 20), (5_000, 100), (60_000, 100)] {
            assert_eq!(
                super::startup_poll_delay(std::time::Duration::from_millis(waited)),
                std::time::Duration::from_millis(delay)
            );
        }
    }

    #[switchy_async::test]
    async fn startup_log_creates_missing_runtime_directory_and_truncates_on_restart() {
        use std::io::Write;

        let root = switchy_fs::standard::temp_dir::tempdir().expect("temporary directory");
        let runtime_dir = root.path().join("runtimes").join("test");
        assert!(!runtime_dir.exists());
        let mut log = open_server_startup_log(&runtime_dir).expect("open startup log");
        log.write_all(b"startup diagnostics")
            .expect("write diagnostics");
        drop(log);
        let path = runtime_dir.join("server-startup.log");
        assert_eq!(
            std::fs::read(&path).expect("read log"),
            b"startup diagnostics"
        );
        assert_eq!(startup_diagnostics_tail(&path), "startup diagnostics");
        assert!(!root.path().join("server-startup.log").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&runtime_dir)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            let endpoint = bmux_ipc::IpcEndpoint::unix_socket(runtime_dir.join("test.sock"));
            let listener = bmux_ipc::transport::LocalIpcListener::bind(&endpoint)
                .expect("startup-created directory must support secure socket binding");
            drop(listener);
            assert_eq!(
                std::fs::metadata(&path)
                    .expect("log metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        drop(open_server_startup_log(&runtime_dir).expect("reopen startup log"));
        assert_eq!(
            std::fs::read(&path).expect("read truncated log"),
            [] as [u8; 0]
        );
    }

    #[cfg(unix)]
    #[test]
    fn startup_log_allows_shared_ancestors_but_rejects_symlink_artifacts() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let runtime = root.path().join("runtime");
        drop(open_server_startup_log(&runtime).unwrap());
        let log = runtime.join("server-startup.log");
        std::fs::remove_file(&log).unwrap();
        let target = root.path().join("untouched");
        std::fs::write(&target, b"unchanged").unwrap();
        symlink(&target, &log).unwrap();
        assert!(open_server_startup_log(&runtime).is_err());
        assert_eq!(std::fs::read(target).unwrap(), b"unchanged");
    }

    #[test]
    fn startup_log_reports_invalid_runtime_directory() {
        let root = switchy_fs::standard::temp_dir::tempdir().expect("temporary directory");
        let runtime_dir = root.path().join("not-a-directory");
        std::fs::write(&runtime_dir, b"existing file").expect("create blocking file");
        let error = open_server_startup_log(&runtime_dir).expect_err("must reject file");
        assert!(
            error
                .to_string()
                .contains("failed creating server runtime directory")
        );
        assert!(
            error
                .to_string()
                .contains(&runtime_dir.display().to_string())
        );
        assert_eq!(
            std::fs::read(runtime_dir).expect("read existing file"),
            b"existing file"
        );
    }

    #[test]
    fn manual_daemon_child_arguments_preserve_foreground_internal_contract() {
        let arguments =
            server_start_child_arguments(None, &RecordingRollingStartOptions::default(), None);
        let runtime = active_runtime_name();
        assert_eq!(
            arguments,
            [
                "--runtime",
                runtime.as_str(),
                "server",
                "start",
                "--foreground-internal",
            ]
        );
        assert!(!arguments.iter().any(|argument| argument == "--daemon"));
    }

    #[test]
    fn map_attach_client_error_formats_busy_session() {
        let error = map_attach_client_error(ClientError::ServerError {
            code: ErrorCode::AlreadyExists,
            message: "session busy".to_string(),
        });
        assert!(
            error
                .to_string()
                .contains("session already has an active attached client")
        );
    }

    #[test]
    fn map_cli_client_error_formats_transport_not_found() {
        let error = map_cli_client_error(ClientError::Transport(IpcTransportError::Io(
            std::io::Error::from(std::io::ErrorKind::NotFound),
        )));
        let message = error.to_string();

        assert!(message.contains("bmux server is not running"));
        assert!(message.contains("bmux server start --daemon"));
        assert!(message.contains("XDG_RUNTIME_DIR"));
        assert!(message.contains("TMPDIR"));
    }

    #[test]
    fn map_cli_client_error_keeps_non_not_found_errors() {
        let error = map_cli_client_error(ClientError::Transport(IpcTransportError::Io(
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        )));
        let message = error.to_string();

        assert!(message.contains("transport error"));
        assert!(!message.contains("bmux server is not running"));
    }

    #[test]
    fn attach_quit_failure_status_is_actionable_for_policy_errors() {
        let status = attach_quit_failure_status(&ClientError::ServerError {
            code: ErrorCode::InvalidRequest,
            message: "session policy denied for this operation".to_string(),
        });

        assert_eq!(status, "quit blocked by policy");
    }

    #[cfg(unix)]
    #[test]
    fn scoped_daemon_spawn_falls_back_to_direct_spawn_when_wrapper_missing() {
        let root = switchy_fs::standard::temp_dir::tempdir().expect("temp dir");
        let runtime_dir = root.path().join("runtime");
        let missing_wrapper = root.path().join("does-not-exist-systemd-run");
        let direct_program = std::path::Path::new("/bin/sh");
        let direct_args = vec![
            std::ffi::OsString::from("-c"),
            std::ffi::OsString::from("exit 0"),
        ];

        let (mut child, used_scope) = spawn_daemon_with_fallback(
            missing_wrapper.as_os_str(),
            &[std::ffi::OsString::from("--user")],
            direct_program,
            &direct_args,
            true,
            None,
            &runtime_dir,
        )
        .expect("fallback direct spawn should succeed");
        assert!(!used_scope, "expected fallback to clear scope flag");
        let status = child.wait().expect("wait fallback child");
        assert!(status.success(), "fallback direct child should exit 0");
    }
}
