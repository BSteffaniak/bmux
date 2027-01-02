//! Exclusive, compatibility-aware companion startup.
//!
//! Resolution and compatibility policy belong to the caller. This module never
//! discovers executables, selects roots, or removes endpoints. Recovery may stop
//! only an exact owned activation fenced by its execution authority as safe.
//! A successful launch outlives the window; timeout does not authorize killing it.

#[cfg(windows)]
use bmux_windows_launch::detached::Child;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::future::Future;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Child;
use std::process::Command;
#[cfg(any(unix, test))]
use std::process::Stdio;
use std::time::{Duration, Instant};

use bmux_error::{Context, Result, bail};

/// The client profile whose saved hosts bmux uses
/// (`bmux_connections_plugin_client::CLIENT_PROFILE`).
const PAIRINGS_PROFILE: &str = "default";

/// How long a starting companion may show no progress (see [`startup_budget`]).
const MANAGED_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a whole start may take however busy it looks. A first start of an unstripped
/// debug bundle (6 GB) took 52 s on a CI machine.
const MANAGED_STARTUP_LIMIT: Duration = Duration::from_secs(300);
const MANAGED_RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether a companion is started here. On Windows only for those who work on it: the window
/// it is for does not open there yet.
fn managed_supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
        || cfg!(windows) && std::env::var_os("BTERM_WINDOWS_PREVIEW").is_some_and(|on| on == "1")
}

mod native_preparation;
mod process_activity;
mod startup_budget;
mod startup_claim;
mod startup_errors;
mod transport_directory;
pub use native_preparation::NativePreparation;
use startup_budget::StartupBudget;
use startup_claim::{StartupClaim, validate_claim};

/// Prepare native admission before creating a surface. The lease stays on the
/// authenticated connection; attachment gets a separately authenticated peer.
pub async fn prepare_native_configured(
    selection: &crate::runtime_selection::RuntimeSelection,
    configuration: &crate::configuration::ResolvedConfiguration,
) -> Result<(bmux_client::BmuxClient, Option<NativePreparation>)> {
    let mut owner = connect_selection_configured(selection, configuration).await?;
    if selection.managed_identity().is_none() {
        return Ok((owner, None));
    }
    use bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::client;
    let timeout = Duration::from_secs(5);
    let readiness = switchy_async::time::timeout(timeout, client::runtime_readiness(&mut owner))
        .await
        .context("native preparation identity timed out")??;
    authenticate_managed_readiness(selection, &readiness)?;
    let lease = switchy_async::time::timeout(
        timeout,
        client::acquire_managed_preparation(&mut owner, readiness.instance),
    )
    .await
    .context("native preparation admission timed out")??
    .map_err(bmux_error::Error::msg)?;
    bmux_error::ensure!(
        lease.instance == readiness.instance && lease.ttl_seconds >= 3,
        "native preparation returned an invalid instance or lease TTL"
    );
    let preparation = NativePreparation::start(owner, lease);
    let mut attachment = connect_at_paths(&selection.roots().config_paths(), timeout).await?;
    let current = switchy_async::time::timeout(timeout, client::runtime_readiness(&mut attachment))
        .await
        .context("native attachment identity timed out")??;
    authenticate_managed_readiness(selection, &current)?;
    bmux_error::ensure!(
        current.instance == readiness.instance && current.execution_ready && !current.fenced,
        "native attachment target changed after preparation; no attachment attempted"
    );
    Ok((attachment, Some(preparation)))
}

/// Fully resolved launch authority. Arguments must select the same complete
/// roots and endpoint inspected by `probe`; a runtime name alone is insufficient.
#[derive(Debug, Clone)]
pub struct RuntimeLaunchSpec {
    /// Absolute, bundle-verified companion executable (never `current_exe`).
    pub executable: PathBuf,
    /// The verified bytes behind `executable`, checked again and started in its place
    /// where the platform can.
    pub image: Option<crate::compatibility::LaunchImage>,
    /// Complete server command, including explicit root selectors.
    pub arguments: Vec<OsString>,
    /// Deliberately resolved child environment. Ambient variables are cleared.
    pub environment: BTreeMap<OsString, OsString>,
    /// Absolute existing working directory, independent of the window's cwd.
    pub working_directory: PathBuf,
    /// Absolute lock file shared by all launchers of this endpoint. Never unlink.
    pub ownership_file: PathBuf,
    /// Absolute diagnostic file; output must not retain the native window's pipes.
    pub diagnostic_file: PathBuf,
    /// How long the start may show no progress, including lock contention and readiness.
    pub timeout: Duration,
    /// The longest a whole start may take, whatever its progress.
    pub limit: Duration,
    pub poll_interval: Duration,
}

