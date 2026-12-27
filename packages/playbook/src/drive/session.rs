//! Drive sessions: where each lives on disk, its private bmux server, and the
//! typed pane-runtime calls every command makes against the program it runs.
//!
//! A session is a directory under [`drive_home`] holding `session.json`, the
//! recorded script and a private sandbox root. Its server is a daemon, so
//! every `bmux drive` invocation is a short-lived client: nothing else has to
//! stay running between an agent's tool calls.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

use bmux_client::BmuxClient;
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_error::{Context as _, Result, bail};
use bmux_pane_runtime_plugin_api::{
    pane_runtime_capture_v1 as capture, pane_runtime_environment_v1 as environment,
    pane_runtime_execution_v4 as execution, pane_runtime_presentation_v1 as presentation,
    pane_runtime_state as pane_state,
};
use serde::{Deserialize, Serialize};
use switchy_uuid::Uuid;

use super::process::{self, ProcessIdentity};
use crate::sandbox;

use crate::types::{PluginConfig, SandboxEnvMode};
pub use bmux_pane_runtime_plugin_api::pane_runtime_capture_v1::CaptureExtent;

const STATE_VERSION: u32 = 1;
/// JSON terminal-grid snapshots, with pointer-shape state.
const GRID_FORMAT_VERSION: u32 = 1;
const SERVER_STARTUP_TIMEOUT: Duration = crate::sandbox::SANDBOX_STARTUP_BOUND;
/// Largest ordered-capture read per request (the pane runtime's limit).
const CAPTURE_READ_BYTES: u32 = 262_144;
/// Scrollback of a session's terminal, for `look --history`.
const SCROLLBACK_LINES: usize = 100_000;
/// How long a server asked to stop has for it: it writes its last state while exiting.
const SERVER_EXIT_GRACE: Duration = Duration::from_secs(10);

/// What `session.json` records about one drive session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub version: u32,
    pub name: String,
    pub command: Vec<String>,
    pub cwd: String,
    /// Current size.
    pub cols: u16,
    pub rows: u16,
    /// Size at start, where replays of the output begin.
    #[serde(default)]
    pub start_cols: u16,
    #[serde(default)]
    pub start_rows: u16,
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub execution_token: Uuid,
    pub created_at_ms: u64,
    /// Screen rows at the last observation, for "what changed" reports.
    #[serde(default)]
    pub last_rows: Vec<String>,
    /// Style signature of each of those rows.
    #[serde(default)]
    pub last_row_styles: Vec<u64>,
    /// Ordered-capture offset reached by the last command.
    #[serde(default)]
    pub capture_offset: u64,
    /// The linter as of that offset, so each command lints only new output.
    #[serde(default)]
    pub lint: Option<super::lint::Linter>,
    /// Whether the reports said that the capture nears its limit, and that it dropped output.
    #[serde(default)]
    pub warned_nearly_full: bool,
    #[serde(default)]
    pub warned_dropped: bool,
    /// Protocol findings already reported, so each command reports only new ones.
    #[serde(default)]
    pub reported_findings: Vec<String>,
    /// The session's server and program, where the system tells processes apart by more than
    /// their number.
    #[serde(default)]
    pub server: Option<ProcessIdentity>,
    #[serde(default)]
    pub program: Option<ProcessIdentity>,
}

impl SessionRecord {
    pub fn execution(&self) -> execution::TerminalExecutionRef {
        execution::TerminalExecutionRef {
            session_id: self.session_id,
            pane_id: self.pane_id,
            execution_token: self.execution_token,
        }
    }

    /// Whether the session's server is known to have ended.
    pub fn dead(&self) -> bool {
        self.server.as_ref().is_some_and(|server| !server.alive())
    }
}

/// Where drive sessions live: `BMUX_DRIVE_HOME`, else a per-user directory
/// in the temp directory. Not the runtime directory: that is often a small
/// memory filesystem, and a session's server keeps runtime images there.
pub fn drive_home() -> PathBuf {
    if let Some(home) = std::env::var_os("BMUX_DRIVE_HOME") {
        return PathBuf::from(home);
    }
    std::env::temp_dir().join(format!("bmux-drive-{}", user_id()))
}

