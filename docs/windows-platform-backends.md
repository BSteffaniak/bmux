# Windows platform backends

## Scope and ownership

This change introduces native backend boundaries, not a complete rewrite of the
core architecture. Execution policy remains in the pane-runtime plugin;
recording
owns its interactive frontend and storage. Shared code consumes backend-neutral
operations, while OS handles, signals, ACLs, environment encoding, and
durability
mechanisms live in platform modules. No new domain convenience methods belong in
`HostRuntimeApi` or the generic plugin host.

## Pane execution

The server spawns each pane's program directly on its ConPTY. There is no
helper process. `runtime/session_control.rs` is the platform-neutral owner;
`session_control/windows.rs` is the Windows backend:

- `prepare` creates an unnamed, non-inheritable Job Object with
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and no breakaway limits.
- `bmux_pty::PtySlave::spawn_in_job` creates the program with both
  `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` and `PROC_THREAD_ATTRIBUTE_JOB_LIST`, so
  it is in the job from its first instruction and nothing it starts can escape.
  Exact environments (`SpawnCommand::exact_environment`) are validated and
  ordinal-sorted; `cmd /C` scripts are passed verbatim with `/S`.
- A forced stop is `TerminateJobObject` followed by a bounded wait until the
  job's active-process count is zero; processes that remain are a cleanup
  error. Cooperative stop is unsupported and escalates to a forced stop.
- The server holds the job handle for the pane's lifetime. If the server dies,
  even when killed outright, the kernel closes the handle and kill-on-close ends
  every process in the job. No crash records are needed on Windows.
- With `sweep_on_exit = false`, jobs left when the shell exits stay in the job,
  kill-on-close still set, while they hold the console: a server crash ends
  them, as the recovery sweep does on Unix. Kill-on-close is cleared only when
  the pane releases them, so releasing the handle leaves them running.

The early ConPTY cursor reply (`native_process/conpty_startup.rs`) is unchanged.
The console host is not in the job; the retired console is closed explicitly.

## Environment and interactive frontend

`runtime/environment.rs` keeps common entry-count/byte budgets and duplicate-key
validation. Native codecs are selected as whole modules:

- Unix uses `unix-bytes`; absent encoding is accepted as that legacy format.
- Windows requires `windows-utf16le`, preserves native UTF-16 code units, and uses
  Windows case-insensitive key identity (including native drive-directory keys).

The `windows-utf16le` / `unix-bytes` encoding tag identifies the native
representation. Incompatible,
malformed, duplicate, or oversized input is rejected rather than lossily
decoded.

Recording's shared `interactive_command.rs` and `interactive_terminal.rs` use
`platform.rs`. Unix signal registrations and Windows console stop streams belong
to the native frontend backends; environment collection and executable checks
also remain there. Storage uses platform-specific private creation, locking,
flushing, and namespace publication. See
`plugins/recording-plugin/NATIVE_STORAGE.md` for that contract. A frontend stop
retains the execution instead of being interpreted as successful cleanup.

## Browser hosting and compiler stack

`packages/web-host` shares the real bounded HTTP/authentication, publication,
viewport, and shutdown implementation across Unix and Windows. Asset/cache
access is isolated under `src/platform/`:

- Unix keeps handle-relative `openat`/`O_NOFOLLOW`, `flock`, private modes, and
  directory synchronization.
- Windows retains local-drive ancestor handles, performs relative NT opens, and
  rejects reparse points (including junctions), alternate-stream components, and
  unsupported UNC/device paths. Cache state uses current-user private DACLs and
  a kernel file lock. Files are flushed; publication uses a write-through,
  non-replacing move. Corrupt or preexisting conflicting cache state is an error,
  not permission to overwrite it or pretend the installation is empty.

Windows supports verified release bundles, verified offline caches, and explicit
asset directories. **Native Windows source-first-use asset generation is not
implemented**: it needs a pinned native setup driver. The existing source driver
uses Unix Nix/Bash. The Windows backend returns a precise unsupported error
instead of executing an ambient unpinned compiler. This does not disable web
hosting or the plugin.

Mermaid AOT compilation uses a joined native worker with an explicit 16 MiB
compiler stack; this is separate from guest execution stack limits. Destination
configuration, fuel variants, AOT/JIT identity checks, and compiler failure
propagation remain intact. No global compiler environment/stack override is
used.

## Local IPC (named pipes)

`packages/ipc/src/transport/windows.rs` keeps the server's named pipe private
to the current user:

- Every pipe instance, the first and each successor, is created with a
  protected DACL whose owner and only grantee is the current user's SID
  (`O:<sid>D:P(A;;GA;;;<sid>)`). Other accounts can neither connect nor create
  instances under the name. Remote (SMB) clients are rejected.
- The pipe name (`\\.\pipe\bmux-<user>-<runtime hash>`) is predictable, so
  a client checks the opened pipe's owner SID before speaking. Only the account
  that created a pipe (or an administrator) can own it, so a pipe another user
  created first under the name is refused with `PermissionDenied`.
