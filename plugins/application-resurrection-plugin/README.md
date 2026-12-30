# Application resurrection adapter

Default-bundled, independently disableable host adapter for the experimental
`application-resurrection/1` protocol. Applications exchange opaque session
references through a private per-launch Unix socket; BMUX does not interpret
application session IDs or execute commands from descriptors.

## Current implementation

- BPDL launch services prepare a socket, bind the spawned PID, process shell
  boundaries, and close the endpoint when the pane process exits.
- macOS native process metadata and Linux `/proc` authenticate process birth,
  session, terminal and foreground ownership in addition to socket peer PID/UID.
  Explicit launches require the bound process incarnation. Shell launches use the
  current registered shell invocation, including integrated nested shells and
  same-process `exec` replacement; endpoint inheritance alone grants nothing.
- Checkpoints are atomically replaced, file-synced and directory-synced before
  acknowledgement. Corrupt and unsupported checkpoints fail explicitly.
- A restoration offer survives the initial shell prompt and replay command marker.
  Subsequent prompt/command markers clear it and invalidate prior registrations. A
  prompt repeated before any command starts ends nothing (Nushell re-runs its
  prompt hooks when a terminal answers its cursor-position query late).
- Disabling the plugin leaves ordinary launch and command replay available.
- Shell integration supports Bash, Zsh, Fish and Nushell. Nested Nushell and Fish
  discover per-launch vendor autoload hooks. Nested Bash and Zsh use the startup
  integration below. Explicit program launches do not need shell integration.
- Checkpoint v2 stores a bounded nested command path with distinct invocation IDs,
  shell executables, commands, working directories and application checkpoints.
  Existing v1 checkpoints remain readable. Old hosts reject v2 rather than
  silently lose a nested recovery path. Shell memory and arbitrary wrapper state
  are not reconstructed.

## Recovery and validation

Pane snapshots retain an opaque invocation identity. Before final snapshot
collection, the snapshot orchestrator quiesces every participant through the
generic
`StatefulPlugin::prepare_final_snapshot` hook. The pane-runtime participant
drains
application checkpoint writers while holding the shell-metadata lock and freezes
its recovery metadata; late prompts, command markers, process exit, and process
inspection cannot change the captured invocation. Normal saves do not freeze
live
state. A quiescence failure preserves the previous snapshot.

The v2 launch contract rejects
missing or mismatched referenced checkpoints rather than adopting another
command's
state. Shell metadata and identity transitions share a lock during snapshot
capture.
A server killed between saving a record and saving its pane leaves two that do
not match. The launch contract refuses such a record. The pane runtime then
starts the pane as an ordinary shell in its last directory, runs nothing and says
in one line what was not run again: whether that had ended is not known. A pane
that ran a program of its own gets the user's default shell. The record is copied
to `set-aside/` first (`resurrection-recovery-v1`; the newest 32 are kept, one
for each pane). Everything else that is wrong with a record (missing, damaged,
unsupported, unreadable) remains an explicit error in the pane, and the record is
not overwritten. Old snapshots without a checkpoint launch normally.

Shell markers carry fresh per-launch tokens from private integration
directories.
This prevents ordinary output and stale recordings from impersonating shell
hooks;
same-user code able to read those files remains within the local trust boundary.
Peer UID/PID and foreground child ownership are checked separately.

`application_resurrection_integration` exercises real daemon restart for direct
launch and Bash replay, including a subsequent manual launch receiving no offer.
`bcode_resurrection_integration` runs the actual Bcode TUI with isolated state
and
no model requests. Its second launch omits the session argument and verifies
that
Bcode publishes the recovered session in the replacement generation. Run
explicitly:

```sh
BCODE_RESURRECTION_TEST_BINARY=/absolute/path/to/bcode \
  nix develop --command cargo test -p bmux_cli \
  --test bcode_resurrection_integration -- --ignored
```