/// Only a missing endpoint or stopped endpoint with a validated ownership receipt
/// permits launch. A held server claim is `Starting`; uncertain/authentication,
/// corrupt metadata and protocol errors remain errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeProbe {
    Absent,
    /// A server process holds the lifecycle claim but has not negotiated readiness.
    Starting,
    Compatible,
    Incompatible(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeLaunchOutcome {
    AlreadyRunning,
    Started { pid: u32 },
}

/// Connect to C's resolved selection, starting only its verified managed companion.
///
/// Uses BMUX's existing durable principal and negotiated IPC handshake. External
/// selections never launch. Only a missing endpoint is absent; refused, busy,
/// denied, stale, corrupt or incompatible endpoints are errors, never replacement
/// authority. All child BMUX selectors are rebuilt from the explicit roots.
///
/// # Errors
/// Any uncertain endpoint, compatibility, configuration, ownership or readiness
/// failure is returned without consulting another runtime or killing a process.
pub async fn connect_selection(
    selection: &crate::runtime_selection::RuntimeSelection,
) -> Result<bmux_client::BmuxClient> {
    connect_selection_inner(selection, None)
        .await
        .with_context(|| {
            format!(
                "selected runtime {}",
                selection.roots().runtime_dir.display()
            )
        })
}

/// Start a managed companion with the same immutable BMUX configuration used by
/// its frontend. A live companion with a different generation is never restarted
/// or silently reconfigured by opening another window.
pub async fn connect_selection_configured(
    selection: &crate::runtime_selection::RuntimeSelection,
    configuration: &crate::configuration::ResolvedConfiguration,
) -> Result<bmux_client::BmuxClient> {
    connect_selection_inner(selection, Some(configuration))
        .await
        .with_context(|| {
            format!(
                "selected runtime {}",
                selection.roots().runtime_dir.display()
            )
        })
}

async fn connect_selection_inner(
    selection: &crate::runtime_selection::RuntimeSelection,
    configuration: Option<&crate::configuration::ResolvedConfiguration>,
) -> Result<bmux_client::BmuxClient> {
    use crate::runtime_selection::RuntimeSelection;
    let roots = selection.roots();
    let paths = roots.config_paths();
    let timeout = MANAGED_RPC_TIMEOUT;
    let (companion, admitted) = match selection {
        RuntimeSelection::External { .. } => {
            let mut client = connect_at_paths(&paths, timeout)
                .await
                .context("attach to explicit external runtime")?;
            let readiness = switchy_async::time::timeout(
                timeout,
                bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::client::runtime_readiness(
                    &mut client,
                ),
            )
            .await
            .context("external runtime readiness timed out")??;
            bmux_error::ensure!(
                readiness.execution_ready && !readiness.fenced,
                "external runtime is not ready: {}; attach-only selection never repairs a runtime",
                readiness
                    .execution_error
                    .as_deref()
                    .unwrap_or("runtime is fenced")
            );
            return Ok(client);
        }
        // Held until this returns: a launch below executes these files.
        RuntimeSelection::Managed { companion, .. } => {
            bmux_error::ensure!(
                managed_supported(),
                "bterm does not support this operating system yet: managed companions run on \
                 Linux and macOS"
            );
            (companion, companion.admit()?)
        }
    };
    transport_directory::ensure_transport_directory(&roots.runtime_dir)?;
    for path in [&roots.config_dir, &roots.data_dir, &roots.state_dir] {
        std::fs::create_dir_all(path)
            .with_context(|| format!("create selected root {}", path.display()))?;
    }
    if let Some(configuration) = configuration
        && let Some(usual) = configuration.inputs.usual_pairings()
        && let Err(error) = bmux_remote_transport::pairings::choose(
            &roots.state_dir,
            &usual,
            PAIRINGS_PROFILE,
            configuration.native.companion.pairings,
        )
    {
        // A window without other computers is better than none.
        eprintln!("bterm: could not choose whose paired computers to use: {error:#}");
    }
    let mut environment = companion_environment();
    for (key, value) in [
        ("BMUX_CONFIG_DIR", &roots.config_dir),
        ("BMUX_RUNTIME_DIR", &roots.runtime_dir),
        ("BMUX_DATA_DIR", &roots.data_dir),
        ("BMUX_STATE_DIR", &roots.state_dir),
    ] {
        environment.insert(key.into(), value.as_os_str().to_owned());
    }
    if let Some(configuration) = configuration {
        environment.insert(
            "BMUX_LOG_DIR".into(),
            configuration.inputs.paths.log_dir.as_os_str().to_owned(),
        );
        // `bmux shaders` in its panes finds what the window draws.
        environment.insert(
            bmux_config::paths::SHADERS_DIR_ENV.into(),
            configuration.inputs.shaders_dir().into(),
        );
    }
    let expected_identity = selection
        .managed_identity()
        .context("managed target identity is missing")?;
    if let Some(configuration) = configuration {
        bmux_error::ensure!(
            expected_identity.configuration_id == configuration.runtime_configuration_id,
            "configuration differs from the generation selected for this companion"
        );
    }
    environment.insert(
        "BMUX_MANAGED_TARGET_IDENTITY".into(),
        serde_json::to_string(expected_identity)?.into(),
    );
    environment.insert(
        "BMUX_MANAGED_TARGET_ID".into(),
        expected_identity.target_id()?.into(),
    );
    let idle_seconds = configuration.map_or(900, |configuration| {
        configuration.native.companion.idle_after_seconds
    });
    environment.insert(
        "BMUX_MANAGED_IDLE_GRACE_SECONDS".into(),
        idle_seconds.to_string().into(),
    );
    let launch_image = companion
        .prepare_launch_image(&admitted, &roots.runtime_dir)
        .context("prepare verified companion launch image")?;
    environment.insert(
        "BMUX_MANAGED_EXECUTABLE_SHA256".into(),
        companion.sha256.clone().into(),
    );
    let mut spec = RuntimeLaunchSpec {
        executable: launch_image,
        image: Some(admitted),
        arguments: ["server", "start", "--foreground-internal"]
            .into_iter()
            .map(OsString::from)
            .collect(),
        environment,
        working_directory: roots.data_dir.clone(),
        ownership_file: roots.runtime_dir.join("companion-startup.lock"),
        diagnostic_file: roots.runtime_dir.join("companion-startup.log"),
        timeout: MANAGED_STARTUP_TIMEOUT,
        limit: MANAGED_STARTUP_LIMIT,
        poll_interval: Duration::from_millis(25),
    };
    // One reconciler per selected generation target, never a durable-root-wide
    // lock: unrelated builds may be running concurrently under storage fencing.
    let reconcile_path = roots.runtime_dir.join("companion-reconcile.lock");
    let mut reconcile_options = OpenOptions::new();
    reconcile_options
        .create(true)
        .truncate(false)
        .read(true)
        .write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        reconcile_options.custom_flags(libc::O_NOFOLLOW);
    }
    let reconcile_lock = reconcile_options.open(&reconcile_path)?;
    // Contention and readiness consume one startup budget, rather than giving
    // contenders only the per-RPC timeout while the owner can take longer.
    let mut budget = StartupBudget::new(&spec);
    wait_for_reconciliation_claim(&reconcile_lock, &mut budget, spec.poll_interval).await?;
    validate_claim(&reconcile_path, &reconcile_lock)?;
    if let Some(identity) = selection.managed_identity() {
        crate::managed_storage::validate_managed_storage_roots(&identity.durable_roots, roots)?;
    }
    let configuration = configuration.map(|configuration| configuration.bmux_toml.as_bytes());
    let config_generation = configuration.map(configuration_digest);
    if let Some(bytes) = configuration {
        let generation = config_generation.as_deref().unwrap();
        let snapshot = roots
            .runtime_dir
            .join(format!("configuration-{generation}.toml"));
        write_configuration_snapshot(&snapshot, bytes)?;
        spec.arguments.splice(
            0..0,
            [OsString::from("--config"), snapshot.into_os_string()],
        );
        // A snapshot already contains its selected base/profile layers. Ambient
        // slot inheritance must not add host configuration underneath it.
        spec.environment
            .insert("BMUX_NO_BASE_CONFIG".into(), "1".into());
    }
    let mut repaired = false;
    let mut drain_retries = 0;
    let mut reconnect_retries = 0;
    loop {
        budget
            .check()
            .context("selected target reconciliation timed out")?;
        let probe = || probe_managed_paths(selection, &paths, timeout);
        let outcome = match ensure_runtime_within(&spec, &mut budget, probe).await {
            Ok(outcome) => outcome,
            Err(error) if retryable_disconnect(&error) && reconnect_retries < 2 => {
                reconnect_retries += 1;
                budget.pause(spec.poll_interval).await?;
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut client = match connect_at_paths(&paths, timeout).await {
            Ok(client) => client,
            Err(error) if retryable_disconnect(&error) && reconnect_retries < 2 => {
                reconnect_retries += 1;
                budget.pause(spec.poll_interval).await?;
                continue;
            }
            Err(error) => return Err(error).context("connect selected companion for readiness"),
        };
        let readiness = match switchy_async::time::timeout(
            timeout,
            bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::client::runtime_readiness(
                &mut client,
            ),
        )
        .await
        .context("runtime readiness timed out")?
        {
            Ok(readiness) => readiness,
            Err(error) if retryable_readiness_dispatch(&error) && reconnect_retries < 2 => {
                reconnect_retries += 1;
                budget.pause(spec.poll_interval).await?;
                continue;
            }
            Err(error) => {
                return Err(error).with_context(|| readiness_failure_context(outcome, &spec));
            }
        };
        authenticate_managed_readiness(selection, &readiness)?;
        let receipt_path = roots.runtime_dir.join("companion-activation.json");
        let existing_receipt = match std::fs::read(&receipt_path) {
            Ok(bytes) => Some(
                serde_json::from_slice::<serde_json::Value>(&bytes)
                    .context("corrupt managed activation receipt")?,
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("read managed activation receipt"),
        };
        // Configuration identity is authenticated by live readiness, not this
        // diagnostic receipt (which can survive a crashed activation).
        let mut receipt = serde_json::json!({
            "schema_version": 1, "instance": readiness.instance,
            "executable_sha256": readiness.executable_sha256,
        });
        if let Some(generation) = &config_generation {
            receipt["configuration_sha256"] = generation.clone().into();
        }
        let owned = if matches!(outcome, RuntimeLaunchOutcome::Started { pid } if pid == readiness.process_id)
            && readiness.executable_sha256.as_deref() == Some(companion.sha256.as_str())
        {
            let temporary = roots.runtime_dir.join("companion-activation.next");
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&temporary)?;
            use std::io::Write as _;
            file.write_all(&serde_json::to_vec(&receipt)?)?;
            file.sync_all()?;
            std::fs::rename(temporary, &receipt_path)?;
            true
        } else {
            existing_receipt.as_ref() == Some(&receipt)
        };
        let identity = switchy_async::time::timeout(timeout, client.whoami_principal())
            .await
            .context("runtime identity timed out")??;
        let observation = if readiness.fenced {
            crate::reconciliation::Observation::Draining
        } else if readiness.execution_ready {
            crate::reconciliation::Observation::Ready
        } else {
            crate::reconciliation::Observation::Unhealthy {
                owned: owned && identity.principal_id == identity.server_control_principal_id,
                restart_blocker: readiness.restart_blocker.clone(),
            }
        };
        match crate::reconciliation::plan(observation, repaired) {
            crate::reconciliation::Action::Attach => return Ok(client),
            crate::reconciliation::Action::Wait => {
                bmux_error::ensure!(
                    drain_retries < 2,
                    "selected target repeatedly drained during connection admission"
                );
                drain_retries += 1;
                drop(client);
                let drain_deadline = budget.deadline().min(Instant::now() + timeout);
                loop {
                    if matches!(
                        probe_until(drain_deadline, probe_paths(&paths, timeout)).await?,
                        RuntimeProbe::Absent
                    ) {
                        break;
                    }
                    pause(&spec, drain_deadline).await.context(
                        "selected target is draining; preserved without forced shutdown",
                    )?;
                }
            }
            crate::reconciliation::Action::FenceAndRestart => {
                let fence = switchy_async::time::timeout(timeout,
                    bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::client::fence_unhealthy(&mut client, readiness.instance)
                ).await.context("runtime fencing timed out")??.map_err(bmux_error::Error::msg)?;
                bmux_error::ensure!(
                    fence.instance == readiness.instance && fence.fenced && !fence.execution_ready,
                    "runtime did not acknowledge exact-instance recovery fence"
                );
                // Recheck the same connection's authoritative incarnation immediately before shutdown.
                let current = switchy_async::time::timeout(timeout,
                    bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::client::runtime_readiness(&mut client)
                ).await.context("fenced runtime readiness timed out")??;
                authenticate_managed_readiness(selection, &current)?;
                bmux_error::ensure!(
                    current.instance == fence.instance && current.fenced,
                    "runtime incarnation changed after fencing"
                );
                let stopped = switchy_async::time::timeout(
                    timeout,
                    client.request_raw(bmux_ipc::Request::ServerStop),
                )
                .await
                .context("graceful recovery stop request timed out")??;
                bmux_error::ensure!(
                    matches!(
                        stopped,
                        bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::ServerStopping)
                    ),
                    "runtime did not acknowledge graceful shutdown"
                );
                drop(client);
                repaired = true;
                let stop_deadline = Instant::now() + timeout;
                loop {
                    if matches!(
                        probe_until(stop_deadline, probe_paths(&paths, timeout)).await?,
                        RuntimeProbe::Absent
                    ) {
                        break;
                    }
                    bmux_error::ensure!(
                        Instant::now() < stop_deadline,
                        "graceful recovery shutdown timed out; no replacement launched"
                    );
                    switchy_async::time::sleep(Duration::from_millis(25)).await;
                }
            }
            action => bail!(
                "runtime is not ready: {}; reconciliation: {action:?}; runtime preserved",
                readiness
                    .execution_error
                    .as_deref()
                    .unwrap_or("execution readiness unavailable")
            ),
        }
    }
}

fn authenticate_managed_readiness(
    selection: &crate::runtime_selection::RuntimeSelection,
    readiness: &bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::RuntimeReadiness,
) -> Result<()> {
    let expected = selection
        .managed_identity()
        .context("managed target identity is missing")?;
    let observed: crate::runtime_selection::ManagedTargetIdentity = serde_json::from_str(
        readiness
            .managed_target_identity
            .as_deref()
            .context("live runtime did not report managed target identity")?,
    )
    .context("live runtime reported malformed managed target identity")?;
    expected.verify_identity(&observed)?;
    bmux_error::ensure!(
        readiness.executable_sha256.as_deref() == Some(expected.companion_sha256.as_str()),
        "live runtime executable differs from selected companion"
    );
    let roots = selection.roots();
    bmux_error::ensure!(
        readiness.runtime_dir == roots.runtime_dir.to_string_lossy()
            && readiness.config_dir == roots.config_dir.to_string_lossy()
            && readiness.data_dir == roots.data_dir.to_string_lossy()
            && readiness.state_dir == roots.state_dir.to_string_lossy(),
        "live runtime roots differ from selected target"
    );
    Ok(())
}

pub(crate) async fn connect_at_paths(
    paths: &bmux_config::ConfigPaths,
    timeout: Duration,
) -> Result<bmux_client::BmuxClient> {
    // The existing identity loader uses read-then-write. Serialize native callers
    // so two first windows cannot overwrite the durable principal concurrently.
    std::fs::create_dir_all(&paths.data_dir).context("create selected identity directory")?;
    let identity_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(paths.data_dir.join("bterm-principal.lock"))
        .context("open selected identity lock")?;
    let deadline = Instant::now() + timeout;
    loop {
        match identity_lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    bail!("selected identity lock timed out");
                }
                switchy_async::time::sleep(Duration::from_millis(10)).await;
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).context("lock selected identity");
            }
        }
    }
    let mut client = switchy_async::time::timeout(
        timeout,
        bmux_client::BmuxClient::connect_with_paths_and_timeout(paths, "bterm", timeout),
    )
    .await
    .context("selected runtime handshake timed out")??;
    bmux_error::ensure!(
        client.negotiated_protocol().is_some(),
        "selected runtime did not negotiate IPC compatibility"
    );
    client
        .require_service_contracts()
        .context("selected runtime lacks checked plugin service compatibility")?;
    Ok(client)
}

