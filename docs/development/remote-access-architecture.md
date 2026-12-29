# Remote access architecture

The end state for reaching a bmux host from another computer over the internet:
pair once,
then `bmux connect desktop` gives the same attach as running `bmux` on the
desktop (every
session, tab, pane, the sidebar, mouse, images, scrollback). No account, no port
forwarding, and no server on the connecting machine. This document is both the
plan and
the record of why. It replaces the current paired-terminal design rather than
extending
it.

Status: **planned**. Nothing here is implemented yet unless the phase table says
so.

## Decisions

- **Clean break.** Existing pairings, the invitation store, legacy identity imports and
  preference migrations are dropped. Users re-pair once; no migration code is written.
- **One host key per machine** (per user state directory), not per runtime path. A paired
  device reaches every runtime on that machine; the runtime is selected in `Hello`.
- **Roles.** The first version has two roles, chosen when approving a device: `full`
  (acts as the host user) and `view-only`. Session-scoped grants come later, and they
  require filtering events per connection (see Authorization).
- **No SSH transport for now.** `ssh://` connecting is out of scope. It can be added later
  as another connector (see Client).
- **Hosting policy is unchanged.** Hosting is off by default; `bmux remote enable`
  persists an opt-in; an explicit `allow_full_runtime_ingress = false` is a hard
  prohibition.

## Why: the current state

Measured or read on `a6adfab0`:

- **Remote access stops after about 60 seconds.** Admission leases expire 60 s after they
  are issued (`plugins/connections-plugin/src/admission.rs:116`) and nothing renews them.
  The server checks every 250 ms and treats the expiry as a revocation. A paired terminal
  that sits idle for 75 s then fails with `trusted caller provenance invalid or revoked`.
  This was reproduced with an isolated host and client; the existing smoke test passes
  only because it finishes within a minute.
- **Remote attach is a separate product.** `bmux connect host` starts a new `/bin/sh` at
  80×24 (`terminal_attach.rs:562`), not the host's sessions. It polls the whole screen as
  JSON every 100 ms and sends each read as a reset frame. Every keystroke is a request
  that waits for its reply, and mouse input and layout actions are refused.
- **Admitted streams cannot attach.** The server accepts only `InvokeService*` on them
  (`packages/server/src/lib.rs:3345`), so they get no event push and no attach, tabs or
  sessions routes. Plugins also approve their own admitted routes at bootstrap
  (`packages/cli/src/runtime/bootstrap.rs:669-723`).
- **Two authentication layers.** Iroh's QUIC handshake already authenticates both
  computers' keys. On top of it run a separate device key, a signed challenge, a
  single-use ticket and a lease. The listener then copies bytes into the host's Unix
  socket and replays the ticket to the server (`listener.rs:344-367`). Each validation
  spawns an OS thread and builds a tokio runtime (`server/src/lib.rs:379-428`). If
  validation capacity runs out, healthy streams are torn down as if revoked.
- **Overlapping, dead and broken paths.**
  - Two enrollment mechanisms: invitation redeem, plus a file workflow whose `Offer` no
    command consumes.
  - `hosted/` (about 2.2k lines): an account control plane whose `setup` launches a
    refused command and then times out.
  - Refused TLS, SSH and legacy Iroh gateways whose code remains after the refusal.
  - A duplicate CLI remote stack (`packages/cli/src/runtime/remote_cli.rs`, 2.8k lines).
  - `iroh://` parsed in three places.
  - `access` and `trust` commands that feed only refused gateways.
- **Cross-host cluster attach cannot work.** The CLI's attach endpoint connector rejects
  `device://` targets, dials `iroh://` with the refused ALPN, and needs event push, which
  admitted streams forbid.
- **Smaller defects:**
  - Invitations are never pruned; at 4096 of them, pairing fails permanently.
  - A new Iroh endpoint is bound for every dial.
  - Pairing status is polled every second on both sides.
  - Values are hard-coded: the `"writer"` grant, the `"default"` profile (about 20
    sites), and 80×24 layouts in the cluster client.
  - The pairing smoke script creates its runtime directory 0755, which local-IPC
    hardening now refuses. It is not run in CI.
  - `cargo-deny` 0.18.2 cannot parse the current advisory database, so advisories are
    not checked.

## Principle

**A paired device is a principal, and remote attach is local attach over another
stream.** Local and remote use the same attach code. Only three things are
remote-specific,
each owned by one component:

1. how the stream is established: the connections plugin;
2. who the principal is: the stream's provenance binding;
3. what that principal may do: the permissions plugin, through per-route access classes.

Core stays domain-agnostic. It gains generic primitives (stream ingress with a
provenance
binding, route access classes, a transport connector registry), and none of them
knows
about pairing, devices or Iroh.

## Target architecture

```text
 connecting machine (no server)                     host machine
 ┌──────────────────────────────┐                   ┌─────────────────────────────────────┐
 │ bmux connect desktop         │                   │ connections plugin                  │
 │  └ transport connector ──────┼── QUIC (Iroh) ───▶│  listener: ALPN bmux/session/2      │
 │     (connections frontend)   │  direct or relay  │   delegating key ∈ active devices?  │
 │     one endpoint/process     │                   │   └ hand stream + binding to server │
 │     one connection/host      │                   │ server: handle_connection(stream,   │
 │  └ normal attach loop        │◀─ frames pushed ──│          provenance = subject)       │
 │     (same as local)          │── input one-way ─▶│  route class check → permissions    │
 └──────────────────────────────┘                   └─────────────────────────────────────┘
```

### 1. Identity