The cross-repository test is ignored in the default suite because it requires a
separately built Bcode binary. Nested/non-exec wrappers and remote applications
are
not automatically adopted unless their shell boundaries are integrated. Non-exec
wrappers and ambiguous pipelines require an explicit recovery policy; they are
not inferred from process command lines. This experimental protocol is not an
established
cross-terminal standard.

Discovery is not authorization. No private credentials are persisted. Normal
application selection/opening remains the application's responsibility. Host
transport disconnect is not treated as process exit, and failed descriptor
persistence stops that endpoint rather than acknowledging uncertain state.

## Nested-shell startup integration

The ordinary BMUX executable handles lifecycle callbacks; no additional callback
binary or daemon is installed. Hooks are inactive outside a BMUX application
host. Nushell and Fish use a private vendor directory inherited through
`XDG_DATA_DIRS` (unless a child deliberately replaces that environment).

Bash does not have an inherited vendor autoload facility. To support ordinary
nested `bash` launches, add this to the end of `.bashrc`:

```bash
if [[ -x ${BMUX_SHELL_CALLBACK:-} && -n ${BMUX_ROOT_SHELL_PID:-} && $BMUX_ROOT_SHELL_PID != $$ ]]; then
  eval "$("$BMUX_SHELL_CALLBACK" __shell-integration bash 2>/dev/null)"
fi
```

For nested Zsh, add to `.zshrc`:

```zsh
if [[ -x ${BMUX_SHELL_CALLBACK:-} ]]; then
  eval "$("$BMUX_SHELL_CALLBACK" __shell-integration zsh 2>/dev/null)"
fi
```

`-x` matters: the callback is a copy of the server's executable, which bmux removes some
time after the server has ended (see "Shell callback images" in
`plugins/pane-runtime-plugin/README.md`). A tmux server or an editor started from a pane may
still start shells then. They run without the hooks and print nothing. `2>/dev/null`
matters when the copy is still there but cannot start, because the libraries it needs were
removed (by `nix-collect-garbage`, for example); it has no other errors to show here.

BMUX does not edit user startup files. Its generated Zsh startup directory also
handles nested Zsh when that directory is inherited. Shells started without user
configuration cannot claim integrated command recovery.

Nested shells register over the same per-pane socket. The host verifies callback
ancestry and process birth, assigns a separate invocation to each command, and
persists it before acknowledging the boundary. A restored shell receives its
saved cwd, then signals readiness. The pane owner retrieves the pending command
through its typed lifecycle service: terminal output contains no executable
recovery command. Competing shell branches and application owners fail closed.
Only command replay is promised, not shell variables, functions or arbitrary
side-effect-free reconstruction. Existing shell replay policy still applies.

## Socket handshake failures

A successful `application-resurrection/1` hello receives the existing
`{"protocol":"application-resurrection/1","restore":null}` response (or a
restore
reference). A rejected hello receives a bounded response such as
`{"protocol":"application-resurrection/1","error":{"code":"ownership_rejected"}}`
before the connection closes. Success and rejection are mutually exclusive.
Rejections never contain descriptors, private paths, or raw operating-system
errors.

Codes are `invalid_handshake` (framing/protocol/peer identity),
`ownership_verification_unavailable` (process inspection failed),
`ownership_rejected` (the peer is not the current execution owner), and
`launch_unavailable` (launch or registration state is unavailable).
Clients must fail closed for rejections and unknown codes; older clients fail
their
welcome decoding, and newer clients still recognize EOF from older hosts.

Foreground inspection uses bounded native process reads rather than spawning
`ps`. A newly spawned application is given its shell's job-control handoff
however late it comes; the wait ends when the application gets the terminal,
exits, or its shell reaches another command boundary (a background job returns
its shell to the prompt). Inspection failure never grants ownership.

Handshakes and shell callbacks wait for metadata that arrives on other paths
(pane output hooks, other callbacks) on those events too, never on elapsed
time. A five-minute hang guard bounds only waits something else has broken.
Rejections are logged with their reason.