fn readiness_failure_context(outcome: RuntimeLaunchOutcome, spec: &RuntimeLaunchSpec) -> String {
    let connection = match outcome {
        RuntimeLaunchOutcome::AlreadyRunning => {
            "reused an already-running daemon; rebuilding the bundle does not upgrade that process"
        }
        RuntimeLaunchOutcome::Started { .. } => {
            "launched a new companion; its required plugin readiness service is unavailable"
        }
    };
    format!(
        "runtime lacks authoritative readiness: {connection}; preserved without restart. \
         Selected companion: {}. Selected runtime startup diagnostics: {}. \
         Inspect the selected daemon's plugin registration/activation errors; \
         if it is a legacy daemon, explicitly stop only this selected runtime before retrying",
        spec.executable.display(),
        spec.diagnostic_file.display(),
    )
}

fn configuration_digest(bytes: &[u8]) -> String {
    switchy_digest::sha256_hex(bytes)
}

fn write_configuration_snapshot(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    if path.symlink_metadata().is_ok() {
        bmux_error::ensure!(
            std::fs::symlink_metadata(path)?.file_type().is_file() && std::fs::read(path)? == bytes,
            "managed configuration snapshot changed or is not a regular file"
        );
        return Ok(());
    }
    // Startup reconciliation holds the runtime lock. Only this staging name may
    // be left incomplete by a crash; the immutable digest name is published only
    // after all contents are durable. Never truncate a pre-existing staging file.
    let temporary = path.with_extension("next");
    if let Ok(metadata) = std::fs::symlink_metadata(&temporary) {
        bmux_error::ensure!(metadata.is_file(), "invalid configuration staging file");
        std::fs::remove_file(&temporary)?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .context("create private configuration staging file")?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path).context("publish private configuration snapshot")?;
    #[cfg(unix)]
    std::fs::File::open(
        path.parent()
            .context("configuration snapshot has no parent")?,
    )?
    .sync_all()?;
    Ok(())
}