- **Host key.** One Iroh secret key per machine, under the user state directory
  (`state_dir/connections/host.key`). It does not depend on the runtime path, so moving or
  renaming a runtime directory keeps the pairing.
- **Device key.** One per client profile (`state_dir/connections/devices/<profile>.key`).
  It is not a process's Iroh endpoint key: each connecting process generates an endpoint
  key of its own, because a relay serves one connection per endpoint id, and two
  processes of one device sharing it (two attaches, to one host or two) would keep
  displacing each other there. On `bmux/session/2` the QUIC/TLS handshake proves the host
  key (the client dials by endpoint id) and the process's endpoint key; the device then
  sends a delegation on the connection's first stream, its device key's signature over
  the host key and that endpoint key (domain-separated), and the host admits the
  connection as that device. Pairing (`bmux/pair/1`) and hosts without `bmux/session/2`
  see the device key as the endpoint key, on a second endpoint bound only for them. A
  host that refuses `bmux/session/2` is dialed on `bmux/session/1` for five minutes,
  then `bmux/session/2` is tried again, so a forged refusal costs minutes, not the
  process.
  There is no challenge, ticket or lease: the signature is bound to an endpoint key whose
  secret never leaves the process.
- **Principal.** Each approved device maps to a stable principal UUID on the host, issued
  at approval. The permissions plugin holds its role. Device names are untrusted labels.
- **Key purposes stay separate.** A cluster node key is never a device key (the existing
  cluster decision stands).

### 2. Trust stores

- **Host trust store** (connections plugin): device key → {principal, name, state
  (`pending`/`active`/`revoked`), revision, approved_at, last_seen}.
  - It is held in memory as the authority, with crash-safe write-through to redb
    (already a workspace dependency).
  - The connection path never takes a file lock or parses a file.
  - A change publishes an event that the connection registry acts on (see Transport).
- **Grants** (permissions plugin): principal → role. Grants and devices are owned by
  different plugins, so approval is a recoverable transition:
  1. the device is written `pending`;
  2. the grant is committed;
  3. the device is written `active`.

  On startup, a `pending` device left by an interrupted approval is completed if its grant
  exists and removed otherwise. A device is never usable without its grant.
- **Client known-hosts store** (connections plugin, client side): alias → {pinned host
  key, address and relay hints, principal, last path, last runtime}.
  - Owner-only files with atomic replace, as today, but no legacy scans.
  - A changed host key is a hard error with an actionable message, never a silent
    re-pair.
- **Secrets never appear** in listings, diagnostics, logs or resume state.

### 3. Transport (connections plugin)

- **Connection manager.** There is one Iroh endpoint per process (its own key, see the
  device key above), and one QUIC connection per host, shared by every user in the process: the attach client, extra clients, and
  cluster RPC.
- **Separate streams per job.** Each `BmuxClient` is one QUIC bidirectional stream on the
  shared connection. Attach opens three: control, push (frames and events), and input.
  The server handles one connection's requests in order, so input never waits behind a
  slow read.
- **Three ALPNs.**
  - `bmux/pair/1` is accepted only while a `remote pair` session is open. It is bounded in
    frames, sizes and deadlines, and carries only the pairing exchange.
  - `bmux/session/2` is accepted only if a valid delegation from an `active` device
    arrives within 3 s. Reading it counts as part of the handshake (the per-source
    handshake bounds), never as a live session. Otherwise the connection closes with
    the `bmux/session/1` refusal codes, before any bmux bytes are read.
  - `bmux/session/1` (devices from before `bmux/session/2`) is accepted only if the peer
    key is an `active` device. Otherwise the connection closes during the handshake,
    before any bmux bytes are read.
  - The only code an unpaired internet peer can reach is QUIC/TLS (Iroh, noq, rustls)
    and, during a pairing window, the pairing decoder.
- **Direct handoff to the server.** Core's `handle_connection` accepts any
  `ErasedIpcStream` with a provenance binding {subject, grant revision}. The listener
  passes each accepted QUIC stream in directly. The Unix-socket hop, the `AdmitStream`
  preamble and the ticket replay are deleted.
- **Revocation is pushed, not polled.** The listener keeps a registry of live connections
  by device. Revoking a device, changing its role, or disabling hosting closes that
  device's connections and rejects reconnects immediately. The 250 ms per-stream
  re-validation and the thread-per-validation bridge are deleted.
- **Relay.** `auto` is the default: iroh's public relays (n0), with bmux's own relay
  (`infra/iroh-relay`) joining when they fail an endpoint (no home relay for 30 s, or
  one refuses it). `n0` and `bmux` use one set alone; your own relays use
  `mode = "custom"`; `disabled` is for direct-only setups and tests.
- **Resilience.**
  - QUIC connection migration keeps the session across address changes (for example,
    switching Wi-Fi).
  - On a real drop: reconnect with capped backoff until the attach is back or the user
    leaves (never giving up on its own), authenticate again through the handshake, and
    resume the attach from a snapshot. A host refusing the device is retried too, with
    the banner saying so: pairing again resumes the attach.
  - Input whose delivery is uncertain is never replayed; the client shows a reconnecting
    overlay and accepts no input until it resumes.
- **Compression.** zstd is negotiated per connection on the push stream (the transport
  support exists in `CompressedStream`).

### 4. Authorization (core server + permissions plugin)

- **Remote streams get the full protocol.** The request-kind gate is removed;
  `SubscribeEvents`, `EnableEventPush` and every other request work as they do locally.
