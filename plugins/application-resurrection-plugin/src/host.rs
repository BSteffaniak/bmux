//! Durable, bounded local transport. Each socket belongs to one live pane launch.
use crate::execution::{Checkpoint, Execution};
use crate::slow_wait::SlowWait;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

mod listeners;
mod readiness;
mod scopes;
mod sockets;
use listeners::Listeners;
use scopes::NestedShell;

#[cfg(test)]
mod tests;

const PROTOCOL: &str = "application-resurrection/1";
const LIMIT: u64 = 16_384;
/// Bounds every wait of a handshake, shell callback or frame read. Those wait
/// for launch metadata delivered on another path (pane output OSC hooks, other
/// callbacks, a shell's job-control handoff), which arrives out of order and,
/// on a loaded host, many seconds late: callbacks are whole processes that must
/// start first. Waits end on events (the metadata arrives, the peer or shell
/// exits, the command boundary moves on, the launch stops), never on elapsed
/// time; this bound is only a hang guard far beyond any healthy delay. Waiting
/// grants no authority: ownership is re-verified after every wait.
pub(super) const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(300);

/// Where records are kept whose pane started without them.
const SET_ASIDE: &str = "set-aside";
/// How many of them are kept, one for each pane at most.
const SET_ASIDE_LIMIT: usize = 32;

#[derive(Clone, Copy)]
pub enum IdentityCheck<'a> {
    Legacy,
    Expected(Option<&'a str>),
}

pub struct Host {
    root: PathBuf,
    /// Where launch sockets are bound (see [`sockets`]).
    sockets: PathBuf,
    entries: Mutex<BTreeMap<String, Arc<Entry>>>,
    listeners: Arc<Listeners>,
}

struct Entry {
    endpoint: String,
    file: PathBuf,
    stopped: AtomicBool,
    /// Woken by [`Entry::stop`], to stop listening for this one.
    listeners: Arc<Listeners>,
    state: Mutex<State>,
    changed: Condvar,
    connections: std::sync::atomic::AtomicUsize,
}

impl Entry {
    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.listeners.wake();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommandPhase {
    AwaitingBoundary,
    Active,
}

struct State {
    execution: Execution,
    pid: Option<u32>,
    identity: Option<crate::process::Identity>,
    executable: Option<PathBuf>,
    shell: bool,
    initial_prompt: bool,
    replay_start: bool,
    command_phase: CommandPhase,
    epoch: u64,
    claim: Option<u32>,
    nested: Vec<NestedShell>,
    pending_replay: Option<(crate::process::Identity, switchy_uuid::Uuid, String)>,
}

impl State {
    fn install_checkpoint(&mut self, checkpoint: Checkpoint) {
        for scope in &mut self.nested {
            if let Some(execution) = &mut scope.execution
                && let Some(saved) =
                    crate::recovery::find(&checkpoint, execution.committed.invocation)
            {
                execution.committed = saved.clone();
            }
        }
        self.execution.committed = checkpoint;
    }

    fn registration_ready(&self) -> bool {
        self.pid.is_some() && self.command_phase == CommandPhase::Active
    }
}

impl Host {
    /// A host without a runtime directory: tests bind its sockets in the temporary
    /// directory.
    #[cfg(test)]
    pub fn new(root: PathBuf) -> Result<Self, String> {
        Self::with_runtime(root, None)
    }

    /// A host storing checkpoints in `root` that binds launch sockets in `runtime`
    /// (the server's runtime directory) when they fit there. Socket directories that
    /// killed hosts left behind are removed first.
    pub fn with_runtime(root: PathBuf, runtime: Option<&Path>) -> Result<Self, String> {
        if !root.is_absolute() {
            return Err("resurrection storage root must be absolute".into());
        }
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        let bases = sockets::candidates(runtime);
        let removed = sockets::sweep(&bases, sockets::SETTLE);
        if removed > 0 {
            switchy_log::debug!(removed, "removed abandoned resurrection socket directories");
        }
        Ok(Self {
            root,
            sockets: sockets::select(&bases),
            entries: Mutex::new(BTreeMap::new()),
            listeners: Arc::new(Listeners::new().map_err(|e| e.to_string())?),
        })
    }