/// The drive home, created private if missing and checked on every command:
/// a real directory owned by this user, mode 0700, under ancestors other
/// users cannot replace. A home someone else created first (a squatted
/// `$TMPDIR/bmux-drive-<uid>` in a shared `/tmp`) is refused with an error
/// instead of being used; an owned home with a looser mode is tightened.
pub fn private_drive_home() -> Result<PathBuf> {
    let home = drive_home();
    bmux_ipc::transport::prepare_private_directory(&home, true).with_context(|| {
        format!(
            "drive home {} is not private to this user; remove it or set BMUX_DRIVE_HOME",
            home.display()
        )
    })?;
    Ok(home)
}

#[cfg(unix)]
fn user_id() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn user_id() -> u32 {
    0
}

pub fn session_dir(name: &str) -> PathBuf {
    drive_home().join(name)
}

fn sandbox_root(dir: &Path) -> PathBuf {
    dir.join("sb")
}

pub fn sandbox_paths(dir: &Path) -> ConfigPaths {
    let root = sandbox_root(dir);
    ConfigPaths::new(
        root.join("c"),
        root.join("r"),
        root.join("d"),
        root.join("s"),
    )
}

pub fn script_path(dir: &Path) -> PathBuf {
    dir.join("script.drive")
}

/// A session name is a path component an agent can type: letters, digits, `-`, `_`, `.`.
pub fn validate_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 48
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        bail!("invalid session name '{name}': use 1-48 letters, digits, '-', '_' or '.'");
    }
    Ok(())
}

/// Create the directory of a new session, which gives it to this start alone: `name`'s, or
/// that of the first free name derived from the program (`htop`, then `htop-2`, ...). Returns
/// the name and the directory.
///
/// # Errors
/// Fails when `name` is taken, and leaves that session alone.
pub fn claim_directory(name: Option<&str>, program: &str) -> Result<(String, PathBuf)> {
    private_drive_home()?;
    let base = name.map_or_else(|| base_name(program), ToOwned::to_owned);
    for number in 1.. {
        let candidate = if number == 1 {
            base.clone()
        } else {
            format!("{base}-{number}")
        };
        let dir = session_dir(&candidate);
        match sandbox::create_private_directory(&dir) {
            Ok(()) => return Ok((candidate, dir)),
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(error).with_context(|| format!("failed creating {}", dir.display()));
            }
            Err(_) if name.is_none() => {}
            Err(_) => break,
        }
    }
    bail!(
        "a drive session named '{base}' already exists; stop it with `bmux drive stop -s {base}` \
         or pick another name"
    )
}

/// The name of a session of `program` when no other has it.
fn base_name(program: &str) -> String {
    let base: String = Path::new(program)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let base = base.trim_matches('-');
    if base.is_empty() { "term" } else { base }.to_owned()
}

/// Every session directory with a readable record, sorted by name.
///
/// # Errors
/// Fails when the drive home is not private to this user.
pub fn list_sessions() -> Result<Vec<SessionRecord>> {
    let Ok(entries) = std::fs::read_dir(private_drive_home()?) else {
        return Ok(Vec::new());
    };
    let mut records: Vec<SessionRecord> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| read_record(&entry.path()).ok())
        .collect();
    records.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(records)
}

pub fn read_record(dir: &Path) -> Result<SessionRecord> {
    let bytes = std::fs::read(dir.join("session.json"))
        .with_context(|| format!("no drive session at {}", dir.display()))?;
    let record: SessionRecord =
        serde_json::from_slice(&bytes).context("unreadable drive session record")?;
    bmux_error::ensure!(
        record.version == STATE_VERSION,
        "drive session record version {} is not supported",
        record.version
    );
    Ok(record)
}

/// Replace `session.json` atomically through a fresh, randomly named private
/// file: an existing name (or a symlink planted at one) is never written
/// through.
pub fn write_record(dir: &Path, record: &SessionRecord) -> Result<()> {
    use std::io::Write as _;
    let bytes = serde_json::to_vec_pretty(record)?;
    let tmp = dir.join(format!(".session.json.{}.tmp", Uuid::new_v4().simple()));
    let mut file = private_file_options()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .context("failed writing drive session record")?;
    let written = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written.and_then(|()| std::fs::rename(&tmp, dir.join("session.json"))) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error).context("failed writing drive session record");
    }
    Ok(())
}