- **Every service route declares an access class** in BPDL, as an interface attribute
  with optional per-operation overrides:

  | Class | Meaning | Examples |
  | --- | --- | --- |
  | `observe` | read state and receive output | layout and snapshot state, frame push, scene, tab and workspace lists |
  | `input` | change what runs or what is shown | pane input, resize, split, close, tab commands, new session |
  | `manage` | change durable configuration of the runtime | rename, policy-visible settings |
  | `owner-local` | never reachable remotely | pairing admin, enable/disable, plugin and config management, server stop |

- **Enforcement point.** For every request from a non-local principal, the server asks
  the authorization provider (the permissions plugin) whether the principal's role allows
  the route's class.
  - `view-only` allows `observe`.
  - `full` allows `observe`, `input` and `manage`.
  - Nothing allows `owner-local` remotely.
  - Routes that declare no class are denied for remote principals.
  - A plugin command an attach runs on the host (the CLI bridge's `run_plugin`, for
    keybindings such as `next-tab`) takes the class its manifest declares
    (`access = "input"` on the `[[commands]]` entry). Commands without one never run
    for a remote principal, and core CLI paths (`run_path`) are owner-local.
  - Attaching is `observe`. Whether an attachment may type or size the session is
    the session policy's answer (`pane.direct_input`, `pane.resize`); a view-only
    device attaches, selects what it views, and observes the shared geometry.
- **Missing plugins.** With no permissions plugin, non-local principals are denied, and
  local single-user behavior is unchanged. Without the connections plugin there is no
  remote ingress.
- **Admitted route contributions are removed.** The bootstrap self-approval mechanism
  (`bmux.stream-admitted-routes.v1`) goes; cluster protocol routes declare their classes
  like everything else. They also keep their own signature checks.
- **Events.** With whole-runtime roles, the global event broadcast is acceptable for
  remote clients. Session-scoped grants must not ship until events are filtered per
  connection.

### 5. Client and attach

- **Transport connector registry (core).** Core resolves a target to a plugin-provided
  `TransportConnector` that returns a `BmuxClient`, the same way attach providers are
  resolved. The connections plugin's frontend registers saved hosts. Core never parses
  pairing or Iroh targets.
- **`bmux connect <host> [session]`** resolves the host through the connector and runs
  the normal attach loop against it. Every attach feature works because it is the same
  code. OSC 52 copies go to the viewing machine's clipboard. (Under `ssh host` the attach runs
  on the host instead, so its copies go to the user's terminal; see
  `clipboard.copy_to_terminal`.) `bmux connect` with no host
  offers a picker of saved hosts with online state.
- **Local-only assumptions removed from the attach path:**
  - Display capture writes to the server's `recording_path`, which assumes a shared
    filesystem. Over a remote stream, capture is server-side or explicitly unavailable.
  - The client's working directory is a hint, never authoritative.
  - `require_service_contracts` makes paired input wait for a reply per write. Paired
    streams use one-way input like local ones.
  - The CLI attach endpoint connector rejects paired hosts. It moves onto the connector
    registry.
- **Deleted:** the paired-terminal adapter (`terminal_attach.rs`, `attach_provider.rs`),
  and the legacy TLS, SSH and Iroh dial code in `packages/cli/src/connection.rs` and
  `packages/cli/src/runtime/remote_cli.rs`.

### 6. Pairing

- **Host:** `bmux remote pair [--role full|view-only] [--name NAME]`.
  - It prints a compact link (`bmux-pair:` followed by host key, relay hint and a
    256-bit secret) and a terminal QR code. The QR encoder is already a dependency.
  - It keeps a stream open and shows each request as it arrives.
- **Client:** `bmux connect --pair` prompts for the link (hidden input, never in argv or
  shell history).
  1. It dials `bmux/pair/1` with its device key and proves the link secret, bound to the
     transcript (host key, device key, secret, requested role, protocol version).
  2. Both sides show a phrase derived from the transcript.
  3. The owner approves on the host, and the trust-store transition commits.
  4. The client saves the host and attaches.
- **Pushed status.** Approval status is pushed over the open pairing stream, not polled.
- **Bounds.** The secret is single-use and expires (default 10 minutes). Attempts and
  concurrent requests per pairing session are bounded. Cancellation, expiry and rejection
  each leave a clear state. Pairing never grants cluster membership.
- **Deleted:** invitation redeem, `remote pair-request`, `remote approve`,
  `pair_endpoint`, and the 4096-invitation store.

### 7. Cluster and mobile

- **Cluster.** Node-to-node RPC and cluster attach use the connection manager. Cross-host
  cluster attach works once admitted principals get event push. The cluster client's
  hard-coded 80×24 layouts take the real viewport.
  - Members are saved hosts. A member's advertised endpoint is the alias every node saved
    it under, and each node also pairs with itself under its own name, since the leader
    reaches every worker, itself included, by endpoint. The connections plugin lists the
    saved hosts through its `owner-local` `saved-hosts-state` service; `local` is never a
    member.
  - Health checks (`cluster status`/`doctor`, `pane new`, `up`) make one read-only
    `hosting-state.status` call to the saved host: `observe`, single attempt, never
    retried or replaced by a local call.
  - Remote cluster routes stay an explicit list in the cluster plugin's admission:
    the signed consensus and membership protocols, plus worker launch, input and resize
    (signed leases), execution lookup, and the observe-leased worker stream.
  - Paired-transport round trips can outlast the 150 ms consensus heartbeat, so the
    engine keeps a probe's conflict hint even after a heartbeat replaced the probe.
  - A worker verifies leases with a linearizable membership read, so workers are
    enrolled as voters; an observer-edge worker cannot run panes yet.