- `first_pipe_instance` still makes a second server on the same name fail
  instead of sharing it.

## Server daemon

`bmux server start --daemon` starts the server with `CreateProcessW` directly
(`runtime/bootstrap/daemon_windows.rs`), not `std::process::Command`:

- `DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB`: no console, and outside the
  caller's job (an SSH session's, for example).
- `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` limits inheritance to the daemon's own
  NUL stdin/stdout and startup-log stderr. A Windows child otherwise inherits
  every inheritable handle of its parent, and `std` always enables
  inheritance: the daemon then held the caller's stdout/stderr pipes for its
  whole life, so an SSH command or a script capturing `server start --daemon`
  never saw end of file and hung until the server stopped. The caller cannot
  clear those handles itself, because its shell keeps more inheritable copies
  than its standard handles.

## Default shell

Without `general.default_shell`, panes run `SHELL` when it names a native
program, then `pwsh.exe`, then `powershell.exe` (each only from an absolute
`PATH` entry), then `COMSPEC`, then `cmd.exe`. A POSIX `SHELL` exported by Git
Bash or MSYS (`/usr/bin/bash`) is ignored.

## What a pane runs, and where

A Windows console has no foreground process group, so what a pane runs is what
its shell reports through bmux's shell integration (Bash, Zsh, Fish, Nushell):
the command line of each command, from its start to the next prompt. A program a
pane was launched with is known without a shell. With that, agents are found in
such panes as they are on Unix, by the first word of the command line.

The shells of MSYS2, Git for Windows and Cygwin have paths of their own (`/tmp`,
`/c/Users`). Their integration reports each directory as `cygpath -ml` gives it
(`C:/Users`), so that bmux can run git there and start other panes there.

## Known gaps

- Cluster snapshot staging verifies ownership with Unix uids and modes; on
  Windows it is refused, so starting a cluster consensus runtime fails. Its
  tests are Unix-only until staging has an owner-SID check.
- `bmux drive` does not detect a dead session process on Windows
  (`process_alive` is always false), so a session whose server died must be
  removed by hand from the drive home.
- Shells without bmux's integration (PowerShell, `cmd`, a Bash started as `sh`)
  do not report their commands and directories, and the processes of a pane are
  not inspected instead: what such a pane runs is unknown.
- The shells of Git for Windows lose about one in five of the first keys typed after
  their console's size changed, also two seconds after it and without bmux between
  (tried with Bash 5.3 on Windows Server 2025; `cmd` loses none).
- Windows' own console drops the images a program prints (sixel was tried on
  Windows Server 2025, build 26100), so panes show none.
- Cooperative stop and signals, application resurrection and the bare terminal
  mode are not implemented on Windows.

## Mechanical guard and review scope

Run:

```sh
python3 scripts/check-platform-boundaries.py
python3 scripts/test-platform-boundaries.py
```

The guard scans the named shared session-control, environment, and interactive
frontend files on every host. It rejects raw OS namespaces/crates/handles,
native signal calls, ABI declarations, and platform cfg on implementations.
Whole out-of-line module selectors and explicit positive `cfg(test)` items are
allowed. Comments/literals are masked. Missing files fail closed. It is a
focused
lexical regression guard, not a Rust parser, authorization audit, dependency
graph
proof, or behavioral test; OS backend safety still requires native tests/review.

For this working diff, the required core-layer review found changes only in
`packages/ipc/src/transport.rs` and its new `transport/{unix,windows}.rs`
modules
among the enumerated core layers. These introduce generic endpoint connection
and
named-pipe instance ownership behavior, not tabs, sessions, contexts,
clients, panes, or permissions domain orchestration. The reviewed diff does not
change `HostRuntimeApi`. This statement is diff-scoped, not certification that
all preexisting core code is domain-free. Recheck added lines if scope changes.

## Validation status

Checked natively on Windows 10 (19045) and Windows 11 (26300), x86_64, with the
flake's Rust version installed through rustup:

- `cargo clippy --all-targets -- -D warnings` passes for the whole workspace.
- `bmux_ipc` tests (including the named-pipe DACL and owner checks), the
  `bmux_cli` bootstrap tests (daemon handle inheritance and startup
  observation) and the `xtask` tests (including Windows activation) pass.
- A release build starts a daemon over SSH and returns, attaches, renders,
  runs a ConPTY shell and splits panes (`bmux drive`).
- Remote pairing works in both directions between Linux and Windows hosts:
  pairing phrases match, the device saves the host, `--target HOST` commands
  and `remote doctor` succeed, and a Windows device attaches to a Linux host.
- `install.ps1` installs and activates a release zip, refuses a reinstalled
  version and refuses a tampered archive before opening it.

Most `bmux_cli` integration tests remain Unix-only (`#![cfg(unix)]`), so Windows
behavior beyond the checks above is not covered by automated tests yet.