/// Options for a session file: mode 0600 when created, and a symlink at the
/// final component is refused rather than followed.
pub(crate) fn private_file_options() -> std::fs::OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut))] // Only Unix sets a mode and flags.
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options
}

/// Pick the session a command addresses: the named one, or the only one.
pub fn resolve_session(name: Option<&str>) -> Result<(PathBuf, SessionRecord)> {
    private_drive_home()?;
    if let Some(name) = name {
        validate_name(name)?;
        let dir = session_dir(name);
        let record = read_record(&dir)
            .with_context(|| format!("no drive session named '{name}' (see `bmux drive list`)"))?;
        return Ok((dir, record));
    }
    let mut sessions = list_sessions()?;
    match sessions.len() {
        0 => bail!("no drive session is running; start one with `bmux drive start -- <program>`"),
        1 => {
            let record = sessions.remove(0);
            Ok((session_dir(&record.name), record))
        }
        _ => {
            let names: Vec<_> = sessions.iter().map(|s| s.name.as_str()).collect();
            bail!(
                "several drive sessions are running ({}); choose one with -s NAME",
                names.join(", ")
            )
        }
    }
}

/// An exclusive lock on a session directory, held for one command so two
/// concurrent tool calls cannot interleave input and observations.
pub struct SessionLock(#[allow(dead_code)] std::fs::File);

pub fn lock_session(dir: &Path) -> Result<SessionLock> {
    let file = private_file_options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))
        .context("failed opening drive session lock")?;
    file.lock().context("failed locking drive session")?;
    Ok(SessionLock(file))
}

/// A connection to a session's server, for one command.
pub struct Connection {
    client: BmuxClient,
    /// The configured time for one request.
    configured: Duration,
    /// When the command's own `--timeout` runs out.
    deadline: Option<Instant>,
    lease: PathBuf,
    renewed: Option<Instant>,
}

impl Connection {
    /// The client, whose next request may take what is left of the command's time: a
    /// busy machine can hold up one answer longer than the configured timeout.
    fn client(&mut self) -> &mut BmuxClient {
        let left = self
            .deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        self.client
            .set_request_timeout(request_timeout(self.configured, left));
        self.renew_lease();
        &mut self.client
    }