/// Protocol incompatibility is terminal, never interpreted as endpoint absence.
fn runtime_incompatibility(error: &bmux_error::Error) -> Option<String> {
    match error.downcast_ref::<bmux_client::ClientError>()? {
        bmux_client::ClientError::ProtocolIncompatible { reason } => Some(format!("{reason:?}")),
        bmux_client::ClientError::ServerError {
            code:
                bmux_ipc::ErrorCode::ServiceIncompatible
                | bmux_ipc::ErrorCode::UnsupportedRepresentation,
            message,
        } => Some(message.clone()),
        _ => None,
    }
}

/// Only read-only readiness calls use this broader transport classification:
/// generated dispatch erases I/O kinds, so do not infer them from `details`.
/// Server refusals and representation failures are never retried.
fn retryable_readiness_dispatch(error: &bmux_plugin_sdk::TypedServiceClientError) -> bool {
    matches!(
        error,
        bmux_plugin_sdk::TypedServiceClientError::Dispatch(
            bmux_plugin_sdk::TypedDispatchClientError::Transport { .. }
        )
    )
}

fn retryable_disconnect(error: &bmux_error::Error) -> bool {
    if let Some(typed) = error.downcast_ref::<bmux_plugin_sdk::TypedServiceClientError>() {
        return retryable_readiness_dispatch(typed);
    }
    transport_unavailable(error)
        || matches!(error.downcast_ref::<bmux_client::ClientError>(),
        Some(bmux_client::ClientError::Transport(bmux_ipc::transport::IpcTransportError::Io(io)))
        if matches!(io.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::UnexpectedEof))
}