- **Mobile.** The mobile target is a saved paired host (alias, pinned host key,
  granted role; `docs/mobile-ffi-contract.md`). The mobile core pairs and
  connects through the connections plugin's `paired_hosts` module, the same
  pairing client, known hosts and saved-host connector `bmux connect` uses, and
  attaches with the client crate. The approval message carries the granted
  role, which the saved host records as a label. The `ssh`/`tls`/`iroh` target
  transports, SSH host-key pinning and LAN discovery are deleted from the mobile
  crates and the Android app; old saved targets are not migrated. A remote
  access test pairs the mobile core with a real host and attaches a terminal.

### 8. Operations

- **`bmux remote status` (host):** whether hosting is enabled and the source of that
  setting; endpoint id; bound addresses; relay home and latency; paired devices with
  role, name and last seen; live connections with path (direct or relay) and RTT.
- **`bmux remote doctor <host>` (client):** timings for resolve, dial, path, handshake,
  authorize and attach. It gives a distinct error for each of: offline host, revoked
  device, changed host key, relay unreachable, and incompatible version.
- **Status item.** The attached client shows the connection path and RTT.
- **Audit log** of approvals, revocations and remote connections, with no secrets.
- **Client commands without a server:** `remote list`, `rename`, `forget` and `status`.
  `forget` is local only and is not revocation.

Lane G state:

- Done: `remote status [--json]` (the `hosting-state.status` record carries the relay's
  connection and latency; the source names the CLI opt-in, `config: auto_start`,
  `config: allowed` or `config: prohibited`); `remote doctor <host> [--json]` with timed
  `resolve`, `endpoint`, `relay`, `dial`, `handshake`, `hello`, `round-trip`, `path` (waits up
  to 5 s for the relay-to-direct move and lists every path's RTT) and `latency` (median of
  five typed round trips) steps; `remote status` and `remote list` show a device with a live
  connection as `connected` and list each live connection's open paths;
  `remote log [--limit N] [--json]` over the owner-local `hosting-admin-state.audit-log`
  query (paired, pair-rejected, revoked, role-changed, connected, disconnected, refused;
  bounded to 1000 entries in `trust.redb`, refusals rate-limited); a revoked device is
  closed with the `revoked` code, so it learns why; a bare `bmux connect` on a terminal
  offers the saved hosts with their online state.
- Without a server: the saved-host list is `remote hosts` (with `rename` and `forget`),
  and `remote status` and `remote log` read stored state. `remote list` (paired devices)
  still asks the server: host commands do not see `--target`, so a stored-state fallback
  would answer `bmux --target <host> remote list` with this machine's devices.
- Reconnecting overlay: decided as a one-line notice on the restored terminal
  (`attach::reconnect`), since the attachment's view is torn down while it reconnects.
- Not done: the attached client's path and RTT status item. It needs a generic way for
  a `TransportConnector`-provided client to report connection facts to the attach
  chrome; no such generic channel exists yet.

### 9. Commands

`bmux remote exec` (user guide: `docs/remote-pairing.md`, "Run commands on a host"):

- **Carried as a forwarded stream.** A command is one stream of `bmux/forward/1`, or kind 1
  on a link, to the reserved target `bmux:command/1`, which can't be an application's name.
  So it shares the host's connection, its limits, its resumption and its end on a role
  change, a revocation or `remote disable`, and needs no protocol of its own on the wire. A
  host from before it answers `NotFound`, which the client reports as "update bmux there".
- **Protocol** (`bmux_remote_transport::command`). Frames of a kind, a length and bytes: one
  question (run, what became of an id, what is this host), then input with credit
  (256 KiB), its end, and stops one way; output, errors and the end the other. Output has
  the stream's own back pressure. The version is in the target's name.
- **One end for all.** A command leads a process group. A stop signals the group and kills
  it after 5 s; the leader is reaped only when nothing may need a signal any more, so a
  group's number is never another's. A lost stream is a stop. Only a command that ends by
  itself leaves what it started. Signals that are refused (macOS does so for a group of
  zombies) never cost a status that is known.
- **A killed host.** Beside each command a guard waits: a shell whose input only this bmux
  holds open. However bmux goes (SIGKILL, out of memory, a forced exit), the input ends, and
  the guard ends the group as a stop does. So nothing has to remember process ids and tell
  whether they are still the same process. The guard starts first; a command never runs
  without one. It is `/bin/sh`, whatever the `PATH`. It is killed, before its input closes,
  when the command ended. Windows has no groups and no guard.
- **A terminal** (`remote exec --terminal`) is a question of its own (`terminal`), so that a
  host from before it refuses instead of running the command without one; `about` says
  whether a host knows it. `bmux_pty` runs it there as it does what runs in a pane, and here
  bmux only passes bytes on: it tracks the modes the program switches on, to undo what is
  left at the end, and draws nothing. Both directions have credit. The host sends at most
  256 KiB that were not shown yet, so memory is bounded, a Ctrl-C is not behind megabytes,
  and the device always reads on: the end and the answer to a ping are never stuck behind a
  slow terminal. A stream says late that its host is gone, so the device asks after 3 s of
  silence and tells the user 5 s later. Input is credited in larger pieces, so a key costs
  one packet each way. Sockets of plugins send small writes at once (`TCP_NODELAY`): the
  loopback hop of a tunnel would hold keys back otherwise.
- **Signals to a terminal** go to the group in the foreground too, since a shell gives each
  job a group of its own. A lost device is a hangup, not SIGTERM, which shells ignore. The
  first process ends the command; the system hangs up on the group in the foreground then,
  and jobs a shell put in the background stay without a terminal, as over SSH. The guard is
  the same: when bmux is killed, the system hangs up on the terminal, and the guard ends the
  first group.