    /// Tell a server with an idle limit that the session is in use, at most once a second.
    fn renew_lease(&mut self) {
        if self
            .renewed
            .is_some_and(|renewed| renewed.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.renewed = Some(Instant::now());
        // Only a session with a limit has the file.
        if let Ok(file) = std::fs::File::options().write(true).open(&self.lease)
            && let Err(error) = file.set_modified(std::time::SystemTime::now())
        {
            switchy_log::warn!(%error, "failed renewing the drive session's idle limit");
        }
    }
}

/// How long one request may take, with `left` of the command's time: at least what is
/// configured, so a command short of time still hears from a server that answers.
fn request_timeout(configured: Duration, left: Option<Duration>) -> Duration {
    left.map_or(configured, |left| left.max(configured))
}

pub async fn connect(dir: &Path) -> Result<Connection> {
    connect_until(dir, None).await
}

/// Connect for a command that may take `timeout` from now.
pub async fn connect_for(dir: &Path, timeout: Duration) -> Result<Connection> {
    // A timeout too long for the clock is no deadline that could be kept.
    connect_until(dir, Instant::now().checked_add(timeout)).await
}

async fn connect_until(dir: &Path, deadline: Option<Instant>) -> Result<Connection> {
    reach(dir, deadline).await.map_err(|error| {
        bmux_error::err!(
            "the session's bmux server is not reachable ({error}); it may have been stopped. \
             Remove it with `bmux drive stop` and start again"
        )
    })
}

/// Connect to the session's server, or say only why that failed.
pub async fn reach(dir: &Path, deadline: Option<Instant>) -> Result<Connection> {
    let configured = Duration::from_millis(BmuxConfig::load()?.general.server_timeout.max(1));
    let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
    let client = BmuxClient::connect_with_paths_and_timeout(
        &sandbox_paths(dir),
        "bmux-drive",
        request_timeout(configured, left),
    )
    .await?;
    Ok(Connection {
        client,
        configured,
        deadline,
        lease: lease_path(dir),
        renewed: None,
    })
}

/// The file whose modification time says when the session was last used, and whose text how
/// many seconds its server waits for the next time (see the server's `launch_lease`).
fn lease_path(dir: &Path) -> PathBuf {
    sandbox_paths(dir).runtime_dir.join("lease")
}

/// Options for starting a program.
pub struct LaunchOptions {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
}

/// How much output the user's configuration lets a capture keep, if it says.
pub fn configured_capture_limit() -> Result<Option<u64>> {
    Ok(BmuxConfig::load()?
        .plugins
        .settings
        .get("bmux.pane_runtime")
        .and_then(|settings| settings.get("execution"))
        .and_then(|execution| execution.get("capture_limit_bytes"))
        .and_then(bmux_toml::Value::as_integer)
        .and_then(|bytes| u64::try_from(bytes).ok()))
}

/// Start the private daemon server of a claimed session directory, which ends when process
/// `owner` does, if one is given, and once no command used the session for `idle_limit`. Its
/// capture of the program's output keeps `capture_limit` bytes (the pane runtime's default
/// when `None`).
pub async fn start_server(
    dir: &Path,
    bmux: &Path,
    owner: Option<u32>,
    capture_limit: Option<u64>,
    idle_limit: Option<Duration>,
) -> Result<()> {
    let root = sandbox_root(dir);
    sandbox::create_private_directory(&root)?;
    let paths = sandbox_paths(dir);
    sandbox::create_private_directory(&paths.runtime_dir)?;
    if let Some(limit) = idle_limit {
        std::fs::write(lease_path(dir), limit.as_secs().max(1).to_string())?;
    }
    let plugins = PluginConfig::default();
    let env = BTreeMap::from([(
        "HOME".to_owned(),
        std::env::var("HOME").unwrap_or_else(|_| root.display().to_string()),
    )]);
    sandbox::write_sandbox_config_with_options(
        &paths,
        &sandbox::SandboxStartOptions {
            shell: None,
            input_profile: None,
            plugin_config: &plugins,
            recording_requested: false,
            startup_timeout: SERVER_STARTUP_TIMEOUT,
            env: &env,
            env_mode: SandboxEnvMode::Inherit,
            binary: None,
            sandbox_config_file: None,
            bundled_plugin_ids: &[],
            installed_plugins: None,
        },
    )?;
    // A program launched directly needs no shell integration (whose callback
    // keeps a copy of the bmux executable for each server).
    let mut config = std::fs::read_to_string(paths.config_file())?;
    config.push_str("\n[behavior]\npane_shell_integration = false\n");
    write!(
        config,
        "\n[general]\nscrollback_limit = {SCROLLBACK_LINES}\n"
    )?;
    if let Some(limit) = capture_limit {
        write!(
            config,
            "\n[plugins.settings.\"bmux.pane_runtime\".execution]\ncapture_limit_bytes = {limit}\n"
        )?;
    }
    std::fs::write(paths.config_file(), config)?;
    let logs = root.join("logs");
    std::fs::create_dir_all(&logs)?;
    let mut command = ProcessCommand::new(bmux);
    command.arg("server").arg("start").arg("--daemon");
    sandbox::apply_sandbox_env(&mut command, &paths, &root, &env, SandboxEnvMode::Inherit);
    match owner {
        Some(owner) => command.env("BMUX_SERVER_OWNER_PID", owner.to_string()),
        None => command.env_remove("BMUX_SERVER_OWNER_PID"),
    };
    let output = command
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed starting bmux server with {}", bmux.display()))?;
    std::fs::write(logs.join("server-start.stdout.log"), &output.stdout)?;
    std::fs::write(logs.join("server-start.stderr.log"), &output.stderr)?;
    if !output.status.success() {
        bail!(
            "bmux server failed to start: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    sandbox::wait_for_server_ready(&paths, SERVER_STARTUP_TIMEOUT, None).await
}

/// End a session's server and program and remove its directory. A server that answers is asked
/// first; one that does not end by itself is ended with signals. Returns what had to be done
/// beyond asking.
///
/// # Errors
/// Fails, and keeps the directory, when a process of the session still runs or cannot be told
/// from others.
pub async fn end_session(
    dir: &Path,
    connection: Option<Connection>,
    server: Option<&ProcessIdentity>,
    program: Option<&ProcessIdentity>,
) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    let mut asked = false;
    if let Some(mut connection) = connection {
        asked = crate::rt::timeout(SERVER_EXIT_GRACE, connection.client().stop_server())
            .await
            .is_ok_and(|stopped| stopped.is_ok());
    }
    // Whether the server ended as asked, and so its program with all it started.
    let mut ended = asked;
    if let Some(server) = server {
        ended = asked && process::wait_for_exit(server, SERVER_EXIT_GRACE).await;
        if !ended && server.alive() {
            notes.push(format!(
                "the session's server (process {}) did not end by itself; it was ended with a signal",
                server.pid
            ));
            bmux_error::ensure!(
                process::end(server, SERVER_EXIT_GRACE).await,
                "the session's server, process {}, still runs after SIGKILL",
                server.pid
            );
        }
    } else {
        end_unidentified_server(dir).await?;
    }
    if let Some(program) = program {
        // Without its leader a session is known by its number, which another may have by now.
        // It is looked for only when something may be left of the program's.
        let killed = if ended && !program.alive() {
            Vec::new()
        } else {
            // Its terminal is gone, which ends most programs.
            process::end_session_of(program, Duration::from_secs(1)).await?
        };
        if !killed.is_empty() {
            let pids: Vec<_> = killed.iter().map(ToString::to_string).collect();
            notes.push(format!(
                "the program, or what it started, outlived its terminal and was killed (process {})",
                pids.join(", ")
            ));
        }
    } else if !asked {
        // A server that is asked ends its program with all it started.
        notes.push(
            "the program's process is not recorded, so it is not known whether anything it \
             started still runs"
                .to_owned(),
        );
    }
    remove_session_directory(dir).await?;
    Ok(notes)
}

/// Wait for a server known only by the number it wrote down. It is not signalled: the number
/// may be another process's by now.
async fn end_unidentified_server(dir: &Path) -> Result<()> {
    let Some(pid) = server_pid(dir) else {
        return Ok(());
    };
    let deadline = Instant::now() + SERVER_EXIT_GRACE;
    while process_alive(pid) {
        bmux_error::ensure!(
            Instant::now() < deadline,
            "process {pid}, which may be the session's server, still runs; end it if it is"
        );
        crate::rt::sleep(Duration::from_millis(25)).await;
    }
    Ok(())
}

async fn remove_session_directory(dir: &Path) -> Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) if attempt < 20 => {
                attempt += 1;
                switchy_log::debug!(%error, "retrying drive session removal");
                crate::rt::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed removing drive session {}", dir.display()));
            }
        }
    }
}