fn transport_unavailable(error: &bmux_error::Error) -> bool {
    matches!(error.downcast_ref::<bmux_client::ClientError>(),
        Some(bmux_client::ClientError::Transport(bmux_ipc::transport::IpcTransportError::Io(io)))
        if matches!(io.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::WouldBlock)
            || io.raw_os_error() == Some(231))
}

async fn probe_managed_paths(
    selection: &crate::runtime_selection::RuntimeSelection,
    paths: &bmux_config::ConfigPaths,
    timeout: Duration,
) -> Result<RuntimeProbe> {
    let state = probe_paths(paths, timeout).await?;
    if !matches!(state, RuntimeProbe::Compatible) {
        return Ok(state);
    }
    let mut client = connect_at_paths(paths, timeout).await?;
    let readiness = switchy_async::time::timeout(
        timeout,
        bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::client::runtime_readiness(
            &mut client,
        ),
    )
    .await
    .context("managed identity readiness timed out")??;
    authenticate_managed_readiness(selection, &readiness)?;
    Ok(RuntimeProbe::Compatible)
}

/// Whether nothing runs, or starts, in `roots`, whose runtime may never have existed.
pub(crate) async fn stopped(roots: &crate::runtime_paths::RuntimeRoots) -> Result<bool> {
    if !roots.runtime_dir.exists() {
        return Ok(true);
    }
    let probe = probe_paths(&roots.config_paths(), MANAGED_RPC_TIMEOUT).await?;
    Ok(probe == RuntimeProbe::Absent)
}

async fn probe_paths(paths: &bmux_config::ConfigPaths, timeout: Duration) -> Result<RuntimeProbe> {
    match connect_at_paths(paths, timeout).await {
        Ok(_) => Ok(RuntimeProbe::Compatible),
        Err(error) => {
            if let Some(reason) = runtime_incompatibility(&error) {
                return Ok(RuntimeProbe::Incompatible(reason));
            }
            // A held claim means starting only for transport-level unavailability.
            // Authentication/protocol/application failures remain explicit errors.
            let unavailable = transport_unavailable(&error);
            if !unavailable {
                return Err(error)
                    .context("selected endpoint state is uncertain; refusing replacement");
            }
            let claim_path = paths.runtime_dir.join("server-lifetime.lock");
            if let Ok(metadata) = std::fs::symlink_metadata(&claim_path) {
                bmux_error::ensure!(
                    metadata.file_type().is_file(),
                    "runtime lifetime claim is not a regular file"
                );
            }
            let claim = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&claim_path)
                .context("inspect selected runtime lifetime claim")?;
            let claim = match crate::held_lock::HeldLock::try_new(claim) {
                Ok(claim) => claim,
                Err(std::fs::TryLockError::WouldBlock) => return Ok(RuntimeProbe::Starting),
                Err(std::fs::TryLockError::Error(error)) => {
                    return Err(error).context("inspect selected lifetime ownership");
                }
            };
            #[cfg(unix)]
            if let Some(state) = classify_stopped_unix(paths, &claim_path, &claim, &error)? {
                return Ok(state);
            }
            #[cfg(windows)]
            bmux_error::ensure!(
                claim.metadata()?.len() == 0,
                "unsupported Windows lifetime claim contents"
            );
            #[cfg(windows)]
            if let Some(bmux_client::ClientError::Transport(
                bmux_ipc::transport::IpcTransportError::Io(io),
            )) = error.downcast_ref::<bmux_client::ClientError>()
                && io.kind() == std::io::ErrorKind::NotFound
            {
                return Ok(RuntimeProbe::Absent);
            }
            Err(error).context("selected endpoint state is uncertain; refusing replacement")
        }
    }
}