- **The end is read to the end.** What joins a stream to its server
  (`switchy_connect::forward`, in the host and in a tunnel) drops the output with the input
  when one of them fails. So after `END` the host reads on and drops the input still coming,
  until the device closes the stream or 5 minutes went by.
- **Records** (`connections/commands/commands.json`) are written before a command starts and
  before its device is told how it ended. They hold the program's file name, never its
  arguments, variables, directory or data. A lock file per bmux says which running ones
  belonged to one that was killed (`unknown`: they may still run, since no guard ends what
  runs as another user). An ending that can't be written is told from memory, and written with
  the next change or look. Without a record that can be written nothing
  runs, and the device is told why (`unavailable`).
- **Permission** is `remote-rights.may-run-commands` of the permissions plugin, asked per
  stream. `full` has it: such a device types into the host user's shell already.
- **Hosts of other plugins** (`host-source`) give a program that runs one shell line there.
  It starts `bmux remote serve-command`, which speaks the same protocol on its standard
  streams for the account it runs as. What a login shell prints first is skipped, up to a
  marker. `hosts-state` merges the sources with the saved hosts under unique names.

## Deletions

All of these are deleted, not deprecated:

- **Connections plugin modules:**
  - `hosted/` (the `setup`, `host`, `join`, `share`, `unshare`, `hosts` and `auth`
    commands, and the `api.bmux.run` control plane);
  - the SSH/TLS client transports in `transport.rs`;
  - the `access` and `trust` command families;
  - `iroh://` parsing;
  - `remote_admin` command code for removed commands;
  - unreachable `remote_cli.rs` branches;
  - legacy identity and preference migration;
  - `admission.rs` (challenge, ticket, lease);
  - invitation redeem in `pairing.rs`;
  - `terminal_attach.rs` and `attach_provider.rs`.
- **CLI:**
  - `packages/cli/src/runtime/remote_cli.rs`;
  - the TLS/SSH/Iroh paths in `packages/cli/src/connection.rs`;
  - the refused gateway and bridge code in `server_commands.rs`.
- **Server:**
  - the `AdmitStream` preamble and ticket consumption;
  - the serialized admission-provider bridge;
  - the lease monitor;
  - `admitted_routes`, `approve_admitted_route`, `private_admission_routes`;
  - the request-kind gate.
- **Manifest:** the matching command entries in `plugins/connections-plugin/plugin.toml`
  (about 60% of the file).

Kiosk, the local-IPC hardening, and the hosting policy remain.

## Phases and lanes

Each phase lands as reviewed commits that keep `master` working. Lanes in the
same row
can run in parallel; one writer owns each file, and the coordinator owns root
manifests,
`Cargo.lock`, `plugins/connections-plugin/src/lib.rs` and cross-lane wiring.

The connections plugin is rewritten by one lane: its transport, trust store and
pairing
share types too closely for two writers. Each lane deletes the legacy code in
the files
it owns, so the deletion sweep is folded into the owning lanes.

| Phase | Lane                            | Owns                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | Delivers                                                                                                                                                                                                                                                                                       |
| ----- | ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 0     | T: guardrails                   | `packages/cli/tests/remote_access.rs` and `packages/cli/tests/remote_access/**` (new), the `[dev-dependencies]` table of `packages/cli/Cargo.toml`, `.github/workflows/**`, `flake.nix`/`flake.lock` (cargo-deny only), `scripts/smoke-remote-pairing.py` (deleted)                                                                                                                                                                                                                                                      | The acceptance tests below, `#[ignore]`d with a reason until the lane that makes each pass removes the ignore; a local relay fixture; Linux and macOS CI jobs; a `cargo-deny` that parses the current advisory database                                                                        |
| 1     | B: core ingress + authorization | `packages/server/**`, `packages/plugin/src/stream_admission.rs`, `packages/plugin-sdk/**`, `packages/plugin-schema*/**`, `packages/ipc/**`, `packages/cli/src/runtime/bootstrap.rs`, `packages/cli/src/runtime/plugin_kernel.rs`, `packages/cli/src/runtime/server_commands.rs`, every `plugins/*-api/bpdl/*.bpdl` except connections and permissions, provenance call sites in `plugins/pane-runtime-plugin/src/handlers/**`, `plugins/clients-plugin/src/identity.rs`, `plugins/cluster-plugin/src/{lib,admission}.rs` | Contracts B1–B3 below; every interface annotated with an access class; request-kind gate, admitted-route lists, ticket preamble, serialized provider bridge and lease monitor deleted; refused gateways deleted                                                                                |
| 1     | A: connections                  | `plugins/connections-plugin/**`, `plugins/connections-plugin-api/**`, `plugins/permissions-plugin/**`, `plugins/permissions-plugin-api/**`, `docs/remote-pairing.md`                                                                                                                                                                                                                                                                                                                                                     | Identity, trust store, known hosts, transport and listener on B1, pairing, roles, B2 authorizer in permissions, D1 connector for saved hosts, host commands; `hosted/`, SSH/TLS transports, `access`/`trust`, `iroh://`, invitation redeem, admission, and the paired-terminal adapter deleted |
| 1     | D: client integration           | `packages/client/**`, `packages/cli/src/connection.rs`, `packages/cli/src/runtime/remote_cli.rs` (deleted), `packages/cli/src/runtime/attach/**`, `packages/cli/src/runtime/attach_selected.rs`, the attach display-capture code                                                                                                                                                                                                                                                                                         | Contract D1; attach runs over any connector-provided client; local-only assumptions removed; legacy CLI TLS/SSH/Iroh dialing deleted                                                                                                                                                           |
| 2     | Coordinator                     | root manifests, `Cargo.lock`, cross-lane wiring                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | Integration, ignores removed as tests pass, full validation                                                                                                                                                                                                                                    |
| 3     | F: cluster and mobile           | `plugins/cluster-plugin*/**`, mobile FFI docs and crates                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | Cluster on the connection manager, cross-host cluster attach test, mobile target model                                                                                                                                                                                                         |
| 3     | G: operations                   | connections status and doctor commands, status item                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | Status, doctor, path indicator, host picker, reconnect overlay, audit log                                                                                                                                                                                                                      |
| 4     | Acceptance                      | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | Security review, fuzzing, performance budgets, two-network trial                                                                                                                                                                                                                               |