/// The server that wrote its number in `dir`, just after it did, or while it answers.
pub fn running_server(dir: &Path) -> Option<ProcessIdentity> {
    server_pid(dir).and_then(ProcessIdentity::of)
}

fn server_pid(dir: &Path) -> Option<u32> {
    let meta: serde_json::Value = serde_json::from_slice(
        &std::fs::read(sandbox_paths(dir).runtime_dir.join("server-meta.json")).ok()?,
    )
    .ok()?;
    u32::try_from(meta.get("pid")?.as_u64()?).ok()
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    false
}

/// Launch the program in a new session of the server, with its environment
/// given exactly (the caller's, plus overrides), so it runs as it would in the
/// agent's own shell.
pub async fn launch(
    connection: &mut Connection,
    options: LaunchOptions,
) -> Result<execution::TerminalExecutionRef> {
    let program_options = execution::TerminalProgramOptions {
        program: options.program,
        args: options.args,
        cwd: Some(options.cwd.display().to_string()),
        env: BTreeMap::new(),
        cols: options.cols,
        rows: options.rows,
    };
    let mutation = Uuid::new_v4();
    let exact = environment::client::capabilities(connection.client())
        .await
        .unwrap_or(0)
        == 2;
    let reservation = if exact {
        environment::client::reserve(
            connection.client(),
            mutation,
            program_options,
            program_environment(&options.env),
        )
        .await
    } else {
        let mut program_options = program_options;
        program_options.env = options.env;
        execution::client::reserve(connection.client(), mutation, program_options).await
    }
    .map_err(|error| bmux_error::err!("reserving the program failed: {error}"))?
    .map_err(|error| bmux_error::err!("reserving the program failed: {error:?}"))?;
    let receipt = execution::client::launch(connection.client(), reservation)
        .await
        .map_err(|error| bmux_error::err!("launching the program failed: {error}"))?
        .map_err(|error| bmux_error::err!("launching the program failed: {error:?}"))?;
    if let Some(error) = receipt.error {
        bail!("launching the program failed: {error}");
    }
    Ok(receipt.reservation.execution)
}