#[cfg(unix)]
fn classify_stopped_unix(
    paths: &bmux_config::ConfigPaths,
    claim_path: &std::path::Path,
    mut claim: &std::fs::File,
    error: &bmux_error::Error,
) -> Result<Option<RuntimeProbe>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let named = std::fs::symlink_metadata(claim_path)?;
    let opened = claim.metadata()?;
    bmux_error::ensure!(
        named.file_type().is_file() && named.dev() == opened.dev() && named.ino() == opened.ino(),
        "runtime lifetime claim was replaced"
    );
    bmux_error::ensure!(
        claim.metadata()?.len() <= 128,
        "oversized endpoint ownership receipt"
    );
    let mut receipt = String::new();
    claim.seek(SeekFrom::Start(0))?;
    claim.read_to_string(&mut receipt)?;
    if !receipt.is_empty() {
        let mut parts = receipt.split_whitespace();
        bmux_error::ensure!(
            parts.next() == Some("bmux-endpoint-v1"),
            "unsupported endpoint ownership receipt"
        );
        let device = parts
            .next()
            .context("corrupt endpoint ownership receipt")?
            .parse::<u64>()?;
        let inode = parts
            .next()
            .context("corrupt endpoint ownership receipt")?
            .parse::<u64>()?;
        bmux_error::ensure!(
            parts.next().is_none() && receipt == format!("bmux-endpoint-v1 {device} {inode}\n"),
            "corrupt endpoint ownership receipt"
        );
    }
    let transport_error = error.downcast_ref::<bmux_client::ClientError>();
    let kind = match transport_error {
        Some(bmux_client::ClientError::Transport(bmux_ipc::transport::IpcTransportError::Io(
            io,
        ))) => Some(io.kind()),
        _ => None,
    };
    match std::fs::symlink_metadata(paths.server_socket()) {
        Err(io)
            if io.kind() == std::io::ErrorKind::NotFound
                && kind == Some(std::io::ErrorKind::NotFound) =>
        {
            return Ok(Some(RuntimeProbe::Absent));
        }
        Ok(metadata)
            if metadata.file_type().is_socket()
                && kind == Some(std::io::ErrorKind::ConnectionRefused) =>
        {
            let expected = format!("bmux-endpoint-v1 {} {}\n", metadata.dev(), metadata.ino());
            bmux_error::ensure!(
                receipt == expected,
                "stopped endpoint has no matching ownership receipt; refusing replacement"
            );
            // The server will reacquire this claim and revalidate before
            // reclaiming. The frontend never removes endpoint names.
            return Ok(Some(RuntimeProbe::Absent));
        }
        _ => {}
    }
    Ok(None)
}

/// Inspect, exclusively launch if absent, then wait for compatible readiness.
///
/// The probe must perform an authenticated compatibility handshake, not merely
/// connect to a socket. Each probe is bounded by the time left: `spec.timeout` without any
/// progress, `spec.limit` in all.
/// No incompatible instance is stopped or replaced. The caller owns endpoint
/// recovery; this function never interprets connection refusal as permission to
/// remove a socket. OS locks are released on crash and remain held through readiness.
///
/// # Errors
/// Invalid paths, uncertain/incompatible probes, lock/spawn failures, early child
/// exit and readiness timeout are reported without fallback to another runtime.
pub async fn ensure_runtime<P, F>(
    spec: &RuntimeLaunchSpec,
    probe: P,
) -> Result<RuntimeLaunchOutcome>
where
    P: FnMut() -> F,
    F: Future<Output = Result<RuntimeProbe>>,
{
    validate(spec)?;
    ensure_runtime_within(spec, &mut StartupBudget::new(spec), probe).await
}