    pub fn prepare(
        &self,
        key: &str,
        restored: bool,
        shell: bool,
        replay: bool,
    ) -> Result<String, String> {
        self.prepare_checked(key, restored, shell, replay, IdentityCheck::Legacy)
            .map(|launch| launch.endpoint)
    }

    /// Whether the record of the launch `key` is sound but of another invocation than
    /// `expected`; a copy of it is then set aside. The record itself stays until a launch
    /// replaces it, so that a kill in between leaves the same state.
    pub fn set_aside(&self, key: &str, expected: Option<&str>) -> Result<bool, String> {
        check_key(key)?;
        let entries = self.entries.lock().map_err(|e| e.to_string())?;
        if entries
            .get(key)
            .is_some_and(|entry| !entry.stopped.load(Ordering::SeqCst))
        {
            return Err("resurrection launch is running".into());
        }
        let name = format!("{key}.json");
        let Some(checkpoint) = load_checkpoint(&self.root.join(&name))? else {
            return Ok(false);
        };
        if expected == Some(checkpoint.invocation.to_string().as_str()) {
            return Ok(false);
        }
        let aside = self.root.join(SET_ASIDE);
        std::fs::create_dir_all(&aside).map_err(|e| e.to_string())?;
        std::fs::set_permissions(&aside, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        let target = aside.join(name);
        // A second crash leaves a record of nothing: it does not replace what was kept.
        let holds_something = checkpoint.descriptor.is_some() || !checkpoint.commands.is_empty();
        if holds_something || !target.exists() {
            save(&target, &checkpoint)?;
            keep_newest(&aside, SET_ASIDE_LIMIT);
        }
        Ok(true)
    }

    pub fn prepare_checked(
        &self,
        key: &str,
        restored: bool,
        shell: bool,
        replay: bool,
        identity: IdentityCheck<'_>,
    ) -> Result<
        bmux_application_resurrection_plugin_api::resurrection_launch_v2::PreparedLaunch,
        String,
    > {
        check_key(key)?;
        let mut entries = self.entries.lock().map_err(|e| e.to_string())?;
        if entries.len() >= 1024 && !entries.contains_key(key) {
            return Err("resurrection launch limit reached".into());
        }
        if let Some(old) = entries.get(key) {
            stop_and_drain(old)?;
        }
        let file = self.root.join(format!("{key}.json"));
        let execution = if restored && (!shell || replay) {
            load_checkpoint(&file)?.map_or_else(
                || match identity {
                    IdentityCheck::Expected(Some(_)) => {
                        Err("pane references a missing resurrection checkpoint".into())
                    }
                    _ => Ok(Execution::manual()),
                },
                |checkpoint| {
                    if let IdentityCheck::Expected(expected) = identity
                        && expected != Some(checkpoint.invocation.to_string().as_str())
                    {
                        return Err(format!(
                            "resurrection checkpoint does not match pane invocation for launch {key}: \
                             pane expected {}, checkpoint contains {}; restore requires the matching \
                             pane snapshot and checkpoint; checkpoint preserved, resume refused",
                            expected.unwrap_or("<missing>"),
                            checkpoint.invocation,
                        ));
                    }
                    Execution::resurrect(checkpoint).map_err(str::to_owned)
                },
            )?
        } else {
            Execution::manual()
        };
        let invocation = execution.committed.invocation.to_string();
        save(&file, &execution.committed)?;
        let directory = sockets::create(&self.sockets)?;
        let socket = directory.path().join(sockets::SOCKET);
        let listener = bmux_socket_path::address(&socket)
            .and_then(UnixListener::bind)
            .map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let endpoint = format!("v1:{}", socket.display());
        let entry = Arc::new(Entry {
            endpoint: endpoint.clone(),
            file,
            stopped: AtomicBool::new(false),
            listeners: Arc::clone(&self.listeners),
            changed: Condvar::new(),
            connections: std::sync::atomic::AtomicUsize::new(0),
            state: Mutex::new(State {
                execution,
                pid: None,
                identity: None,
                executable: None,
                shell,
                initial_prompt: shell,
                replay_start: shell && replay,
                command_phase: if shell {
                    CommandPhase::AwaitingBoundary
                } else {
                    CommandPhase::Active
                },
                epoch: 0,
                claim: None,
                nested: Vec::new(),
                pending_replay: None,
            }),
        });
        self.listeners
            .listen(Arc::clone(&entry), listener, directory)
            .map_err(|e| e.to_string())?;
        entries.insert(key.to_owned(), entry);
        Ok(
            bmux_application_resurrection_plugin_api::resurrection_launch_v2::PreparedLaunch {
                endpoint,
                invocation,
            },
        )
    }

    fn entry(&self, key: &str, endpoint: &str) -> Result<Arc<Entry>, String> {
        self.entries
            .lock()
            .map_err(|e| e.to_string())?
            .get(key)
            .filter(|entry| entry.endpoint == endpoint && !entry.stopped.load(Ordering::SeqCst))
            .cloned()
            .ok_or_else(|| "stale launch endpoint".into())
    }

    pub fn bind(&self, key: &str, endpoint: &str, pid: u32) -> Result<bool, String> {
        let entry = self.entry(key, endpoint)?;
        let identity = crate::process::inspect(pid)?.identity;
        let executable = crate::process::executable(pid).ok();
        let mut state = entry.state.lock().map_err(|e| e.to_string())?;
        if entry.stopped.load(Ordering::SeqCst) || state.pid.is_some() || pid == 0 {
            return Err("launch already bound or invalid PID".into());
        }
        state.pid = Some(pid);
        state.identity = Some(identity);
        state.executable = executable;
        entry.changed.notify_all();
        Ok(true)
    }

    pub fn boundary(&self, key: &str, endpoint: &str, prompt: bool) -> Result<bool, String> {
        self.advance_boundary(key, endpoint, prompt)
            .map(|(changed, _)| changed)
    }

    pub fn boundary_identity(
        &self,
        key: &str,
        endpoint: &str,
        prompt: bool,
    ) -> Result<String, String> {
        self.advance_boundary(key, endpoint, prompt)
            .map(|(_, invocation)| invocation)
    }

    fn advance_boundary(
        &self,
        key: &str,
        endpoint: &str,
        prompt: bool,
    ) -> Result<(bool, String), String> {
        let entry = self.entry(key, endpoint)?;
        let mut state = entry.state.lock().map_err(|e| e.to_string())?;
        if entry.stopped.load(Ordering::SeqCst) {
            return Err("stale execution boundary".into());
        }
        if !state.shell {
            return Ok((false, state.execution.committed.invocation.to_string()));
        }
        if !prompt && state.initial_prompt {
            // Shell startup DEBUG/pre-exec hooks are not the replayed invocation.
            return Ok((false, state.execution.committed.invocation.to_string()));
        }
        if prompt && state.initial_prompt {
            state.command_phase = CommandPhase::AwaitingBoundary;
            state.initial_prompt = false;
            return Ok((true, state.execution.committed.invocation.to_string()));
        }
        if prompt && state.command_phase == CommandPhase::AwaitingBoundary {
            // No command started since the last prompt, so none ended: the shell
            // only ran its prompt hooks again. Nushell does so whenever the
            // terminal answers its cursor-position query after reedline's
            // timeout, which a loaded host does. Ending the invocation here would
            // drop the restoration offer before the replayed command starts.
            return Ok((false, state.execution.committed.invocation.to_string()));
        }
        state.command_phase = if prompt {
            CommandPhase::AwaitingBoundary
        } else {
            CommandPhase::Active
        };
        entry.changed.notify_all();
        if !prompt && state.replay_start {
            state.replay_start = false;
            return Ok((true, state.execution.committed.invocation.to_string()));
        }
        state.initial_prompt = false;
        state.replay_start = false;
        let next = Execution::manual();
        if let Err(error) = save(&entry.file, &next.committed) {
            entry.stop();
            return Err(error);
        }
        state.execution.end();
        state.execution = next;
        state.epoch = state
            .epoch
            .checked_add(1)
            .ok_or("execution epoch exhausted")?;
        state.claim = None;
        state.nested.clear();
        state.pending_replay = None;
        Ok((true, state.execution.committed.invocation.to_string()))
    }

    pub fn take_replay(&self, key: &str, endpoint: &str) -> Result<Option<String>, String> {
        let entry = self.entry(key, endpoint)?;
        let mut state = entry.state.lock().map_err(|error| error.to_string())?;
        let Some((identity, invocation, command)) = state.pending_replay.take() else {
            return Ok(None);
        };
        if !crate::process::current(identity)
            || !state
                .nested
                .iter()
                .any(|scope| scope.owns_replay(identity, invocation))
        {
            return Err("nested replay owner is stale".into());
        }
        Ok(Some(command))
    }

    /// Fence and drain every writer before releasing the host. On failure the
    /// entries remain owned so the lifecycle can report cleanup-required and retry.
    pub fn shutdown(&self) -> Result<(), String> {
        let mut entries = self.entries.lock().map_err(|error| error.to_string())?;
        for entry in entries.values() {
            stop_and_drain(entry)?;
        }
        entries.clear();
        Ok(())
    }

    pub fn close(&self, key: &str, endpoint: &str) -> Result<bool, String> {
        let mut entries = self.entries.lock().map_err(|e| e.to_string())?;
        let entry = entries
            .get(key)
            .filter(|entry| entry.endpoint == endpoint)
            .ok_or("stale launch endpoint")?;
        stop_and_drain(entry)?;
        entries.remove(key);
        Ok(true)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Ok(entries) = self.entries.lock() {
            for entry in entries.values() {
                if let Err(error) = stop_and_drain(entry) {
                    switchy_log::warn!(%error, "failed draining resurrection writer during shutdown");
                }
            }
        }
    }
}

fn stop_and_drain(entry: &Entry) -> Result<(), String> {
    entry.stop();
    // Serialize with checkpoint replacement. A writer already holding this lock
    // finishes before the successor reads durable state; later writers are fenced.
    let mut state = entry.state.lock().map_err(|e| e.to_string())?;
    entry.changed.notify_all();
    state.execution.end();
    Ok(())
}

fn check_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > 100 || !key.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return Err("invalid launch key".into());
    }
    Ok(())
}