/// Variables describing the terminal or multiplexer pane the caller runs in,
/// which do not describe the program's terminal.
const CALLER_TERMINAL_VARIABLES: &[&str] = &[
    "COLUMNS",
    "LINES",
    "TMUX",
    "TMUX_PANE",
    "BMUX_PANE",
    "BMUX_PANE_ID",
    "BMUX_SHELL_MARKER",
    "BMUX_SHELL_CALLBACK",
    "BMUX_ROOT_SHELL_PID",
    "BMUX_IMAGE_PROTOCOL",
    "__BMUX_NESTED_PID",
    "APPLICATION_RESURRECTION_HOST",
];

fn inherited(key: &std::ffi::OsStr) -> bool {
    !CALLER_TERMINAL_VARIABLES.contains(&key.to_string_lossy().as_ref())
}

/// The caller's environment without its own terminal's identity, overlaid
/// with the terminal the pane emulates and the explicit overrides.
#[cfg(unix)]
fn program_environment(overrides: &BTreeMap<String, String>) -> Vec<environment::EnvironmentEntry> {
    use std::os::unix::ffi::OsStringExt as _;
    let mut env: BTreeMap<std::ffi::OsString, std::ffi::OsString> = std::env::vars_os()
        .filter(|(key, _)| inherited(key))
        .collect();
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("COLORTERM".into(), "truecolor".into());
    for (key, value) in overrides {
        env.insert(key.into(), value.into());
    }
    env.into_iter()
        .map(|(key, value)| environment::EnvironmentEntry {
            key: key.into_vec(),
            value: value.into_vec(),
            encoding: Some("unix-bytes".into()),
        })
        .collect()
}

#[cfg(windows)]
fn program_environment(overrides: &BTreeMap<String, String>) -> Vec<environment::EnvironmentEntry> {
    use std::os::windows::ffi::OsStrExt as _;
    let mut env: BTreeMap<std::ffi::OsString, std::ffi::OsString> = std::env::vars_os()
        .filter(|(key, _)| inherited(key))
        .collect();
    env.insert("TERM".into(), "xterm-256color".into());
    for (key, value) in overrides {
        env.insert(key.into(), value.into());
    }
    env.into_iter()
        .map(|(key, value)| environment::EnvironmentEntry {
            key: key.encode_wide().flat_map(u16::to_le_bytes).collect(),
            value: value.encode_wide().flat_map(u16::to_le_bytes).collect(),
            encoding: Some("windows-utf16le".into()),
        })
        .collect()
}

pub async fn status(
    connection: &mut Connection,
    record: &SessionRecord,
) -> Result<execution::TerminalExecutionStatus> {
    execution::client::status(connection.client(), record.execution())
        .await
        .map_err(|error| bmux_error::err!("program status unavailable: {error}"))?
        .map_err(|error| bmux_error::err!("program status unavailable: {error:?}"))
}

pub async fn screen(
    connection: &mut Connection,
    record: &SessionRecord,
) -> Result<execution::TerminalExecutionScreen> {
    // The pointer-aware representation: the plain one refuses screens whose
    // program (or an attached client) set mouse pointer shapes.
    bmux_pane_runtime_plugin_api::pane_runtime_pointer_grid_v3::client::screen(
        connection.client(),
        GRID_FORMAT_VERSION,
        record.execution(),
    )
    .await
    .map_err(|error| bmux_error::err!("screen unavailable: {error}"))?
    .map_err(|error| bmux_error::err!("screen unavailable: {error:?}"))
}

pub async fn send(
    connection: &mut Connection,
    record: &SessionRecord,
    data: Vec<u8>,
) -> Result<()> {
    execution::client::send(connection.client(), record.execution(), data)
        .await
        .map_err(|error| bmux_error::err!("sending input failed: {error}"))?
        .map_err(|error| match error {
            execution::TerminalExecutionError::StaleExecution
            | execution::TerminalExecutionError::NotFound => {
                bmux_error::err!("the program has exited; input was not delivered")
            }
            other => bmux_error::err!("sending input failed: {other:?}"),
        })
}