async fn ensure_runtime_within<P, F>(
    spec: &RuntimeLaunchSpec,
    budget: &mut StartupBudget,
    mut probe: P,
) -> Result<RuntimeLaunchOutcome>
where
    P: FnMut() -> F,
    F: Future<Output = Result<RuntimeProbe>>,
{
    validate(spec)?;
    loop {
        let state = budget.bound(probe()).await??;
        budget.observe(Some(&state), None);
        let observed = match state {
            RuntimeProbe::Compatible => crate::reconciliation::Observation::Ready,
            RuntimeProbe::Incompatible(reason) => {
                crate::reconciliation::Observation::Unknown(reason)
            }
            RuntimeProbe::Starting => crate::reconciliation::Observation::Starting,
            RuntimeProbe::Absent => crate::reconciliation::Observation::Absent,
        };
        match crate::reconciliation::plan(observed, false) {
            crate::reconciliation::Action::Attach => {
                return Ok(RuntimeLaunchOutcome::AlreadyRunning);
            }
            crate::reconciliation::Action::Wait => budget.pause(spec.poll_interval).await?,
            crate::reconciliation::Action::Start => break,
            action => bail!("selected runtime is incompatible: {action:?}"),
        }
    }
    let mut claim = StartupClaim::open(&spec.ownership_file)?;
    let ownership = loop {
        match claim.try_take()? {
            Some(ownership) => break ownership,
            None => {
                // The child deliberately retains this inherited claim for its
                // foreground lifetime. Readiness, not lock release, lets another
                // launcher reuse it. Never require the ready companion to exit.
                let state = budget.bound(probe()).await??;
                budget.observe(Some(&state), None);
                match state {
                    RuntimeProbe::Compatible => return Ok(RuntimeLaunchOutcome::AlreadyRunning),
                    RuntimeProbe::Incompatible(reason) => {
                        bail!("selected runtime is incompatible: {reason}");
                    }
                    RuntimeProbe::Absent | RuntimeProbe::Starting => {
                        budget.pause(spec.poll_interval).await?;
                    }
                }
            }
        }
    };
    validate_claim(&spec.ownership_file, &ownership)?;
    // The previous owner may have completed startup while this caller waited.
    loop {
        let state = budget.bound(probe()).await??;
        budget.observe(Some(&state), None);
        match state {
            RuntimeProbe::Compatible => return Ok(RuntimeLaunchOutcome::AlreadyRunning),
            RuntimeProbe::Incompatible(reason) => {
                bail!("selected runtime is incompatible: {reason}")
            }
            RuntimeProbe::Starting => budget.pause(spec.poll_interval).await?,
            RuntimeProbe::Absent => break,
        }
    }
    // The claim is held: until the child writes, nobody does.
    let said_before = startup_errors::log_end(&spec.diagnostic_file);
    let mut child = PendingChild::spawn(spec, ownership)?;
    let pid = child.process().id();
    if let Some(claim) = &child.ownership
        && let Err(error) = startup_budget::record_launched(&spec.ownership_file, claim, pid)
    {
        // Other windows then only see less of its progress.
        eprintln!("bterm: cannot record the starting companion: {error}");
    }
    let result = loop {
        match child
            .process()
            .try_wait()
            .context("inspect companion startup")?
        {
            Some(status) => {
                // A concurrently started CLI server may have won the lifetime
                // claim after our pre-launch probe. Its readiness is authoritative,
                // not the fact that this window's candidate exited.
                match budget.bound(probe()).await.flatten() {
                    Ok(RuntimeProbe::Compatible) => break Ok(RuntimeLaunchOutcome::AlreadyRunning),
                    Ok(RuntimeProbe::Starting) => {
                        budget.observe(Some(&RuntimeProbe::Starting), None);
                        if let Err(error) = budget.pause(spec.poll_interval).await {
                            break Err(error);
                        }
                        continue;
                    }
                    Ok(RuntimeProbe::Incompatible(reason)) => {
                        break Err(bmux_error::err!(
                            "selected runtime is incompatible: {reason}"
                        ));
                    }
                    Ok(RuntimeProbe::Absent) => {}
                    Err(error) => break Err(error),
                }
                break Err(bmux_error::err!(
                    "companion exited before readiness: {status}; diagnostics: {}{}",
                    spec.diagnostic_file.display(),
                    startup_errors::since(&spec.diagnostic_file, said_before)
                ));
            }
            None => match budget.bound(probe()).await.flatten() {
                Ok(RuntimeProbe::Compatible) => break Ok(RuntimeLaunchOutcome::Started { pid }),
                Ok(RuntimeProbe::Incompatible(reason)) => {
                    break Err(bmux_error::err!(
                        "selected runtime is incompatible: {reason}"
                    ));
                }
                Ok(state @ (RuntimeProbe::Absent | RuntimeProbe::Starting)) => {
                    budget.observe(Some(&state), Some(pid));
                    if let Err(error) = budget.pause(spec.poll_interval).await {
                        break Err(error);
                    }
                }
                Err(error) => break Err(error),
            },
        }
    };
    if result.is_ok() {
        // Compatible readiness permits another launcher to inspect normally.
        // On error/cancellation keep ownership until this child actually exits.
        drop(child.ownership.take());
    }
    result
}

struct PendingChild {
    child: Option<Child>,
    ownership: Option<std::fs::File>,
    reaper: std::sync::mpsc::Sender<(Child, Option<std::fs::File>)>,
}

impl PendingChild {
    fn spawn(spec: &RuntimeLaunchSpec, ownership: std::fs::File) -> Result<Self> {
        let (sender, receiver) = std::sync::mpsc::channel::<(Child, Option<std::fs::File>)>();
        // Reserve the reaper before spawning. If a thread cannot be created,
        // fail before there is a child whose uncertain startup must stay locked.
        std::thread::Builder::new()
            .name("bmux-companion-reaper".into())
            .spawn(move || {
                #[cfg_attr(
                    windows,
                    allow(unused_mut, reason = "a Unix child is waited for mutably")
                )]
                if let Ok((mut child, _ownership)) = receiver.recv() {
                    let _ = child.wait();
                }
            })
            .context("reserve companion reaper")?;
        Ok(Self {
            child: Some(spawn_detached(spec, &ownership)?),
            ownership: Some(ownership),
            reaper: sender,
        })
    }

    fn process(&mut self) -> &mut Child {
        self.child
            .as_mut()
            .expect("pending child exists until drop")
    }
}

impl Drop for PendingChild {
    fn drop(&mut self) {
        let Some(child) = self.child.take() else {
            return;
        };
        let ownership = self.ownership.take();
        // A timed-out or cancelled startup is uncertain, not absent. Retain the
        // lock while reaping so another window cannot race a still-starting child.
        if let Err(undelivered) = self.reaper.send((child, ownership)) {
            // A lost reaper must not drop ownership of an uncertain live child.
            // Retain its OS lock until this frontend exits rather than guess.
            std::mem::forget(undelivered.0);
        }
    }
}