Phase 2 is where remote access becomes usable end to end; phases 3 and 4 finish
it.

### Wave 0 contracts

These signatures are fixed before the phase 1 lanes start. A lane that needs one
changed
asks the coordinator; it does not change another lane's side. Names are binding;
bodies
and private helpers are the owning lane's choice.

**B1. Stream ingress** (`packages/plugin/src/stream_admission.rs`, owned by B).
The
ticket, authority and provider-codec types are replaced by:

```rust
/// Immutable identity of one remote stream, created only by in-process host code.
pub struct StreamAdmissionBinding { /* subject_id, connection_id, revocation */ }
impl StreamAdmissionBinding {
    /// Returns the binding and the only handle that can revoke it.
    pub fn new(subject_id: Uuid, connection_id: Uuid) -> (Arc<Self>, StreamRevocation);
    pub fn subject_id(&self) -> Uuid;
    pub fn connection_id(&self) -> Uuid;
    pub fn is_revoked(&self) -> bool;
    /// Resolves once revoked (immediately if already revoked). Cancel-safe.
    pub fn revoked(&self) -> impl Future<Output = ()> + Send + '_;
}
/// Cloneable; revoking is idempotent and wakes every `revoked()` waiter.
#[derive(Clone)] pub struct StreamRevocation { /* … */ }
impl StreamRevocation { pub fn revoke(&self); }

/// Registered in `PluginStateRegistry` by the server before plugins activate.
#[derive(Clone)] pub struct StreamIngressHandle { /* … */ }
impl StreamIngressHandle {
    /// Serve `stream` as one connection whose provenance is `Admitted(binding)`.
    /// The server applies its normal connection limits; a full server fails
    /// closed. The connection ends when the stream ends or the binding is revoked.
    pub fn accept(&self, stream: bmux_ipc::transport::ErasedIpcStream,
                  binding: Arc<StreamAdmissionBinding>) -> Result<(), StreamIngressError>;
}
```

`StreamProvenance::{Local, Admitted(Arc<StreamAdmissionBinding>), Invalid}` and
`StreamProvenanceRegistry` keep their names and meaning; a revoked binding looks
up as
`Invalid`. The `Hello` principal on an admitted stream must equal `subject_id`,
as today.
`Request::AdmitStream` is deleted.

**B2. Route access classes** (`packages/plugin-sdk`, BPDL; owned by B).

```rust
pub enum RouteAccess { Observe, Input, Manage, OwnerLocal }
```

The authorizers are the contributions to the host-declared extension point
`bmux.host.remote-access/v1`
(`packages/plugin-sdk/bpdl/host.bpdl`):
each answers `authorize(subject, access) -> bool`, in either packaging mode.
The permissions plugin contributes its remote roles; access needs at least
one contribution and every contribution's consent.

In BPDL, `@access(observe|input|manage|owner-local)` on an interface sets its
class, and
the same annotation on an operation overrides it. The class travels in the
generated
declared contract, so the server knows each route's class. A route with no
class, or
with no authorizer contributed, is denied on admitted streams. `OwnerLocal` is
denied on
admitted streams whatever the authorizer says. Local streams are not checked.

**B3. Kernel requests on admitted streams.** All requests are accepted.
Kernel-level
requests that are not service routes take fixed classes. `Hello`, `Ping`,
`SubscribeEvents`, `PollEvents` and `EnableEventPush` are `Observe`.
`EmitOnPluginBus`
is `Input`. Anything that stops or reconfigures the server is `OwnerLocal`.

**D1. Transport connectors** (`packages/client`, owned by D).

```rust
pub trait TransportConnector: fmt::Debug + Send + Sync + 'static {
    /// Whether this connector owns `target` (for example a saved host alias).
    fn supports(&self, target: &str) -> bool;
    /// Open one fully handshaken client (Hello done) for `target`.
    fn connect<'a>(&'a self, target: &'a str, client_name: &'static str)
        -> Pin<Box<dyn Future<Output = Result<BmuxClient, ClientError>> + Send + 'a>>;
}
```

The CLI consults registered connectors before its local-socket default.
`AttachEndpointConnector` is implemented on the same registry. Connector
registration
happens where attach providers are registered, and core never parses a
connector's
targets. A connections-plugin frontend registers the saved-host connector.

**A-internal.** The trust store (device key → principal, state, revision)
publishes
changes that the listener's live-connection registry turns into
`StreamRevocation::revoke`
calls and QUIC connection closes. Roles live in the permissions plugin, which
implements
B2 from an in-memory map persisted through its storage. Connections sets roles
through a
typed permissions BPDL command. `full` allows `Observe`, `Input` and `Manage`;
`view-only` allows `Observe`.

**Hosting scope (v1).** One host key per machine. Only one runtime hosts at a
time; a
host-key lock refuses a second listener. Reaching other runtimes on the same
machine
through the hosting one is later work, and it never passes a local socket's
authority to
a remote stream.

## Tests and acceptance gates

Written in phase 0. They fail on today's code and define done:

1. **Idle survival.** Attach, idle 5 minutes, type; the output arrives.
2. **Parity.** Over a paired loopback connection: list sessions, attach to an existing
   session, switch tabs, split, use mouse selection, scroll back, view an image; screens
   match a local attach of the same session.
3. **Revocation while attached.** The viewer is closed within 1 s; a reconnect is refused.
   Role change to `view-only` while attached: input is refused and output continues.
4. **Reconnect.** Drop the path (a UDP proxy that blackholes traffic); the client resumes
   the same session after the path returns, without replaying input.
5. **Relay only.** Direct addresses disabled, local relay server; pairing, attach and
   input all work.
6. **Pre-auth surface.** Unknown device key on `bmux/session/1`, or a missing, forged or
   unknown device's delegation on `bmux/session/2`: closed before any bmux bytes. `bmux/pair/1` with no open pairing session: refused. Malformed pairing
   frames: bounded and refused (also fuzzed).
7. **Daemonless client.** No socket, server or runtime directory is created on the
   connecting side.
8. **Owner-local routes.** Every `owner-local` route is refused from a `full` remote
   principal.
9. **Cluster.** Two runtimes as cluster nodes over paired transport; cross-host attach
   shows the worker's pane.

14. **Commands.** Exact arguments, three streams past every buffer, the code, one run per id,
    roles as they change, cancelling and a lost connection that leave no process, and the
    host's word on a command whose device lost it.
15. **Terminals of commands.** The size as it changes, what is typed and a wide paste, a flood
    that Ctrl-C ends, a killed bmux on either side, a silent host; the terminal here is as it
    was after each.

Budgets, measured with the existing perf tooling:

- Zero bytes on the wire while the screen is idle.
- Keystroke to echo within 1 RTT plus server processing.
- Output throughput (for example `cat` of a large file) costs at most screen size × frame
  rate on the wire, not output volume.
- One Iroh endpoint per process, regardless of the number of clients.

Release acceptance: desktop (Linux) and Mac on two different networks, covering
direct,
relay-only, a Wi-Fi switch, a host restart and revocation; native macOS CI
green; the
required checks from `AGENTS.md` all pass.

## Phase 4: hardening

Reviewed on `6d72f8c8` (security review, fuzzing, budgets, advisories). The
two-network
trial is still open.

### Security review

Checked, and found sound:

- **Pairing secret.** 256 bits from the OS generator, single-use (the session ends on
  approval), expires (default 10 minutes, at most 1 hour), proof compared in constant time
  and bound to host key, device key, role and version. `Debug` of the link and secret is
  redacted; the `begin-pairing` response field is `@secret`; the harness redacts links
  from test failures.
- **Pairing bounds.** One open session; 4 waiting requests; one request per device key; 5
  failed proofs end the session; 8 pairing connections; 10 s each for the stream and the
  hello; a waiting request is bounded by the session's expiry. Device names are sanitized
  to `[A-Za-z0-9._-]{1,64}` before the owner sees them; the client's saved alias from the
  host's name is sanitized and validated.
- **Host key pinning.** The client dials the pinned key, so QUIC/TLS proves it; an alias
  pinned to another key is never overwritten; a changed key is reported as such.
- **Role enforcement.** Every BPDL interface with operations declares `@access` (checked
  by script over all 20 BPDL files); the server denies unclassified routes and
  `owner-local` on admitted streams whatever the authorizer says; kernel requests take a
  fixed class from an exhaustive match; pipelines check every stage before the first runs;
  `run_plugin` takes the named command's manifest class (templated payloads are denied).
  Pairing admin, roles, saved hosts and the audit log are `owner-local`. Observe-class
  commands that change state (`attach-set-viewport`, view selection) are gated again by
  the session policy, where a view-only device maps to `observer`.
- **Revocation.** Revoking closes the device's live connections through the trust-store
  event (lagged subscribers re-validate every live device) and clears the role grant;
  disabling hosting closes all; gate 3 covers both.
- **Files.** `connections/` is 0700; host and device keys, `trust.redb` and known hosts are
  0600, created with `O_NOFOLLOW`; key records are purpose-checked.
- **Audit log.** Kinds, device key and name, role and a detail; no link, secret, proof or
  phrase. Refusals are rate-limited (20 a minute); the log keeps 1000 entries.

Commands (`remote exec`), reviewed when they were added, and found sound:

- **Who.** `view-only`, unknown and withdrawn principals run nothing (unit, both-mode, gate
  14 and simulation); an error of the permissions plugin is a no; the answer is for one
  stream, and a stream ends with the role it was opened under.
- **What is kept.** No arguments, variables, directory or data in the record, in logs, or in
  `Debug`. `--env NAME` keeps a secret out of the arguments here too.
- **Bounds.** Frames are limited by kind before anything is allocated, input by credit, and
  ids by length and alphabet; a request has 10 s; streams count against the forward limits.
  Property tests feed both sides hostile bytes.
- **The other side's words** (messages, names, systems) reach the terminal only through
  `printable_line`. A command's output is passed as it is, as `ssh` does.
- **Local reach.** `hosts-state` and `forward-tunnels` are `owner-local`, and a tunnel's port
  takes one connection that knows its token.

Fixed in that review: a device that may run nothing could push others' records out by being
refused often (refusals now keep 100 places of their own), and an id once refused for want
of permission hid the command that later ran by it.

A second review found, and tests now cover: the last output lost when a command ended while
input still came; `unknown` for a cancelled command on macOS; commands that outlived a killed
bmux; `none` for an id that was then refused as used; a host's words shown as they came by
`bmux remote result`.

Fixed:

- **Unbounded frame allocation (high).** `bmux_ipc` sized and zero-filled the read buffer
  from the peer's 4-byte length before checking it, and lz4 sized its output from the
  peer's size prefix: one frame claiming 4 GiB from any paired device, view-only included,
  could take the host's server down. Lengths are now checked before allocating, lz4 and
  zstd refuse oversized declared or produced output, and compressed frames decode with
  the frame payload limit.
- **Remote streams could exhaust the server (medium).** A paired device could open 100
  streams per connection, each taking one of the server's 64 connection slots shared with
  local clients, locking the owner out of their runtime. Each connection now gets 32
  bidirectional streams (QUIC flow control: more waits), none unidirectional, and an 8 MiB
  receive window; remote streams are capped at 40 in total, past which a stream is reset
  (`busy`, close code 429).
- **Pre-auth handshakes shared the session cap (medium).** Stalled handshakes counted
  against the 64 live connections. Handshakes are now bounded apart: 16 in flight, 4 per
  source address or relayed endpoint id, refused immediately past that.
- **Pairing link in `Debug` (low).** `PairRequest` and the mobile `PairingRequest` printed
  the link (the secret) in `Debug`; both redact it.
- **Misclassed route (low).** `pane-runtime-execution-v4.resolve`, which can cancel or
  terminate an execution, was `observe`; it is `input` (the `pane.close` policy check
  already kept view-only devices out).

Remains:

- Any internet peer that knows the host's endpoint id can end an open pairing session
  with five bad proofs (the owner sees it as expired). The 256-bit secret makes the
  attempt bound unnecessary against guessing; rate-limiting failures instead of ending
  the session would remove this lever. The ended reason should also say why.
- A paired device can reconnect in a loop: each connection writes two audit entries and a
  `last_seen` commit, so it can rotate older entries out of the 1000-entry log.
  Rate-limiting connection events per device would bound this.
- Calls a plugin makes while serving an admitted request are not re-classified; route
  classes rely on each plugin not doing more on behalf of an observe route than reading.
  Plugin command classes in manifests were spot-checked, not audited one by one.
- The handshake bounds limit, but do not prevent, an unpaired peer occupying handshake
  slots with many source addresses or relay identities.

### Fuzzing

Property tests (proptest, run by the normal `cargo nextest`):

- `packages/ipc/tests/untrusted_frames.rs`: arbitrary bytes and mutated valid frames
  (`Hello`, `Ping`, `EnableEventPush`, `InvokeService`) through every frame decoder,
  compressed or not, and the stream reader, under a global allocator that records the
  largest allocation: no panics, nothing above the frame limit, oversized headers refused
  before the body is read, lz4 and zstd bombs refused.
- `plugins/connections-plugin/src/pairing/fuzz_tests.rs`: arbitrary bytes and bodies on
  the pairing stream, oversized lengths, mutated valid hellos (accepted only when version,
  role and proof are untouched), arbitrary hello fields (never accepted without the
  secret), sanitized names, and arbitrary or damaged pairing links.

No cargo-fuzz target was added: the property tests cover the same decoders
without a
nightly toolchain.

### Budgets

`budget_pairing_attach_and_keystroke_round_trip` in
`packages/cli/tests/remote_access.rs`
times each phase apart from process and server startup, over a loopback paired
connection
through the counting UDP proxy. Measured on the development machine under load
(three
runs; the first without the proxy):

| Phase                                                         | Budget (test ceiling)   | Measured                    |
| ------------------------------------------------------------- | ----------------------- | --------------------------- |
| Pairing: link pasted to phrase shown (dial, handshake, proof) | 10 s                    | 67 ms, 1.5 s, 68 ms         |
| Pairing: owner approves to host saved                         | 10 s                    | 41 ms, 132 ms, 41 ms        |
| Attach: host saved to first frame                             | 15 s                    | 645 ms, 1.31 s, 621 ms      |
| Keystroke to echo, remote (median / max)                      | 1 s / 5 s               | 10 ms / 15 ms               |
| Keystroke to echo, local attach of the same pane (median)     | —                       | 9–10 ms                     |
| Idle viewer, 10 s                                             | 150 datagrams, 30 kB    | 47–50 datagrams, 3.8–3.9 kB |
| `seq 1 400000` (2.69 MB of output)                            | below the output volume | 610–615 kB on the wire      |

Keystroke to echo over loopback matches a local attach, within the 1 RTT plus
server
processing budget. Idle traffic is not zero bytes: about 5 datagrams (under 400
bytes) a
second are QUIC keepalives and path probes; bmux sends no frames while idle.
Output costs
about a quarter of its volume on the wire.

### Advisories

`cargo deny check advisories` reported 36 advisories (26 vulnerabilities, 10
unmaintained). None has a semver-compatible fix, so each has an ignore entry in
`deny.toml` naming the crate that pulls it in, the fixed version and why it is
acceptable
for now. None is on the remote-access path: they come from the docs site's
hyperchad and
actix stack, aws-smithy's legacy hyper 0.14 TLS stack and other bcode crates
(rustls 0.21,
webpki 0.101, rsa, crypto-bigint, lopdf, SQLite, zip 8), and unmaintained crates
with no
replacement release. The check now passes.

## Open items

- Whether to show the reconnecting overlay through the existing presentation layer or a
  dedicated status surface. Decided in lane G: a one-line notice on the restored
  terminal for now (see Operations).
- Exact BPDL syntax for access classes (decided in lane B against `docs/bpdl-spec.md`).
- Default pairing link lifetime (10 minutes proposed).
- Usage policy of the public Iroh relays for this traffic, and a documented self-hosted
  relay recipe.