pub async fn resize(
    connection: &mut Connection,
    record: &SessionRecord,
    cols: u16,
    rows: u16,
) -> Result<()> {
    execution::client::resize(connection.client(), record.execution(), cols, rows)
        .await
        .map_err(|error| bmux_error::err!("resize failed: {error}"))?
        .map_err(|error| bmux_error::err!("resize failed: {error:?}"))
}

pub async fn terminate(
    connection: &mut Connection,
    record: &SessionRecord,
    grace: Duration,
) -> Result<execution::TerminalExecutionStatus> {
    execution::client::terminate(
        connection.client(),
        record.execution(),
        u32::try_from(grace.as_millis()).unwrap_or(u32::MAX),
    )
    .await
    .map_err(|error| bmux_error::err!("stopping the program failed: {error}"))?
    .map_err(|error| bmux_error::err!("stopping the program failed: {error:?}"))
}

/// The pane program's process id, when the pane runtime knows it.
pub async fn program_pid(connection: &mut Connection, record: &SessionRecord) -> Option<u32> {
    pane_state::client::get_pane_process(connection.client(), record.session_id, record.pane_id)
        .await
        .ok()?
        .ok()?
        .pid
}

/// What the program signalled beyond its screen (title, bells, OSC 133 status).
pub async fn signals(
    connection: &mut Connection,
    record: &SessionRecord,
) -> Option<pane_state::PaneSignals> {
    pane_state::client::list_pane_signals(connection.client())
        .await
        .ok()?
        .ok()?
        .into_iter()
        .find(|signals| signals.pane_id == record.pane_id)
}

/// One event of the program's ordered output capture.
#[derive(Debug, Clone)]
pub enum CaptureEvent {
    Output { data: Vec<u8> },
    Resize { cols: u16, rows: u16 },
}

/// The capture's events since an offset, read a part at a time: memory holds one part, not
/// everything a busy program wrote.
pub struct CaptureReader {
    /// The offset of the next event.
    offset: u64,
    /// Where this read ends: the capture's end when it began, so a program that never stops
    /// writing does not keep it going.
    end: Option<u64>,
    /// The start of an event whose rest the next part holds.
    partial: Vec<u8>,
    /// Bytes read.
    pub read: u64,
    /// What the capture held at the last part.
    pub extent: Option<capture::CaptureExtent>,
}

impl CaptureReader {
    pub const fn new(offset: u64) -> Self {
        Self {
            offset,
            end: None,
            partial: Vec::new(),
            read: 0,
            extent: None,
        }
    }

    /// The offset after the last whole event read.
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// The next events, with whether the capture dropped output before them; `None` at the end.
    pub async fn next(
        &mut self,
        connection: &mut Connection,
        record: &SessionRecord,
    ) -> Result<Option<(bool, Vec<CaptureEvent>)>> {
        let at = self.offset + self.partial.len() as u64;
        if self.end.is_some_and(|end| at >= end) {
            return Ok(None);
        }
        let part = capture::client::events(
            connection.client(),
            record.execution(),
            at,
            CAPTURE_READ_BYTES,
        )
        .await
        .map_err(|error| bmux_error::err!("output capture unavailable: {error}"))?
        .map_err(|error| bmux_error::err!("output capture unavailable: {error:?}"))?;
        self.end.get_or_insert(part.extent.end_offset);
        let gap = part.offset > at;
        if gap {
            // Whole events were dropped, the one read in part with them.
            self.partial.clear();
            self.offset = part.offset;
        }
        self.read += part.data.len() as u64;
        self.extent = Some(part.extent);
        if part.data.is_empty() {
            return Ok(None);
        }
        self.partial.extend_from_slice(&part.data);
        let (events, consumed) = decode_capture(&self.partial)?;
        self.partial.drain(..consumed);
        self.offset += consumed as u64;
        Ok(Some((gap, events)))
    }
}

/// The last `lines` lines of the program's main screen, its scrollback included.
pub async fn history(
    connection: &mut Connection,
    record: &SessionRecord,
    lines: usize,
) -> Result<capture::CaptureHistory> {
    capture::client::history(
        connection.client(),
        record.execution(),
        u32::try_from(lines).unwrap_or(u32::MAX),
    )
    .await
    .map_err(|error| bmux_error::err!("output history unavailable: {error}"))?
    .map_err(|error| bmux_error::err!("output history unavailable: {error:?}"))
}