async fn wait_for_reconciliation_claim(
    claim: &std::fs::File,
    budget: &mut StartupBudget,
    poll_interval: Duration,
) -> Result<()> {
    loop {
        budget
            .check()
            .context("waiting for another window to start the selected target")?;
        match claim.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                budget.observe(None, None);
                budget.pause(poll_interval).await?;
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).context("runtime reconciliation lock unavailable");
            }
        }
    }
}

fn validate(spec: &RuntimeLaunchSpec) -> Result<()> {
    for path in [
        &spec.executable,
        &spec.working_directory,
        &spec.ownership_file,
        &spec.diagnostic_file,
    ] {
        if !path.is_absolute() {
            bail!(
                "companion startup requires absolute paths: {}",
                path.display()
            );
        }
    }
    if spec.timeout.is_zero() || spec.limit.is_zero() || spec.poll_interval.is_zero() {
        bail!("companion startup timeout and poll interval must be positive");
    }
    Ok(())
}

async fn probe_until<F>(deadline: Instant, probe: F) -> Result<RuntimeProbe>
where
    F: Future<Output = Result<RuntimeProbe>>,
{
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .context("companion readiness timed out")?;
    switchy_async::time::timeout(remaining, probe)
        .await
        .context("companion readiness timed out")?
}

async fn pause(spec: &RuntimeLaunchSpec, deadline: Instant) -> Result<()> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .context("companion readiness timed out")?;
    switchy_async::time::sleep(spec.poll_interval.min(remaining)).await;
    Ok(())
}

/// Diagnostic switches a launched companion keeps, so a traced window's companion traces
/// too (its stderr goes to the startup diagnostics file): latency marks and their
/// buffering. Not configuration or identity; every other `BMUX_*`/`BTERM_*` variable is
/// still replaced by the selected roots.
const COMPANION_DIAGNOSTIC_ENV: [&str; 3] = [
    "BMUX_LATENCY_TRACE",
    "BMUX_PHASE_TIMING_MODE",
    "BMUX_PHASE_TIMING_BUFFER_LIMIT",
];

/// Whether a launched companion inherits the ambient variable `key`.
fn companion_inherits(key: &str) -> bool {
    (!key.starts_with("BMUX_") && !key.starts_with("BTERM_"))
        || COMPANION_DIAGNOSTIC_ENV.contains(&key)
}

/// What a launched companion, and so every shell in it, inherits of this process's environment:
/// not what this process has set there for itself.
fn companion_environment() -> BTreeMap<OsString, OsString> {
    std::env::vars_os()
        .filter(|(key, _)| {
            companion_inherits(&key.to_string_lossy())
                && !bterm_native_renderer::drivers::is_set_here(key)
        })
        .collect()
}

fn spawn_detached(spec: &RuntimeLaunchSpec, ownership: &std::fs::File) -> Result<Child> {
    let diagnostics = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&spec.diagnostic_file)
        .context("open companion startup diagnostics")?;
    let program = match &spec.image {
        Some(image) => image
            .verified_program()
            .context("verify companion before launch")?,
        None => None,
    };
    let program = program.as_ref().unwrap_or(&spec.executable);
    #[cfg(windows)]
    let program = &bmux_windows_launch::files::path_for_programs(program);
    let mut command = Command::new(program);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.arg0(&spec.executable);
    }
    command
        .args(&spec.arguments)
        .env_clear()
        .envs(&spec.environment)
        .current_dir(&spec.working_directory)
        .env("BMUX_COMPANION_STARTUP_LOCK_PROTOCOL", "v1")
        .env("BMUX_COMPANION_STARTUP_LOCK", &spec.ownership_file);
    start_detached(command, ownership, diagnostics)
}

/// Start `command` so that it outlives this process, with the startup claim as its standard
/// input.
#[cfg(unix)]
fn start_detached(
    mut command: Command,
    ownership: &std::fs::File,
    diagnostics: std::fs::File,
) -> Result<Child> {
    command
        // An inherited duplicate, not a fresh open, keeps the same OS claim
        // across launcher death and the child's pre-exec interval. Bootstrap
        // authenticates this descriptor against the selected target lock path.
        .stdin(Stdio::from(
            ownership.try_clone().context("duplicate startup claim")?,
        ))
        .stdout(Stdio::null())
        .stderr(Stdio::from(diagnostics));
    detach(&mut command);
    command.spawn().context("spawn explicit BMUX companion")
}

#[cfg(unix)]
fn detach(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: setsid is async-signal-safe and touches no Rust state after fork.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// As on Unix. The claim is a file nobody else can open while any copy of this handle is open.
#[cfg(windows)]
#[allow(clippy::needless_pass_by_value)] // as on Unix, which gives the child these files
fn start_detached(
    command: Command,
    ownership: &std::fs::File,
    diagnostics: std::fs::File,
) -> Result<Child> {
    use bmux_windows_launch::detached::{
        Environment, Job, Start, caller_job_forbids_breakaway, spawn,
    };
    let started = spawn(
        &command,
        &Start {
            stdin: Some(ownership),
            stderr: &diagnostics,
            environment: Environment::Only,
            // Test runners hold their tests in a job that forbids leaving it.
            job: if cfg!(test) {
                Job::Callers
            } else {
                Job::Outside
            },
        },
    );
    if started
        .as_ref()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
        && caller_job_forbids_breakaway()
    {
        return started.context(
            "the program that started bterm does not let background programs outlive it (its \
             job object forbids breakaway); start bterm from the Start menu or an ordinary \
             terminal",
        );
    }
    started.context("spawn explicit BMUX companion")
}

#[cfg(not(any(unix, windows)))]
compile_error!("BMUX companion startup supports Unix and Windows only");

#[cfg(test)]
mod tests;
