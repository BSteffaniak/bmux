//! Shell-scope lifecycle on the per-pane control socket.

use super::{CommandPhase, Entry, State, save};
use crate::execution::Execution;
use crate::process::{self, Identity};
use crate::recovery::{self, Command};
use serde::Deserialize;
use switchy_uuid::Uuid;

pub(super) const PROTOCOL: &str = "bmux-shell-invocation/1";

/// How long a callback waits for its shell to get the terminal. The shell
/// shows no prompt until the callback is answered, so unlike an application's
/// handshake this wait is short: a handover takes milliseconds, and a shell
/// refused here registers at its next prompt.
const TERMINAL_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

pub(super) struct NestedShell {
    identity: Identity,
    parent: Uuid,
    shell: String,
    pub execution: Option<Execution>,
    replay: bool,
    offered: bool,
    pub claim: Option<Identity>,
}

impl NestedShell {
    pub(super) fn owns_replay(&self, identity: Identity, invocation: Uuid) -> bool {
        self.identity == identity
            && self.replay
            && self.offered
            && self
                .execution
                .as_ref()
                .is_some_and(|execution| execution.committed.invocation == invocation)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Boundary {
    pub protocol: String,
    pub(super) operation: String,
    shell: String,
    pub(super) shell_pid: u32,
    text: String,
    cwd: String,
}

pub(super) fn handle(
    entry: &Entry,
    peer: u32,
    boundary: Boundary,
) -> Result<Option<String>, super::readiness::Rejection> {
    use super::readiness::{self, Rejection};
    let deadline = std::time::Instant::now() + super::HANG_GUARD;
    if boundary.protocol != PROTOCOL
        || !matches!(boundary.operation.as_str(), "prompt" | "start" | "location")
    {
        return Err(Rejection::new(
            "invalid_operation",
            "invalid shell lifecycle operation",
        ));
    }
    let callback = process::inspect(peer)
        .map_err(|error| Rejection::new("callback_identity_unavailable", error))?;
    let shell = process::ancestor(peer, boundary.shell_pid)
        .map_err(|error| Rejection::new("shell_ancestry_rejected", error))?;
    // Such a shell has nothing to wait for: its pane's shell may be back at its prompt.
    if runs_elsewhere(entry, shell) {
        return Err(elsewhere());
    }
    readiness::wait(entry, shell.identity, deadline)?;
    if !process::current(callback.identity) {
        return Err(Rejection::new(
            "callback_identity_changed",
            "callback process changed while awaiting readiness",
        ));
    }
    // Waiting grants no authority: redo executable, ancestry and foreground
    // verification against live processes after readiness is established.
    let result = handle_ready(entry, peer, shell.identity, boundary);
    // A nested boundary can complete an application handshake waiting in
    // `registration_target`; wake it instead of leaving it to its poll slice.
    entry.changed.notify_all();
    result.map_err(|error| {
        // The pane's shell may have become known only during the wait.
        if runs_elsewhere(entry, shell) {
            return elsewhere();
        }
        let code = match error.as_str() {
            "invalid shell lifecycle operation" => "invalid_operation",
            "shell executable identity mismatch" => "shell_executable_mismatch",
            "callback does not belong to shell terminal" => "callback_terminal_mismatch",
            "shell belongs to another pane terminal or session" => "owner_terminal_mismatch",
            "shell execution stopped" => "execution_stopped",
            "owner command boundary not active" => "command_boundary_not_ready",
            "owner process identity changed" => "owner_identity_changed",
            "requesting shell identity changed" => "shell_identity_changed",
            "launch owner is not a shell" => "owner_not_shell",
            _ => "shell_boundary_rejected",
        };
        Rejection::new(code, error)
    })
}

fn elsewhere() -> super::readiness::Rejection {
    super::readiness::Rejection::new(
        crate::shell::ELSEWHERE,
        "shell runs in a terminal of its own below the pane",
    )
}

/// Whether `shell` belongs to another terminal and session than its pane's shell: a program in
/// the pane that is a terminal itself (tmux, an editor) started it. Its commands are not the
/// pane's, and it is no error that it inherited the pane's callback.
fn runs_elsewhere(entry: &Entry, shell: process::Process) -> bool {
    let Some(root) = entry.state.lock().ok().and_then(|state| state.identity) else {
        return false;
    };
    process::inspect(root.pid)
        .is_ok_and(|owner| owner.identity == root && in_other_terminal(shell, owner))
}

/// A shell without a terminal, or with only one of the two in common, is no such shell: it is
/// refused aloud.
fn in_other_terminal(shell: process::Process, owner: process::Process) -> bool {
    owner.session != shell.session
        && owner.terminal != shell.terminal
        && !matches!(shell.terminal, 0 | -1)
}

fn handle_ready(
    entry: &Entry,
    peer: u32,
    expected: Identity,
    boundary: Boundary,
) -> Result<Option<String>, String> {
    if boundary.protocol != PROTOCOL
        || !matches!(boundary.operation.as_str(), "prompt" | "start" | "location")
    {
        return Err("invalid shell lifecycle operation".into());
    }
    let callback = process::inspect(peer)?;
    let shell = process::ancestor(peer, boundary.shell_pid)?;
    if shell.identity != expected {
        return Err("requesting shell identity changed".into());
    }
    let executable = process::executable(shell.identity.pid)?;
    let declared = std::fs::canonicalize(&boundary.shell).map_err(|error| error.to_string())?;
    if std::fs::canonicalize(executable).map_err(|error| error.to_string())? != declared
        || !process::current(shell.identity)
    {
        return Err("shell executable identity mismatch".into());
    }
    let epoch = entry.state.lock().map_err(|error| error.to_string())?.epoch;
    let owned = await_terminal(
        callback,
        shell,
        process::inspect,
        |pid| process::ancestor(pid, shell.identity.pid).is_ok(),
        std::time::Instant::now() + TERMINAL_WAIT,
        &|| awaits_terminal(entry, shell.identity, epoch),
    )?;
    if !owned {
        return Err("callback does not belong to shell terminal".into());
    }
    advance(entry, shell, boundary)
}

/// Whether `shell`, which called back at `epoch`, is still worth waiting for.
///
/// A nested shell is part of the command its pane's shell runs, and ends with
/// it. The pane's own shell calls back from its prompt, where no command is
/// active, and stays for as long as it lives.
fn awaits_terminal(entry: &Entry, shell: Identity, epoch: u64) -> bool {
    process::current(shell)
        && !entry.stopped.load(std::sync::atomic::Ordering::SeqCst)
        && (entry
            .state
            .lock()
            .is_ok_and(|state| state.identity == Some(shell))
            || super::command_current(entry, epoch))
}

/// Whether the terminal's foreground belongs to `shell`: `callback` itself, or
/// a process below the shell.
///
/// The shell that started this one hands it the terminal some time after the
/// fork, and on a loaded host its first prompt callback can come before that.
/// Wait for the handoff as [`process::foreground_child`] does, for as long as
/// `command_current` holds, but only until `deadline`. No lock is held, and
/// `advance` checks the shell and its owner again afterwards.
fn await_terminal(
    mut callback: process::Process,
    shell: process::Process,
    mut reread: impl FnMut(u32) -> Result<process::Process, String>,
    below_shell: impl Fn(u32) -> bool,
    deadline: std::time::Instant,
    command_current: &dyn Fn() -> bool,
) -> Result<bool, String> {
    let identity = callback.identity;
    loop {
        // Session and terminal are set at the fork; no wait changes them.
        if callback.identity != identity
            || callback.session != shell.session
            || callback.terminal != shell.terminal
            || callback.group <= 0
        {
            return Ok(false);
        }
        if callback.group == callback.foreground
            || u32::try_from(callback.foreground).is_ok_and(&below_shell)
        {
            return Ok(true);
        }
        if !command_current() || std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        // No event announces the handoff; poll it.
        std::thread::sleep(std::time::Duration::from_millis(2));
        callback = reread(identity.pid)?;
    }
}

fn advance(
    entry: &Entry,
    shell: process::Process,
    boundary: Boundary,
) -> Result<Option<String>, String> {
    let mut state = entry.state.lock().map_err(|error| error.to_string())?;
    if entry.stopped.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("shell execution stopped".into());
    }
    if !process::current(shell.identity) {
        return Err("requesting shell identity changed".into());
    }
    if state.identity == Some(shell.identity)
        && state
            .executable
            .as_deref()
            .and_then(|path| path.canonicalize().ok())
            .zip(std::path::Path::new(&boundary.shell).canonicalize().ok())
            .is_some_and(|(owner, declared)| owner == declared)
    {
        // The pane owner's existing authenticated OSC hooks own root boundaries.
        return Ok(None);
    }
    verify_nested_owner(&state, shell)?;
    // Dead shells cannot retain claims on a successor process with a recycled PID.
    state
        .nested
        .retain(|scope| process::current(scope.identity));
    let index = register(&mut state, shell, &boundary)?;
    persist_generation(entry, &mut state, index)?;
    if state.nested[index].shell != boundary.shell {
        return Err("shell scope executable changed".into());
    }
    if boundary.operation == "location" {
        if state.nested[index].replay {
            let parent = state.nested[index].parent;
            let command = recovery::find(&state.execution.committed, parent)
                .and_then(|checkpoint| checkpoint.commands.first())
                .ok_or("missing nested replay command")?;
            return Ok(Some(command.cwd.clone()));
        }
        return Ok(None);
    }
    if boundary.operation == "prompt" && state.nested[index].replay {
        // Offer the host-recorded command once at the recreated shell's first
        // prompt. Keep the descriptor until a durable application update.
        let parent = state.nested[index].parent;
        let command = recovery::find(&state.execution.committed, parent)
            .and_then(|checkpoint| checkpoint.commands.first())
            .ok_or("missing nested replay command")?;
        let text = command.text.clone();
        if state.pending_replay.is_some() || state.nested[index].offered {
            return Err("nested replay already offered".into());
        }
        let invocation = state.nested[index]
            .execution
            .as_ref()
            .ok_or("missing replay execution")?
            .committed
            .invocation;
        state.pending_replay = Some((shell.identity, invocation, text));
        state.nested[index].offered = true;
        return Ok(Some(String::new()));
    }
    if boundary.operation == "start" && state.nested[index].replay {
        let parent = state.nested[index].parent;
        let expected = recovery::find(&state.execution.committed, parent)
            .and_then(|checkpoint| checkpoint.commands.first())
            .ok_or("missing nested replay command")?;
        if expected.text != boundary.text || expected.cwd != boundary.cwd {
            return Err("nested replay command or working directory changed".into());
        }
        state.nested[index].replay = false;
        return Ok(None);
    }
    let parent = state.nested[index].parent;
    let execution = (boundary.operation == "start").then(Execution::manual);
    let mut checkpoint = state.execution.committed.clone();
    let parent_checkpoint =
        recovery::find_mut(&mut checkpoint, parent).ok_or("stale parent invocation")?;
    parent_checkpoint.version = 2;
    parent_checkpoint.commands.clear();
    if let Some(execution) = &execution {
        parent_checkpoint.commands.push(Command {
            shell: boundary.shell,
            text: boundary.text,
            cwd: boundary.cwd,
            checkpoint: Box::new(execution.committed.clone()),
        });
    }
    checkpoint.version = 2;
    checkpoint.validate().map_err(str::to_owned)?;
    if let Err(error) = save(&entry.file, &checkpoint) {
        entry
            .stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        return Err(error);
    }
    state.install_checkpoint(checkpoint);
    state.pending_replay = None;
    state.nested.truncate(index + 1);
    state.nested[index].execution = execution;
    state.nested[index].claim = None;
    state.epoch = state
        .epoch
        .checked_add(1)
        .ok_or("execution epoch exhausted")?;
    Ok(None)
}

fn verify_nested_owner(state: &State, shell: process::Process) -> Result<(), String> {
    if !state.shell {
        return Err("launch owner is not a shell".into());
    }
    if state.command_phase != CommandPhase::Active {
        return Err("owner command boundary not active".into());
    }
    if !state.identity.is_some_and(process::current) {
        return Err("owner process identity changed".into());
    }
    verify_pane(state, shell)
}

fn verify_pane(state: &State, shell: process::Process) -> Result<(), String> {
    let root = state.identity.ok_or("pane process identity unavailable")?;
    let root_process = process::inspect(root.pid)?;
    if root_process.identity != root
        || root_process.session != shell.session
        || root_process.terminal != shell.terminal
    {
        return Err("shell belongs to another pane terminal or session".into());
    }
    Ok(())
}

fn persist_generation(entry: &Entry, state: &mut State, index: usize) -> Result<(), String> {
    if let Some(execution) = &state.nested[index].execution {
        let mut durable = state.execution.committed.clone();
        let invocation = execution.committed.invocation;
        let saved =
            recovery::find_mut(&mut durable, invocation).ok_or("stale nested invocation")?;
        if saved.generation != execution.committed.generation {
            *saved = execution.committed.clone();
            if let Err(error) = save(&entry.file, &durable) {
                entry
                    .stopped
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                return Err(error);
            }
            state.install_checkpoint(durable);
        }
    }
    Ok(())
}

fn register(
    state: &mut State,
    shell: process::Process,
    boundary: &Boundary,
) -> Result<usize, String> {
    let index = if let Some(index) = state
        .nested
        .iter()
        .position(|scope| scope.identity == shell.identity && scope.shell == boundary.shell)
    {
        index
    } else {
        if !matches!(boundary.operation.as_str(), "prompt" | "location")
            || state.nested.len() >= recovery::MAX_DEPTH
        {
            return Err("shell scope must begin at a prompt".into());
        }
        let replaced = state
            .nested
            .iter()
            .rev()
            .find(|scope| scope.identity == shell.identity);
        let parent = if let Some(scope) = replaced {
            scope
                .execution
                .as_ref()
                .ok_or("exec shell has no active command")?
                .committed
                .invocation
        } else if state.identity == Some(shell.identity) {
            state.execution.committed.invocation
        } else {
            parent_invocation(state, shell.parent)?
        };
        if state.nested.iter().any(|scope| scope.parent == parent) {
            return Err("competing nested shells require an explicit recovery policy".into());
        }
        let restoring = execution_mut(state, parent)?.restoring();
        if !std::path::Path::new(&boundary.shell).is_absolute() || boundary.shell.len() > 4096 {
            return Err("shell executable must be absolute".into());
        }
        let saved = recovery::find(&state.execution.committed, parent)
            .ok_or("parent invocation unavailable")?
            .commands
            .first()
            .cloned();
        let (execution, replay) = match saved {
            Some(command) if restoring && command.shell == boundary.shell => (
                Some(Execution::resurrect(*command.checkpoint).map_err(str::to_owned)?),
                true,
            ),
            Some(_) => return Err("recreated nested shell does not match recovery path".into()),
            None => (None, false),
        };
        state.nested.push(NestedShell {
            identity: shell.identity,
            parent,
            shell: boundary.shell.clone(),
            execution,
            replay,
            offered: false,
            claim: None,
        });
        state.nested.len() - 1
    };
    Ok(index)
}

fn parent_invocation(state: &State, parent_pid: u32) -> Result<Uuid, String> {
    if state
        .identity
        .is_some_and(|identity| identity.pid == parent_pid)
    {
        // An application owner and a nested shell cannot both own one command.
        if state.claim.is_some() {
            return Err("parent invocation already owned".into());
        }
        return Ok(state.execution.committed.invocation);
    }
    let scope = state
        .nested
        .iter()
        .find(|scope| scope.identity.pid == parent_pid)
        .ok_or("nested shell parent is not registered")?;
    if scope.claim.is_some() {
        return Err("parent invocation already owned".into());
    }
    scope
        .execution
        .as_ref()
        .map(|execution| execution.committed.invocation)
        .ok_or_else(|| "parent shell has no active command".into())
}

pub(super) fn target(state: &State, peer: u32) -> Result<(Uuid, Identity), String> {
    let process = process::inspect(peer)?;
    for scope in state.nested.iter().rev() {
        if process.parent == scope.identity.pid || process.identity == scope.identity {
            let execution = scope
                .execution
                .as_ref()
                .ok_or("nested shell has no active command")?;
            if scope.claim.is_some() || scope.replay || !execution.committed.commands.is_empty() {
                return Err("nested invocation unavailable or already owned".into());
            }
            return Ok((execution.committed.invocation, scope.identity));
        }
    }
    if state.claim.is_some() || !state.execution.committed.commands.is_empty() {
        return Err("root invocation unavailable or delegated to nested shell".into());
    }
    Ok((
        state.execution.committed.invocation,
        state.identity.ok_or("unbound")?,
    ))
}

pub(super) fn execution_mut(state: &mut State, invocation: Uuid) -> Result<&mut Execution, String> {
    if state.execution.committed.invocation == invocation {
        return Ok(&mut state.execution);
    }
    state
        .nested
        .iter_mut()
        .filter_map(|scope| scope.execution.as_mut())
        .find(|execution| execution.committed.invocation == invocation)
        .ok_or_else(|| "stale nested invocation".into())
}

pub(super) fn claim(state: &mut State, invocation: Uuid, peer: Identity) -> Result<(), String> {
    if state.execution.committed.invocation == invocation {
        if state.claim.replace(peer.pid).is_some() {
            return Err("invocation already owned".into());
        }
        return Ok(());
    }
    let scope = state
        .nested
        .iter_mut()
        .find(|scope| {
            scope
                .execution
                .as_ref()
                .is_some_and(|execution| execution.committed.invocation == invocation)
        })
        .ok_or("stale nested invocation")?;
    if scope.claim.replace(peer).is_some() {
        return Err("invocation already owned".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::Host;
    use std::process::{Child, Command as ProcessCommand};

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn child() -> ChildGuard {
        ChildGuard(ProcessCommand::new("sleep").arg("30").spawn().unwrap())
    }

    fn boundary(operation: &str, text: &str) -> Boundary {
        Boundary {
            protocol: PROTOCOL.into(),
            operation: operation.into(),
            shell: "/bin/test-shell".into(),
            shell_pid: 0,
            text: text.into(),
            cwd: "/workspace".into(),
        }
    }

    /// A shell's first callback can come before its parent hands it the
    /// terminal; it is waited for, and only while the command is current.
    #[test]
    fn callback_waits_for_its_shell_to_get_the_terminal() {
        let shell = process::Process {
            identity: process::own().unwrap(),
            parent: 10,
            group: 20,
            session: 10,
            terminal: 34818,
            foreground: 10,
        };
        let callback = process::Process { group: 30, ..shell };
        let far = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        let mut reads = 0;
        let handed = await_terminal(
            callback,
            shell,
            |_| {
                reads += 1;
                Ok(process::Process {
                    foreground: if reads == 3 { 20 } else { 10 },
                    ..callback
                })
            },
            |pid| pid == 20,
            far,
            &|| true,
        );
        assert_eq!(handed, Ok(true));
        assert_eq!(reads, 3);

        let checks = std::cell::Cell::new(0);
        let ended = await_terminal(callback, shell, |_| Ok(callback), |_| false, far, &|| {
            checks.set(checks.get() + 1);
            checks.get() < 3
        });
        assert_eq!(ended, Ok(false));
        assert_eq!(checks.get(), 3);

        // A process that never gets the terminal is refused at the deadline.
        let late = await_terminal(
            callback,
            shell,
            |_| Ok(callback),
            |_| false,
            std::time::Instant::now(),
            &|| true,
        );
        assert_eq!(late, Ok(false));

        // A different process under the same PID is not the callback, even
        // with the terminal.
        let mut child = child();
        let other = process::inspect(child.0.id()).unwrap().identity;
        child.0.kill().unwrap();
        let replaced = await_terminal(
            callback,
            shell,
            |_| {
                Ok(process::Process {
                    identity: other,
                    foreground: callback.group,
                    ..callback
                })
            },
            |pid| pid == 30,
            far,
            &|| true,
        );
        assert_eq!(replaced, Ok(false));
        // One that is gone is an error, never an answer.
        let gone = await_terminal(
            callback,
            shell,
            |_| Err("gone".into()),
            |_| false,
            far,
            &|| true,
        );
        assert_eq!(gone, Err("gone".to_owned()));

        // Another terminal is refused at once.
        let elsewhere = process::Process {
            terminal: 1,
            ..callback
        };
        let refused = await_terminal(
            elsewhere,
            shell,
            |_| unreachable!("no wait"),
            |_| true,
            far,
            &|| true,
        );
        assert_eq!(refused, Ok(false));
    }

    /// The pane's shell is waited for at its prompt too, where no command is
    /// active; a shell below it only while the command it belongs to runs.
    #[test]
    fn the_panes_shell_is_awaited_at_its_prompt_and_a_nested_one_during_its_command() {
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let host = Host::new(directory.path().to_owned()).unwrap();
        let key = Uuid::new_v4().to_string();
        let endpoint = host.prepare(&key, false, true, false).unwrap();
        host.bind(&key, &endpoint, std::process::id()).unwrap();
        let entry = host.entry(&key, &endpoint).unwrap();
        let root = process::own().unwrap();
        let child = child();
        let nested = process::inspect(child.0.id()).unwrap().identity;
        let epoch = || entry.state.lock().unwrap().epoch;

        host.boundary(&key, &endpoint, true).unwrap();
        assert!(awaits_terminal(&entry, root, epoch()));
        assert!(!awaits_terminal(&entry, nested, epoch()));

        host.boundary(&key, &endpoint, false).unwrap();
        let first = epoch();
        assert!(awaits_terminal(&entry, root, first));
        assert!(awaits_terminal(&entry, nested, first));

        // The next command is another one, whoever asks.
        host.boundary(&key, &endpoint, true).unwrap();
        host.boundary(&key, &endpoint, false).unwrap();
        assert_ne!(epoch(), first);
        assert!(awaits_terminal(&entry, root, first));
        assert!(!awaits_terminal(&entry, nested, first));

        entry
            .stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!awaits_terminal(&entry, root, epoch()));
        assert!(!awaits_terminal(&entry, nested, epoch()));
    }

    #[test]
    fn root_executable_alias_is_acknowledged_without_activating_command() {
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let host = Host::new(directory.path().to_owned()).unwrap();
        let key = Uuid::new_v4().to_string();
        let endpoint = host.prepare(&key, false, true, false).unwrap();
        host.bind(&key, &endpoint, std::process::id()).unwrap();
        let entry = host.entry(&key, &endpoint).unwrap();
        let alias = directory.path().join("shell-alias");
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &alias).unwrap();
        let mut request = boundary("location", "");
        request.shell = alias.to_string_lossy().into_owned();
        let shell = process::inspect(std::process::id()).unwrap();
        advance(&entry, shell, request).unwrap();
        assert!(entry.state.lock().unwrap().command_phase == CommandPhase::AwaitingBoundary);
        assert!(entry.state.lock().unwrap().nested.is_empty());
    }

    #[test]
    fn only_a_shell_with_a_terminal_and_session_of_its_own_runs_elsewhere() {
        let mut owner = process::inspect(std::process::id()).unwrap();
        (owner.session, owner.terminal) = (10, 20);
        for (session, terminal, elsewhere) in [
            (11, 21, true),
            (10, 20, false),
            (11, 20, false),
            (10, 21, false),
            (11, 0, false),
            (11, -1, false),
        ] {
            let mut shell = owner;
            (shell.session, shell.terminal) = (session, terminal);
            assert_eq!(
                in_other_terminal(shell, owner),
                elsewhere,
                "session {session}, terminal {terminal}"
            );
        }
    }

    #[test]
    fn readiness_never_bypasses_executable_terminal_or_shutdown_checks() {
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let host = Host::new(directory.path().to_owned()).unwrap();
        let key = Uuid::new_v4().to_string();
        let endpoint = host.prepare(&key, false, true, false).unwrap();
        host.bind(&key, &endpoint, std::process::id()).unwrap();
        host.boundary(&key, &endpoint, true).unwrap();
        host.boundary(&key, &endpoint, false).unwrap();
        let entry = host.entry(&key, &endpoint).unwrap();
        let child = child();
        let mut shell = process::inspect(child.0.id()).unwrap();
        let mut request = boundary("location", "");
        request.shell_pid = child.0.id();
        request.shell = "/bin/sh".into();
        assert_eq!(
            handle_ready(&entry, child.0.id(), shell.identity, request).unwrap_err(),
            "shell executable identity mismatch"
        );
        let owner = process::inspect(std::process::id()).unwrap();
        shell.session = owner.session + 1;
        assert_eq!(
            advance(&entry, shell, boundary("prompt", "")).unwrap_err(),
            "shell belongs to another pane terminal or session"
        );
        shell.session = owner.session;
        shell.terminal = owner.terminal + 1;
        assert_eq!(
            advance(&entry, shell, boundary("prompt", "")).unwrap_err(),
            "shell belongs to another pane terminal or session"
        );
        host.close(&key, &endpoint).unwrap();
        assert_eq!(
            advance(&entry, owner, boundary("prompt", "")).unwrap_err(),
            "shell execution stopped"
        );
        assert!(entry.state.lock().unwrap().nested.is_empty());
    }

    #[test]
    fn successive_nested_commands_are_distinct_and_old_claims_are_fenced() {
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let host = Host::new(directory.path().to_owned()).unwrap();
        let key = Uuid::new_v4().to_string();
        let endpoint = host.prepare(&key, false, true, false).unwrap();
        host.bind(&key, &endpoint, std::process::id()).unwrap();
        host.boundary(&key, &endpoint, true).unwrap();
        host.boundary(&key, &endpoint, false).unwrap();
        let entry = host.entry(&key, &endpoint).unwrap();
        let child = child();
        let shell = process::inspect(child.0.id()).unwrap();
        advance(&entry, shell, boundary("location", "")).unwrap();
        advance(&entry, shell, boundary("prompt", "")).unwrap();
        advance(&entry, shell, boundary("start", "first")).unwrap();
        let first = entry.state.lock().unwrap().nested[0]
            .execution
            .as_ref()
            .unwrap()
            .committed
            .invocation;
        {
            let mut state = entry.state.lock().unwrap();
            let execution = execution_mut(&mut state, first).unwrap();
            let registration = execution.register(Uuid::new_v4()).unwrap();
            let checkpoint = execution
                .update(registration, 1, Some("{}".into()))
                .unwrap();
            let mut durable = state.execution.committed.clone();
            *recovery::find_mut(&mut durable, first).unwrap() = checkpoint;
            state.install_checkpoint(durable);
        }
        advance(&entry, shell, boundary("prompt", "")).unwrap();
        advance(&entry, shell, boundary("start", "second")).unwrap();
        let mut state = entry.state.lock().unwrap();
        let second = state.nested[0]
            .execution
            .as_ref()
            .unwrap()
            .committed
            .invocation;
        assert_ne!(first, second);
        assert!(execution_mut(&mut state, first).is_err());
        assert!(
            execution_mut(&mut state, second)
                .unwrap()
                .committed
                .descriptor
                .is_none()
        );
        let durable = super::super::load_checkpoint(&entry.file).unwrap().unwrap();
        assert_eq!(durable.commands[0].text, "second");
        assert!(durable.commands[0].checkpoint.descriptor.is_none());
    }

    /// A refused callback leaves no trace: the shell registers at its next
    /// prompt, and a recreated one is offered its command then.
    #[test]
    fn a_shell_refused_without_the_terminal_registers_at_its_next_prompt() {
        use std::os::unix::process::CommandExt as _;
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let host = Host::new(directory.path().to_owned()).unwrap();
        let key = Uuid::new_v4().to_string();
        // A group of its own never has the terminal, whatever runs the tests.
        let child = ChildGuard(
            ProcessCommand::new("sleep")
                .arg("60")
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let shell = process::inspect(child.0.id()).unwrap();
        let executable = process::executable(child.0.id()).unwrap();
        for restoring in [false, true] {
            let endpoint = host.prepare(&key, restoring, true, restoring).unwrap();
            host.bind(&key, &endpoint, std::process::id()).unwrap();
            host.boundary(&key, &endpoint, true).unwrap();
            host.boundary(&key, &endpoint, false).unwrap();
            let entry = host.entry(&key, &endpoint).unwrap();
            let mut request = boundary("prompt", "");
            request.shell_pid = child.0.id();
            request.shell = executable.to_string_lossy().into_owned();
            assert_eq!(
                handle_ready(&entry, child.0.id(), shell.identity, request).unwrap_err(),
                "callback does not belong to shell terminal"
            );
            assert!(entry.state.lock().unwrap().nested.is_empty());
            // The command typed at that prompt has no scope, but breaks nothing.
            assert_eq!(
                advance(&entry, shell, boundary("start", "missed")).unwrap_err(),
                "shell scope must begin at a prompt"
            );

            advance(&entry, shell, boundary("location", "")).unwrap();
            advance(&entry, shell, boundary("prompt", "")).unwrap();
            assert_eq!(
                host.take_replay(&key, &endpoint).unwrap().as_deref(),
                restoring.then_some("application")
            );
            advance(&entry, shell, boundary("start", "application")).unwrap();
            assert_eq!(
                entry.state.lock().unwrap().execution.committed.commands[0].text,
                "application"
            );
        }
    }

    #[test]
    fn nested_replay_is_once_only_and_retains_descriptor_until_application_update() {
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let host = Host::new(directory.path().to_owned()).unwrap();
        let key = Uuid::new_v4().to_string();
        let endpoint = host.prepare(&key, false, true, false).unwrap();
        host.bind(&key, &endpoint, std::process::id()).unwrap();
        host.boundary(&key, &endpoint, true).unwrap();
        host.boundary(&key, &endpoint, false).unwrap();
        let entry = host.entry(&key, &endpoint).unwrap();
        let child = child();
        let shell = process::inspect(child.0.id()).unwrap();
        advance(&entry, shell, boundary("prompt", "")).unwrap();
        advance(&entry, shell, boundary("start", "application")).unwrap();
        {
            let mut state = entry.state.lock().unwrap();
            state.execution.committed.commands[0].checkpoint.descriptor = Some("{}".into());
            save(&entry.file, &state.execution.committed).unwrap();
        }
        let endpoint = host.prepare(&key, true, true, true).unwrap();
        host.bind(&key, &endpoint, std::process::id()).unwrap();
        host.boundary(&key, &endpoint, true).unwrap();
        host.boundary(&key, &endpoint, false).unwrap();
        let entry = host.entry(&key, &endpoint).unwrap();
        assert_eq!(
            advance(&entry, shell, boundary("location", ""))
                .unwrap()
                .as_deref(),
            Some("/workspace")
        );
        advance(&entry, shell, boundary("prompt", "")).unwrap();
        assert_eq!(
            host.take_replay(&key, &endpoint).unwrap().as_deref(),
            Some("application")
        );
        assert!(host.take_replay(&key, &endpoint).unwrap().is_none());
        assert!(advance(&entry, shell, boundary("prompt", "")).is_err());
        assert!(advance(&entry, shell, boundary("start", "other")).is_err());
        advance(&entry, shell, boundary("start", "application")).unwrap();
        let state = entry.state.lock().unwrap();
        let saved = &state.execution.committed.commands[0].checkpoint;
        assert_eq!(saved.generation, 2);
        assert_eq!(saved.descriptor.as_deref(), Some("{}"));
    }
}