/// Decode whole frames; a frame cut off at the end is left for the next read.
fn decode_capture(bytes: &[u8]) -> Result<(Vec<CaptureEvent>, usize)> {
    use presentation::{TerminalCaptureEvent, TerminalCaptureEventKind};
    let mut events = Vec::new();
    let mut consumed = 0;
    while bytes.len() - consumed >= 4 {
        let rest = &bytes[consumed..];
        let length = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        if rest.len() < 4 + length {
            break;
        }
        let event: TerminalCaptureEvent = serde_json::from_slice(&rest[4..4 + length])
            .context("undecodable output capture frame")?;
        events.push(match event.event {
            TerminalCaptureEventKind::Output { data } => CaptureEvent::Output { data },
            TerminalCaptureEventKind::Resize { cols, rows } => CaptureEvent::Resize { cols, rows },
        });
        consumed += 4 + length;
    }
    Ok((events, consumed))
}

/// Resolve the program the way the caller's shell would: a path with a
/// separator relative to `cwd`, otherwise a search of the caller's `PATH`.
pub fn resolve_program(program: &str, cwd: &Path) -> Result<String> {
    let path = Path::new(program);
    if path.components().count() > 1 || path.is_absolute() {
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        bmux_error::ensure!(
            resolved.exists(),
            "program not found: {}",
            resolved.display()
        );
        return Ok(resolved.display().to_string());
    }
    let search = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&search) {
        let candidate = if dir.is_absolute() {
            dir.join(program)
        } else {
            cwd.join(dir).join(program)
        };
        if is_executable(&candidate) {
            return Ok(candidate.display().to_string());
        }
    }
    bail!("program '{program}' was not found on PATH")
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file() || path.with_extension("exe").is_file()
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

pub const fn state_version() -> u32 {
    STATE_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_path_components() {
        assert!(validate_name("htop-2").is_ok());
        assert!(validate_name("my_app.v1").is_ok());
        assert!(validate_name("../x").is_err());
        assert!(validate_name("").is_err());
        assert!(validate_name(".hidden").is_err());
        assert!(validate_name("a b").is_err());
    }

    #[test]
    fn capture_frames_decode_in_order() {
        use presentation::{TerminalCaptureEvent, TerminalCaptureEventKind};
        let mut bytes = Vec::new();
        for event in [
            TerminalCaptureEvent {
                mono_ns: 1,
                event: TerminalCaptureEventKind::Output {
                    data: b"hi".to_vec(),
                },
            },
            TerminalCaptureEvent {
                mono_ns: 2,
                event: TerminalCaptureEventKind::Resize { cols: 9, rows: 4 },
            },
        ] {
            let frame = serde_json::to_vec(&event).unwrap();
            bytes.extend_from_slice(&u32::try_from(frame.len()).unwrap().to_le_bytes());
            bytes.extend_from_slice(&frame);
        }
        let (events, consumed) = decode_capture(&bytes).unwrap();
        assert_eq!(consumed, bytes.len());
        assert!(matches!(&events[0], CaptureEvent::Output { data } if data == b"hi"));
        assert!(matches!(
            events[1],
            CaptureEvent::Resize { cols: 9, rows: 4 }
        ));
        // A frame cut off at the end waits for the next read.
        let (events, consumed) = decode_capture(&bytes[..bytes.len() - 3]).unwrap();
        assert_eq!(events.len(), 1);
        assert!(consumed < bytes.len());
    }

    #[test]
    fn a_request_may_take_what_is_left_and_never_less_than_configured() {
        let seconds = Duration::from_secs;
        assert_eq!(request_timeout(seconds(5), None), seconds(5));
        assert_eq!(request_timeout(seconds(5), Some(seconds(60))), seconds(60));
        assert_eq!(request_timeout(seconds(5), Some(seconds(12))), seconds(12));
        assert_eq!(request_timeout(seconds(5), Some(seconds(1))), seconds(5));
        assert_eq!(
            request_timeout(seconds(5), Some(Duration::ZERO)),
            seconds(5)
        );
    }
}