/// Remove all but the `limit` files of `directory` written last.
fn keep_newest(directory: &Path, limit: usize) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut files = entries
        .flatten()
        .filter_map(|entry| {
            let written = entry.metadata().ok()?.modified().ok()?;
            Some((written, entry.path()))
        })
        .collect::<Vec<_>>();
    files.sort();
    for (_, path) in files.iter().take(files.len().saturating_sub(limit)) {
        if let Err(error) = std::fs::remove_file(path) {
            switchy_log::warn!(%error, "old resurrection record not removed");
        }
    }
}

fn load_checkpoint(path: &Path) -> Result<Option<Checkpoint>, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read resurrection checkpoint: {error}")),
    };
    let mut bytes = Vec::new();
    file.take(65_537)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > 65_536 {
        return Err("oversized checkpoint".into());
    }
    let checkpoint: Checkpoint =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    checkpoint.validate().map_err(str::to_owned)?;
    Ok(Some(checkpoint))
}

fn save(path: &Path, checkpoint: &Checkpoint) -> Result<(), String> {
    checkpoint.validate().map_err(str::to_owned)?;
    let bytes = serde_json::to_vec(checkpoint).map_err(|error| error.to_string())?;
    if bytes.len() > 65_536 {
        return Err("oversized checkpoint".into());
    }
    let parent = path.parent().ok_or("missing checkpoint directory")?;
    switchy_fs::standard::sync::replace_with_tempfile(path, &bytes).map_err(|e| e.to_string())?;
    std::fs::File::open(parent)
        .and_then(|file| file.sync_all())
        .map_err(|e| e.to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    protocol: String,
    application: String,
    pid: u32,
    accept_restore: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    operation: String,
    revision: u64,
    descriptor: Option<serde_json::Value>,
}

fn receive<T: serde::de::DeserializeOwned>(
    reader: &mut BufReader<UnixStream>,
) -> Result<T, String> {
    let mut bytes = Vec::new();
    reader
        .take(LIMIT)
        .read_until(b'\n', &mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 >= LIMIT || bytes.last() != Some(&b'\n') {
        return Err("invalid frame length".into());
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}
fn send(stream: &mut UnixStream, value: &serde_json::Value) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if bytes.len() as u64 + 1 >= LIMIT {
        return Err("response too large".into());
    }
    stream
        .write_all(&bytes)
        .and_then(|()| stream.write_all(b"\n"))
        .map_err(|e| e.to_string())
}

fn configure_stream(stream: &UnixStream) -> Result<u32, String> {
    // Accepted sockets can inherit O_NONBLOCK on BSD/macOS. Framing below uses
    // bounded blocking reads; explicitly set the mode rather than race the hello.
    stream
        .set_nonblocking(false)
        .map_err(|error| error.to_string())?;
    stream
        .set_read_timeout(Some(HANG_GUARD))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(HANG_GUARD))
        .map_err(|e| e.to_string())?;
    peer_pid(stream)
}

#[cfg(test)]
fn receive_hello(reader: &mut BufReader<UnixStream>, peer: u32) -> Result<Hello, String> {
    let hello: Hello = receive(reader)?;
    if hello.protocol != PROTOCOL
        || hello.application.is_empty()
        || hello.application.len() > 128
        || peer != hello.pid
    {
        return Err("invalid protocol or peer identity".into());
    }
    Ok(hello)
}

/// Wait on `entry.changed` until `probe` yields a value, the launch stops, or
/// `deadline` passes (`Ok(None)`). Wakes are event-driven; a short bounded
/// slice also rechecks conditions that change without a notification (process
/// liveness inside `probe`).
fn wait_until<T>(
    entry: &Entry,
    deadline: std::time::Instant,
    (peer, waiting_for): (u32, &str),
    mut probe: impl FnMut(&State) -> Result<Option<T>, Rejection>,
) -> Result<Option<T>, Rejection> {
    let mut slow = SlowWait::new();
    let mut state = entry
        .state
        .lock()
        .map_err(|_| Rejection("launch_unavailable", "launch state lock poisoned"))?;
    loop {
        if entry.stopped.load(Ordering::SeqCst) {
            return Err(Rejection(
                "launch_unavailable",
                "launch stopped while awaiting ordering",
            ));
        }
        if let Some(value) = probe(&state)? {
            return Ok(Some(value));
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        slow.note(peer, waiting_for);
        (state, _) = entry
            .changed
            .wait_timeout(state, remaining.min(std::time::Duration::from_millis(50)))
            .map_err(|_| Rejection("launch_unavailable", "launch state lock poisoned"))?;
    }
}

fn wait_for_command_boundary(
    entry: &Entry,
    peer: crate::process::Identity,
    deadline: std::time::Instant,
) -> Result<(), Rejection> {
    // Bind and shell metadata arrive independently of the application socket.
    // Acknowledge no application state until the shell's command boundary has
    // established its invocation; otherwise a delayed boundary erases that state.
    wait_until(
        entry,
        deadline,
        (peer.pid, "the shell's command boundary"),
        |state| {
            peer_alive(peer)?;
            Ok(state.registration_ready().then_some(()))
        },
    )?
    .ok_or(Rejection(
        "launch_unavailable",
        "launch has no bound owner in an active command",
    ))
}

/// A public rejection code and the private reason it was chosen (logged only).
struct Rejection(&'static str, &'static str);

struct Accepted {
    peer: u32,
    peer_identity: crate::process::Identity,
    root: crate::process::Identity,
    invocation: switchy_uuid::Uuid,
    hello: Hello,
    registration: crate::execution::Registration,
    epoch: u64,
    offer: Option<String>,
}

#[cfg(test)]
fn accept_with_inspector(
    entry: &Entry,
    reader: &mut BufReader<UnixStream>,
    inspect: impl FnOnce(u32, crate::process::Identity, bool, &dyn Fn() -> bool) -> Result<bool, String>,
) -> Result<Accepted, Rejection> {
    let peer = configure_stream(reader.get_ref())
        .map_err(|_| Rejection("invalid_handshake", "peer credentials unavailable"))?;
    let hello = receive_hello(reader, peer)
        .map_err(|_| Rejection("invalid_handshake", "invalid hello frame"))?;
    accept_hello(entry, peer, hello, inspect)
}

fn accept_hello(
    entry: &Entry,
    peer: u32,
    hello: Hello,
    inspect: impl FnOnce(u32, crate::process::Identity, bool, &dyn Fn() -> bool) -> Result<bool, String>,
) -> Result<Accepted, Rejection> {
    if hello.protocol != PROTOCOL
        || hello.application.is_empty()
        || hello.application.len() > 128
        || hello.pid != peer
    {
        return Err(Rejection("invalid_handshake", "invalid hello fields"));
    }
    // One hang guard covers every wait of this handshake.
    let deadline = std::time::Instant::now() + HANG_GUARD;
    let peer_identity = crate::process::inspect(peer)
        .map_err(|_| {
            Rejection(
                "ownership_verification_unavailable",
                "peer process inspection failed",
            )
        })?
        .identity;
    wait_for_command_boundary(entry, peer_identity, deadline)?;
    let (invocation, root, shell, observed_epoch) =
        registration_target(entry, peer_identity, deadline)?;
    // Native inspection must not prevent a command boundary or final snapshot from
    // fencing this invocation. Revalidate the epoch after the probe completes.
    if !inspect(peer, root, shell, &|| {
        command_current(entry, observed_epoch)
    })
    .map_err(|_| {
        Rejection(
            "ownership_verification_unavailable",
            "foreground inspection failed",
        )
    })? {
        return Err(Rejection(
            "ownership_rejected",
            "peer is not the shell's foreground child",
        ));
    }
    let (registration, epoch, offer) = {
        let mut state = entry
            .state
            .lock()
            .map_err(|_| Rejection("launch_unavailable", "launch state lock poisoned"))?;
        if entry.stopped.load(Ordering::SeqCst)
            || state.epoch != observed_epoch
            || state.command_phase != CommandPhase::Active
        {
            return Err(Rejection(
                "ownership_rejected",
                "command boundary or epoch changed during inspection",
            ));
        }
        let execution = scopes::execution_mut(&mut state, invocation)
            .map_err(|_| Rejection("launch_unavailable", "invocation no longer registered"))?;
        let registration = execution
            .register(switchy_uuid::Uuid::new_v4())
            .map_err(|_| {
                Rejection(
                    "launch_unavailable",
                    "execution unavailable or already owned",
                )
            })?;
        let offer = if hello.accept_restore {
            execution
                .offer(registration)
                .map_err(|_| Rejection("launch_unavailable", "stale registration"))?
                .map(str::to_owned)
        } else {
            None
        };
        scopes::claim(&mut state, invocation, peer_identity)
            .map_err(|_| Rejection("ownership_rejected", "invocation already claimed"))?;
        (registration, state.epoch, offer)
    };
    Ok(Accepted {
        peer,
        peer_identity,
        root,
        invocation,
        hello,
        registration,
        epoch,
        offer,
    })
}

fn registration_target(
    entry: &Entry,
    peer: crate::process::Identity,
    deadline: std::time::Instant,
) -> Result<(switchy_uuid::Uuid, crate::process::Identity, bool, u64), Rejection> {
    // The root shell's boundaries arrive through pane output and nested shells'
    // through their own callbacks, in no fixed order with this socket, and a
    // callback is a whole process that must start first. Wait for the
    // authoritative boundary, however late, instead of assigning the outer command.
    wait_until(
        entry,
        deadline,
        (peer.pid, "the application's own invocation"),
        |state| {
            peer_alive(peer)?;
            Ok((state.command_phase == CommandPhase::Active)
                .then(|| scopes::target(state, peer.pid).ok())
                .flatten()
                .map(|(invocation, root)| (invocation, root, state.shell, state.epoch)))
        },
    )?
    .ok_or(Rejection(
        "ownership_rejected",
        "no unclaimed invocation for peer within hang guard",
    ))
}

/// Ends a wait for a peer that no longer exists: nothing can make it an owner.
fn peer_alive(peer: crate::process::Identity) -> Result<(), Rejection> {
    if crate::process::current(peer) {
        Ok(())
    } else {
        Err(Rejection(
            "ownership_rejected",
            "peer exited while awaiting its command boundary",
        ))
    }
}

/// Whether the command observed at `epoch` is still the shell's current one.
fn command_current(entry: &Entry, epoch: u64) -> bool {
    !entry.stopped.load(Ordering::SeqCst)
        && entry
            .state
            .lock()
            .is_ok_and(|state| state.epoch == epoch && state.command_phase == CommandPhase::Active)
}

fn serve(entry: &Entry, stream: UnixStream) -> Result<(), String> {
    let peer = configure_stream(&stream)?;
    let mut reader = BufReader::new(stream);
    // Peek one bounded frame to dispatch shell callbacks on the same socket.
    // Re-chain it for the existing application decoder without relaxing its schema.
    let frame: serde_json::Value = receive(&mut reader)?;
    if frame["protocol"] == scopes::PROTOCOL {
        let boundary: scopes::Boundary =
            serde_json::from_value(frame).map_err(|error| error.to_string())?;
        let operation = boundary.operation.clone();
        let shell_pid = boundary.shell_pid;
        let result = scopes::handle(entry, peer, boundary);
        let elsewhere = matches!(&result, Err(error) if error.code == crate::shell::ELSEWHERE);
        if let Err(error) = &result
            && !elsewhere
        {
            let state = entry.state.lock().map_err(|error| error.to_string())?;
            switchy_log::warn!(code = error.code, detail = %error.detail, %operation, peer_pid = peer,
                shell_pid, owner_pid = ?state.pid, invocation = %state.execution.committed.invocation,
                "shell callback rejected");
        }
        send(
            reader.get_mut(),
            &serde_json::json!({
                "protocol": scopes::PROTOCOL, "ok": result.is_ok(),
                "error": result.as_ref().err().map(|error| serde_json::json!({"code": error.code})),
                "replay": result.as_ref().ok().and_then(|command| command.as_deref()),
            }),
        )?;
        if elsewhere {
            return Ok(());
        }
        return result.map(|_| ()).map_err(|error| error.code.to_owned());
    }
    serve_application(entry, reader, frame)
}

/// The live ownership check of an accepted handshake (see
/// [`crate::process::foreground_child`]).
fn foreground_owner(
    peer: u32,
    root: crate::process::Identity,
    shell: bool,
    command_current: &dyn Fn() -> bool,
) -> Result<bool, String> {
    crate::process::foreground_child(
        peer,
        root,
        shell,
        std::time::Instant::now() + HANG_GUARD,
        command_current,
    )
}

/// Whether the registered `peer` still owns the command it registered in at
/// `epoch`, checked again before each update is persisted.
fn still_owner(
    entry: &Entry,
    peer: u32,
    peer_identity: crate::process::Identity,
    root: crate::process::Identity,
    epoch: u64,
) -> Result<bool, String> {
    let shell = {
        let state = entry.state.lock().map_err(|e| e.to_string())?;
        if state.epoch != epoch || entry.stopped.load(Ordering::SeqCst) {
            return Ok(false);
        }
        state.shell
    };
    Ok(crate::process::current(peer_identity)
        && foreground_owner(peer, root, shell, &|| command_current(entry, epoch))?)
}

fn serve_application(
    entry: &Entry,
    mut reader: BufReader<UnixStream>,
    frame: serde_json::Value,
) -> Result<(), String> {
    // The first frame has already been authenticated by the accepted socket.
    let hello: Hello = serde_json::from_value(frame).map_err(|error| error.to_string())?;
    let peer = peer_pid(reader.get_ref())?;
    let accepted = accept_hello(entry, peer, hello, foreground_owner);
    let Accepted {
        peer,
        peer_identity,
        root,
        invocation,
        hello,
        registration,
        epoch,
        offer,
    } = match accepted {
        Ok(accepted) => accepted,
        Err(Rejection(code, reason)) => {
            switchy_log::warn!(code, reason, peer, "application handshake rejected");
            // Send a bounded, public reason rather than private paths or raw OS errors.
            let _ = send(
                reader.get_mut(),
                &serde_json::json!({"protocol": PROTOCOL, "error": {"code": code}}),
            );
            return Err(format!("resurrection handshake rejected: {code}"));
        }
    };
    let offer = offer
        .map(|value| serde_json::from_str::<serde_json::Value>(&value))
        .transpose()
        .map_err(|e| e.to_string())?;
    send(
        reader.get_mut(),
        &serde_json::json!({"protocol": PROTOCOL, "restore": offer}),
    )?;
    // Poll readiness rather than timing out an idle application. Frame reads remain bounded.
    loop {
        if entry.stopped.load(Ordering::SeqCst) {
            return Ok(());
        }
        if entry.state.lock().map_err(|e| e.to_string())?.epoch != epoch {
            return Ok(());
        }
        let mut poll = libc::pollfd {
            fd: reader.get_ref().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll references one initialized pollfd for the duration of the call.
        if reader.buffer().is_empty() && unsafe { libc::poll(&raw mut poll, 1, 100) } == 0 {
            continue;
        }
        let update: Selection = receive(&mut reader)?;
        if update.operation != "selection" {
            return Err("unsupported operation".into());
        }
        if update.descriptor.as_ref().is_some_and(|value| {
            value.get("application").and_then(serde_json::Value::as_str)
                != Some(hello.application.as_str())
        }) {
            return Err("application mismatch".into());
        }
        let descriptor = update
            .descriptor
            .map(|value| serde_json::to_string(&value))
            .transpose()
            .map_err(|e| e.to_string())?;
        if !still_owner(entry, peer, peer_identity, root, epoch)? {
            return Err("stale execution".into());
        }
        let mut state = entry.state.lock().map_err(|e| e.to_string())?;
        if state.epoch != epoch || entry.stopped.load(Ordering::SeqCst) {
            return Err("stale execution".into());
        }
        let candidate = scopes::execution_mut(&mut state, invocation)?
            .update(registration, update.revision, descriptor)
            .map_err(str::to_owned)?;
        let mut durable = state.execution.committed.clone();
        *crate::recovery::find_mut(&mut durable, invocation).ok_or("stale nested invocation")? =
            candidate.clone();
        if let Err(error) = save(&entry.file, &durable) {
            entry.stop();
            return Err(error);
        }
        scopes::execution_mut(&mut state, invocation)?
            .committed(candidate)
            .map_err(str::to_owned)?;
        state.install_checkpoint(durable);
        send(
            reader.get_mut(),
            &serde_json::json!({"revision": update.revision}),
        )?;
    }
}

fn peer_pid(stream: &UnixStream) -> Result<u32, String> {
    #[cfg(target_os = "macos")]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: both output pointers reference valid initialized credential storage.
        let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut uid, &raw mut gid) };
        // SAFETY: geteuid has no arguments or memory-safety preconditions.
        if result != 0 || uid != unsafe { libc::geteuid() } {
            return Err("resurrection peer user identity mismatch".into());
        }
        let mut pid: libc::pid_t = 0;
        let mut length = u32::try_from(std::mem::size_of_val(&pid)).map_err(|e| e.to_string())?;
        // SAFETY: buffer and length point to valid initialized storage of the expected size.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &raw mut length,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        u32::try_from(pid).map_err(|e| e.to_string())
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: all-zero is a valid initial representation for integer-only ucred;
        // getsockopt fills it before its fields are used.
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut length =
            u32::try_from(std::mem::size_of_val(&credentials)).map_err(|e| e.to_string())?;
        // SAFETY: credentials and length are valid buffers for SO_PEERCRED.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut credentials).cast(),
                &raw mut length,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // SAFETY: geteuid has no arguments or memory-safety preconditions.
        if credentials.uid != unsafe { libc::geteuid() } {
            return Err("resurrection peer user identity mismatch".into());
        }
        u32::try_from(credentials.pid).map_err(|e| e.to_string())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = stream;
        Err("peer PID authentication unsupported".into())
    }
}
