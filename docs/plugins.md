# BMUX Plugin Architecture

This document describes the plugin model that BMUX uses to keep the
core runtime domain-agnostic while letting plugins implement rich,
typed behavior. It also captures the agreed architecture decisions so
future work stays consistent.

See [`bpdl-spec.md`](./bpdl-spec.md) for the BPDL grammar and
semantics, and the [Plugin SDK README](../packages/plugin-sdk/README.md)
for the author-facing Rust API.

## Generic attach presentation primitives

Plugins that provide attach-side presentation publish retained state instead of
being called from the terminal frame loop. The canonical path is:

1. Publish owner-scoped geometry through
   `bmux_plugin::layout::PluginLayoutRegistry`. Every request targets the one
   attach-host root viewport; requests do not form a parent/child tree and
   cannot target another owner's allocation. Split requests consume the current
   root remainder, while overlay and hidden requests observe that same current
   remainder without consuming it. Cross-plugin composition is expressed only
   by deterministic `(order, owner_plugin_id, local_id)` ordering. This flat
   root model deliberately keeps product relationships out of the generic
   layout contract; a producer that needs internal subdivision projects it
   inside its allocated surface.
2. Publish a complete, owner-scoped `PluginSurfaceSnapshot` through
   `bmux_plugin::surface::PluginSurfaceRegistry`. A surface either follows one
   of that owner's layout allocations or uses explicit geometry for an overlay.
3. Put stable, owner-local `PluginSurfaceRegion` identities and typed
   `AttachInputEndpoint`s on interactive retained surfaces. The attach
   compositor routes pointer and focused-key events from the committed surface
   revision; product interpretation remains in the plugin.
4. Republish the complete owner snapshot with stable IDs and a higher revision
   when state changes. The retained compositor computes damage from changed
   operations, so plugins must not synchronously render or perform IPC from the
   frame path.
5. Keep an owner-bound publisher alive for the presentation lifecycle. Dropping
   it removes the owner's retained layout or surfaces automatically; explicit
   owner removal is available for other lifecycle models.
6. Answer commands that change client-local presentation state (for example
   showing or hiding a strip in one client) with
   `AttachPresentationInputRegistry::register_command(plugin_id, name, handler)`
   on the presentation's own input registry. The attach runtime offers a
   plugin command to the presentation that answers it before running it on a
   plugin instance, and applies the returned `AttachInputResult` (redraw,
   status message, service invocation). Declare the command in the plugin
   manifest as usual so keybindings and the command palette can name it.
7. Keep presentation state that should survive reattaching under the
   activation connection's `state_dir` (`<state_dir>/plugins/<plugin id>`).

The execution model is the **instance an attachment keeps for its
presentation** (see "Attach presentations" in
[plugin-author-api.md](plugin-author-api.md)). Geometry-dependent projection
belongs beside the attach host because terminal dimensions, resolved
allocations, and committed input coordinates are client-local facts. The
attachment keeps one instance of every enabled plugin that contributes to its
presentation extension point (`bmux.attach_input.presentation/v1`), bundled or
as a dynamic library, for its lifetime. Server-side plugins continue to
publish authoritative typed domain state; the kept instance follows it as
JSON state and publishes generic retained layout and surface changes through
its attach presentation port, and takes the attachment's input as the point's
operations. Declarative server-published retained presentation remains for
plugins outside the attach client, but it is not the canonical model for
geometry-dependent UI because it would either guess client geometry or
require synchronous geometry/render round trips.

The public primitives are intentionally generic: layout edges, rectangles,
paint operations, semantic regions, focus, cursor roles, and typed dispatch.
Window tabs, sidebars, status modules, and other product projections belong in
their owning plugins and must consume domain state through generated BPDL
clients. The attach host does not subscribe to domain state on their behalf.

Publications are bounded and validated. Layout and surface registries reject
foreign ownership, duplicate stable identity, stale/conflicting revisions,
oversized snapshots, excessive retained operations, oversized text, and
optionally over-frequent updates. Rendering uses the last committed snapshot
and never requires a synchronous plugin call per frame. Retained paint lowering
also receives the attach terminal's generic capabilities: RGB colors degrade to
the ANSI 256-color cube when truecolor is unavailable, and Unicode borders
degrade to ASCII when box drawing is unavailable. Producers can use the same
`TerminalRenderCapabilities` facts for product-specific glyph choices.

The registries are the attach host's own publication mechanism: a kept
presentation reaches them through its port, never directly. They support late
subscribers through retained snapshots and watch revisions.

### Writing plugin UIs

Most plugins should draw with `bmux_plugin_ui`, which publishes and updates the
surfaces below for them: see [plugin-ui.md](plugin-ui.md). The rest of this
section is the contract it publishes, for producers that publish directly.

### Presentations from plugins outside the attach client

A plugin that does not run inside the attach client (a dynamic library loaded
by the server, for example) draws attach UI by publishing its whole
presentation as retained JSON state on `<plugin id>/presentation`:

```toml
[[event_publications]]
delivery                     = "state"
forward_to_streaming_clients = true
kind                         = "example.presentation/presentation"
```

The payload is `bmux_plugin::surface::PublishedPresentation`: a revision, the
plugin's layout requests and its surfaces. Everything on a surface beyond its
id, revision and target is optional on the wire. At activation the plugin
registers the channel and publishes through its host services
(`register_event_channel(kind, true)`, `publish_event(kind, json)`), and
publishes again whenever its presentation changes.
`examples/presentation-plugin`
is a complete example; `examples/terminal-panel-plugin` also embeds a terminal
it runs (an `Embed` item, composed by the host as a pane is).
`bmux_plugin_ui::PublishedUi` produces this payload
from a `PluginUi` and takes the input forwarded to it.

- The server forwards any declared state kind it has no typed specialization
  for as JSON, waiting for the channel to be registered and following it when
  a reloaded plugin registers it again. Clients that attach later receive the
  retained value.
- Each attach client follows the presentation of every enabled plugin that
  declares the kind, and lowers each snapshot into the same layout and surface
  registries under the plugin's own id, so the same ownership, revision and
  size validation applies. A restarted plugin may count its revisions from the
  start again.
- Input on a published region invokes `handle-input` at the region's
  endpoint: the plugin's provider of the `@provider-scoped` attach input
  contract (`bmux_attach_input_protocol`), which the plugin's world provides
  under its own capability
  (`provide attach_input.attach-input capability <id>;`) and the presentation
  names in its endpoints (`bmux_attach_input_protocol::endpoint(capability)`).
  The attach client encodes the request through the generated endpoint (a
  checked frame); the provider returns the input result. Pointer moves are not
  forwarded (enter and leave are), and endpoints of any other interface get
  nothing. The plugin answers by publishing a new presentation.
- Process (`runtime = "process"`) plugins publish by writing
  `ProcessInvocationResponse::Publish { protocol_version, kind, state, payload }`
  frames while answering any invocation (activation, an event, a service or
  command call), before that invocation's response. Only kinds declared in the
  manifest are accepted. `examples/process-plugin-python` publishes its
  presentation this way when it is activated.

A plugin can instead publish a **presentation stream**
(`<plugin id>/presentation-stream`, `delivery = "stream"`): ordered
service-codec `PresentationFrame`s, the whole presentation then only what
changed. The server forwards the frames unparsed and in order. An attach
client that joins, or misses a frame, publishes an empty payload on
`<stream>/resync` (delivered to a process plugin as an event) and ignores
changes until the next snapshot. `bmux_plugin_ui::StreamedUi` publishes
streams.

Or it can **describe** its UI (`<plugin id>/ui`, `delivery = "stream"`):
service-codec `bmux_plugin_ui::described::Description`s, which attach clients
run with the Rust UI runtime, sending handler firings back on
`<plugin id>/ui/input`. The Python SDK (`packages/plugin-ui-python`) does
this; `examples/process-plugin-python-ui` is a long-running Python plugin that
does. For every stream a plugin declares, the server delivers what clients
send on `<stream>/resync` (no payload) and `<stream>/input` (the frame's
bytes, as a JSON array) to the plugin as events.

See the executable split-surface example and stable update guidance in
`packages/plugin/src/surface.rs`, and the deterministic layout contract in
`packages/plugin/src/layout.rs`.

### Scene ownership and lowering boundaries

BMUX has several scene-related representations, but they do not have equal
ownership or form competing renderers:

| Layer                                            | Responsibility                                                                                               | Boundary                                                                                                                                                    |
| ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `packages/tui` and `packages/tui-components`     | Producer-side widgets, buffers, semantic hit regions, focus, and reusable visual components                  | A presentation companion lowers selected cells/widgets into generic `RenderOp` values and `PluginSurfaceRegion`s; TUI state is not retained by attach core. |
| `packages/plugin/src/render.rs`                  | Generic paint vocabulary shared by extension adapters and independent retained surfaces                      | `RenderOp` is the canonical producer payload for in-process plugin surfaces. It contains no pane, tab, sidebar, or window semantics.                        |
| `packages/plugin/src/layout.rs` and `surface.rs` | Canonical owner-scoped in-process publication, identity, revisions, validation, bounds, and lifecycle        | Complete snapshots are the only input to independent presentation lowering.                                                                                 |
| `packages/scene-protocol`                        | Typed retained **pane-decoration compatibility contract** for the decoration plugin                          | `DecorationScene` remains decoration-owned. It is not the wire format for independent plugin surfaces and must not grow tab/sidebar roles.                  |
| `packages/scene-protocol-render`                 | Pure lowering/render helpers for decoration-protocol paint commands                                          | It consumes the decoration wire vocabulary; it does not own retained state or composition.                                                                  |
| `packages/attach-layout-protocol`                | Authoritative host pane scene, content rectangles, focus, and pane interactive summaries                     | It describes runtime-owned pane surfaces, not plugin presentation projection.                                                                               |
| `packages/attach_pipeline/src/compositor.rs`     | Canonical composed retained graph, hit testing, damage, occlusion, repaint order, focus, and pointer routing | Both runtime pane surfaces and lowered plugin surfaces become `RetainedSurface`s here. This is the only in-process compositor representation.               |

Independent presentation state has one serialized form: the same
owner-scoped layout and surface snapshots, carried by `PublishedPresentation`
(see above) and lowered into the existing registries. There is no second scene
contract or compositor model.

The single independent-surface lowering path is:

```text
TUI/domain projection in attach-client companion
→ PluginLayoutSnapshot + PluginSurfaceSnapshot
→ deterministic layout resolution
→ retained_surfaces_from_plugin_surfaces
→ RetainedSurface graph in RetainedCompositor
→ damage/repaint plan
→ terminal renderer
```

Stable `PluginSurfaceId.retained_id` values preserve compositor identity.
Monotonic owner revisions reject stale updates, owner replacement removes
superseded operations, publisher drop removes owner state, and reconnect
rehydrates from the latest complete snapshot. Malformed, foreign, duplicate,
oversized, or conflicting publications fail before lowering. Unsupported or
zero-area geometry is omitted safely. Text runs, styled spans, fills, clears,
row erases, cell grids, borders, clipping, opacity, and semantic input regions
all lower through this path. Terminal graphics remain runtime-owned rather than
unbounded bytes embedded in a plugin surface snapshot.

The pane-decoration compatibility path remains intentionally separate from
independent presentation surfaces. `DecorationScene` carries decoration-owned
semantic borders and terminal-graphics lowering that bounded `RenderOp`
snapshots deliberately exclude; `decoration-plugin-renderer` is therefore the
single adapter from that typed contract into retained render-extension scene
items (terminal-cell fallbacks included for terminals without graphics), not a
second tab/sidebar surface implementation.
Generic render extensions likewise remain the lower-level mechanism for
pane-relative before/after-content effects and capability-aware terminal
graphics. Product presentation plugins must use owner-scoped layout/surface
snapshots instead.

## Design principles

1. **Core is domain-agnostic.** `packages/server`, `packages/client`,
   `packages/ipc`, `packages/session`, `packages/terminal`, and
   `packages/event` must contain no domain-specific logic — no
   windows, sessions, contexts, clients, panes, or permissions
   concepts should appear in type names, fields, operations, or
   event names. Plugins own all product concepts. Runtime core
   scope also includes `packages/cli/src/runtime/**` (Option B
   boundary). Plugin infrastructure (`packages/plugin-sdk`,
   `packages/plugin`, `packages/plugin-schema`,
   `packages/plugin-schema-macros`) must also stay domain-agnostic —
   they provide only generic host primitives (storage, log,
   recording, capability scopes, service dispatch).
2. **Plugins are composable and typed.** Plugins declare their public
   API in BPDL (see [`bpdl-spec.md`](./bpdl-spec.md)). Other plugins
   consume those APIs as typed Rust traits generated at compile time.
3. **Easy to write simple plugins, powerful enough for complex ones.**
   A minimal plugin is ~30 lines of Rust. Rich plugins like the
   windows plugin compose naturally with other plugins through the
   typed service and event systems. Any domain feature should be built
   in a plugin unless there is a strong reason for core runtime
   plumbing.
4. **Rust-first, language-agnostic.** Rust gets the most ergonomic SDK
   because in-tree plugins are native Rust. The BPDL schema and the
   underlying serialized envelope (`ServiceRequest` /
   `ServiceResponse`) are language-agnostic; non-Rust plugins can
   implement the same wire format and gain full inter-plugin
   capabilities.

## Crate topology

### Core (domain-agnostic)

| Crate                           | Role                                        |
| ------------------------------- | ------------------------------------------- |
| `packages/ipc`                  | Scene, surface, and protocol types.         |
| `packages/server`               | Session runtime, scene construction.        |
| `packages/client`               | IPC client library.                         |
| `packages/attach_pipeline`      | Renderer, reconciler, mouse hit-test.       |
| `packages/plugin`               | Plugin host: loader, registry, dispatch.    |
| `packages/plugin-sdk`           | Plugin author API (traits, types, helpers). |
| `packages/plugin-schema`        | BPDL parser, validator, Rust codegen.       |
| `packages/plugin-schema-macros` | `schema!` proc macro.                       |

### Plugins

Plugins live under `plugins/`. Each "real" plugin ships **two crates**:

1. **`<name>-plugin-api`** — the stable typed contract. Generated from a
   `.bpdl` file via `bmux_plugin_schema_macros::schema!`. Contains no
   runtime logic. It may expose generated service/client/event modules,
   stable wire/model types, schema tests, and intentional re-exports from
   neutral primitive crates. Consumers of the plugin depend on this crate
   alone.
2. **`<name>-plugin`** — the implementation. Depends on its `-api`
   crate and whatever other APIs it consumes. Registered with the host
   at runtime.

Plugin API crates are contracts, not implementation crates. They do not
own concrete runtime state (`FollowState`, `ContextState`,
`SessionManager`, runtime managers, sinks, registries, lifecycle state
machines), plugin activation/lifecycle behavior, host registry wiring,
runtime IO, permission checks, or product orchestration. Those belong in
the matching `*-plugin` crate or in deliberately neutral primitive crates
under `packages/*-state` / `packages/*-runtime` when core also needs the
type. Public handwritten transport helpers such as `src/typed_client.rs`
and public handwritten request/response envelopes are also avoided once a
service is modeled in BPDL; callers use generated clients or
consuming-crate-private adapters.

Examples currently in tree:

- `plugins/sessions-plugin-api` + `plugins/sessions-plugin` (owns
  session lifecycle: list, create, kill, select).
- `plugins/contexts-plugin-api` + `plugins/contexts-plugin` (owns
  context state: list, create, select, close, current).
- `plugins/clients-plugin-api` + `plugins/clients-plugin` (owns
  per-client identity, selected session, follow state).
- `plugins/tabs-plugin-api` + `plugins/tabs-plugin` (owns pane /
  window / tab lifecycle; exposes state queries, commands, events).
- `plugins/decoration-plugin-api` + `plugins/decoration-plugin` (owns
  pane visual styling; depends on `tabs-plugin-api`).
- `plugins/pane-runtime-plugin-api` + `plugins/pane-runtime-plugin`
  (owns pane/session runtime orchestration, attach lifecycle, and
  attach-view queries — see "Pane-runtime ownership" below).
- `plugins/permissions-plugin` (owns role/permission policy).
- `plugins/cluster-plugin` (owns multi-session input broadcasting).

The cluster plugin runs bundled or as a dynamic library. Its consensus
driver, durable store worker, snapshot staging, reconcilers and watchers run
their tasks, timers and blocking work on plug-rt (`bmux_plugin_sdk::rt`), and
its commands and services await every host call and consensus wait instead
of bridging them with `block_in_place`. Every interface it serves is a
generated async provider (`provide_with_service_context`) that admits the
invocation by its own context first, and its cross-plugin calls take the
host's asynchronous route (`ServiceCallerDispatchClient::new_async`). Activation
and
deactivation run in `Plugin::activate`/`deactivate`: the host aborts the
activation's tasks first, then deactivation shuts the consensus node down.

#### Pane-runtime ownership

The pane-runtime-plugin is the sole owner of session/pane lifecycle,
pane mutation, and attach orchestration. It exposes four BPDL interfaces:

- **`pane-runtime-commands`** — `split-pane`, `launch-pane`,
  `focus-pane`, `resize-pane`, `close-pane`, `restart-pane`,
  `zoom-pane`, `pane-direct-input`, `new-session-with-runtime`,
  `kill-session-runtime`, `restore-session-runtime`. Each handler
  performs its own permission check through the sessions-plugin's
  `session-policy-state::check` typed service, runs the
  `SessionRuntimeManagerHandle` operation, and publishes the
  corresponding `Event::*` through the registered `WireEventSinkHandle`.
- **`pane-runtime-state`** — `list-panes` (session_id is optional;
  unset resolves via `FollowState::selected_session(caller_client_id)`)
  and `get-pane`.
- **`attach-runtime-commands`** — `attach-session`, `attach-context`,
  `attach-open`, `attach-input`, `attach-output`, `attach-set-viewport`,
  `detach`, `set-client-attach-policy`. The plugin owns attach-token
  issuance, runtime begin/end attach, `FollowState::attached_stream_session`,
  and per-client `attach_detach_allowed` policy.
- **`attach-runtime-state`** — `attach-layout-state`,
  `attach-snapshot-state`, `attach-pane-snapshot-state`,
  `attach-pane-output-batch`, `attach-pane-images` (serialized as
  JSON-encoded `Vec<AttachPaneImageDelta>`).

The plugin runs bundled or as a dynamic library. Its tasks, timers and
blocking work go through plug-rt (`bmux_plugin_sdk::rt`), and every wait a
call makes (a session's runtime starting, a split's shell starting, a
runtime shutting down, a program's exit) is awaited by the call's async
provider, never bridged with `block_in_place`. Session policy checks are
awaited too, including the re-check queued input makes before each write;
only an alternate-screen resize re-checks synchronously, under its
execution's capture order.

The 24+ former IPC variants (`Request::NewSession`, `KillSession`,
`ListSessions`, `ListPanes`, `SplitPane`, `LaunchPane`, `FocusPane`,
`ResizePane`, `ClosePane`, `RestartPane`, `ZoomPane`, `PaneDirectInput`,
`Attach`, `AttachContext`, `AttachOpen`, `AttachInput`, `AttachOutput`,
`AttachSetViewport`, `AttachLayout`, `AttachSnapshot`,
`AttachPaneSnapshot`, `AttachPaneOutputBatch`, `AttachPaneImages`,
`Detach`, `SetClientAttachPolicy`) have been deleted from
`bmux_ipc`. Reintroducing them is blocked by the
`session_lifecycle_ipc_variants_are_absent`,
`pane_mutation_ipc_variants_are_absent`, and
`attach_ipc_variants_are_absent` guardrails.

The attach-input fast path is preserved through
`BmuxClient::send_one_way_attach_input` (and its streaming
counterpart), which sends a fire-and-forget
`Request::InvokeService { operation: "attach-input", ... }` envelope
without waiting for the round-trip ack.

### Host runtime surface for plugins

Two traits live in `packages/plugin` and are implemented for the
three plugin context types (`NativeCommandContext`,
`NativeLifecycleContext`, `NativeServiceContext`) plus the long-lived
`TypedServiceCaller`:

- **`ServiceCaller`** — the generic dispatch primitive. Provides
  `call_service_raw`, `call_service`, and `execute_kernel_request`.
  Domain-agnostic: takes interface ids and operation names as opaque
  strings.
- **`HostRuntimeApi`** — generic convenience methods only. Covers
  `core_cli_command_run_path`, `plugin_command_run`, `storage_get`,
  `storage_set`, `log_write`, `recording_write_event`. No domain
  methods (`pane_*`, `session_*`, `context_*`, `current_client`)
  exist on this trait.

Plugins that want domain-level helpers own them locally. Foundational
plugins (sessions, contexts, clients, windows) reach core IPC through
`ServiceCaller::execute_kernel_request(bmux_ipc::Request::*)`.
Non-foundational plugins speak to foundational plugins through typed
BPDL services (`ServiceCaller::call_service`) or generated BPDL
clients. Private `domain_ipc` compatibility modules are not used; small
purpose-named local helpers are acceptable when they directly wrap
generated clients for one plugin's own workflow.

## Plugin-owned state

Foundational state types are owned by their respective plugin crates.
Each plugin's activation constructs its default state and keeps it on
the activated plugin instance, in either packaging mode:

```rust,ignore
use bmux_clients_plugin::FollowState;
use std::sync::{Arc, RwLock};

impl Plugin for ClientsPlugin {
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        *self.state.write()? = Some(Arc::new(RwLock::new(FollowState::default())));
        Ok(())
    }
}
```

Other plugins and the server never read that state in process: they call
the owning plugin's generated BPDL services, and the host reaches plugins
through its extension points (`bmux.host.lifecycle/v1` for startup and
shutdown work, `bmux.host.connections/v1` for connections). The neutral
crates (`packages/client-state`, `packages/context-state`,
`packages/session-state`) hold only reader/writer traits and persisted
snapshot forms.

This keeps a strict one-way dependency direction: plugin → core is
allowed, core → plugin is not.

Plugin-owned state type locations:

| Type                                        | Owner plugin             | Location                                                                                      |
| ------------------------------------------- | ------------------------ | --------------------------------------------------------------------------------------------- |
| `FollowState`                               | `clients-plugin`         | `plugins/clients-plugin/src/follow_state.rs`                                                  |
| `ContextState`                              | `contexts-plugin`        | `plugins/contexts-plugin/src/context_state.rs`                                                |
| `SessionManager`                            | `sessions-plugin`        | `plugins/sessions-plugin/src/session_manager.rs`                                              |
| `RecordingRuntime` + sink trait             | `recording-plugin`       | `plugins/recording-plugin/src/recording_runtime.rs` + `packages/recording-runtime/src/lib.rs` |
| `PerformanceCaptureSettings` + rate limiter | `performance-plugin`     | `packages/performance-state/src/lib.rs` + `plugins/performance-plugin-api/src/lib.rs`         |
| Catalog revision counter + snapshot         | `control-catalog-plugin` | `plugins/control-catalog-plugin/src/lib.rs`                                                   |

Concrete state types live in each plugin's impl crate. Stable wire
contracts live in matching `*-plugin-api` crates, while shared
reader/writer traits and support types live in neutral `packages/*-state`
or `packages/*-runtime` crates. The
"core must not depend on plugin impl crates" rule is enforced
uniformly by the `core_architecture_does_not_depend_on_plugins`
guardrail, which includes `packages/server` in its core-crate list.

The control-catalog plugin is a cross-cutting aggregator: it holds a
revision and reads sessions/contexts/bindings from the other plugins'
typed services on demand. It subscribes to `SessionEvent`,
`ContextEvent`, and `ClientEvent` on the plugin event bus and ticks
its revision whenever any of those domains change, emitting a typed
`CatalogEvent::Changed` on its own bus channel.

The server bridges that typed `CatalogEvent` into the existing
`bmux_ipc::Event::ControlCatalogChanged` wire event via a tokio task
spawned during `BmuxServer::run`, so cross-process attach UIs keep
receiving the same catalog-changed signal they did before the
migration.

Follow orchestration (client A mirrors client B's selected session)
lives entirely in `clients-plugin`. The typed `clients-commands:: set-following`
handler mutates plugin-owned `FollowState` directly,
dispatches `contexts-commands::select-context` and
`sessions-commands::reconcile-client-membership` to the other
foundational plugins, and emits typed `ClientEvent::{FollowStarted,
FollowStopped, FollowTargetChanged}` on the plugin event bus. The
server's `spawn_client_events_bridge` task maps those typed events to
the legacy wire `Event::{FollowStarted, FollowStopped, FollowTargetChanged}` for
cross-process subscribers, following the
same pattern as the control-catalog bridge.

`SessionRuntimeManager` (the heavier pane-runtime struct that owns
PTY handles, layout tree, and floating surfaces) is owned by
`pane-runtime-plugin`. Everything else reaches it through the plugin's
generated BPDL services; the server releases its panes at shutdown through
the plugin's `bmux.host.lifecycle/v1` contribution.

## Persistence

Snapshot persistence (save/restore across server restarts) is owned
by the `bmux.snapshot` plugin, bundled or a dynamic library. Core crates
never name the snapshot schema or the snapshot plugin: the server runs
plugins' host lifecycle steps (`bmux.host.lifecycle/v1`) generically, and
participants reach the snapshot plugin through its own extension point and
typed services.

### Combined envelope format

The on-disk format is a `CombinedSnapshotEnvelope` (defined in
`plugins/snapshot-plugin-api/src/envelope.rs`): a monotonic version,
a FNV-1a-64 checksum over the sections, and a `Vec<SectionV1>` where
each section is one participant's opaque payload plus its schema
metadata:

```text
CombinedSnapshotEnvelope {
  version: 1,
  checksum: u64,
  sections: Vec<SectionV1 { id: String, version: u32, bytes: Vec<u8> }>,
}
```

The file lives at
`paths.data_dir/runtime/bmux-snapshot-v1.json`. The filename is
versioned (`v1`) so the envelope format never silently overwrites a
legacy monolithic `server-snapshot-v2.json`.

### Participants

Each participant implements \[`bmux_plugin_sdk::StatefulPlugin`\], keeps
its handle in a `bmux_snapshot_runtime::OwnParticipants`, and contributes
its id to the snapshot plugin's participant extension point
(`bmux.snapshot.participant/v1`), served with
`bmux_snapshot_runtime::serve_own_participants!`. The snapshot plugin
reads the contributions through its owned-extensions port
(`bmux_plugin::owned_extensions`), in either packaging mode:

| Participant id                   | Owner                 | Payload type             |
| -------------------------------- | --------------------- | ------------------------ |
| `bmux.clients/follow-state`      | `clients-plugin`      | `FollowStateSnapshot`    |
| `bmux.contexts/context-state`    | `contexts-plugin`     | `ContextStateSnapshot`   |
| `bmux.sessions/session-manager`  | `sessions-plugin`     | `SessionManagerSnapshot` |
| `bmux.pane_runtime/pane-runtime` | `pane-runtime-plugin` | `PaneRuntimeSnapshotV1`  |
| `bmux.workspaces/catalog`        | `workspaces-plugin`   | workspace records        |
| `bmux.tabs/arrangements`         | `tabs-plugin`         | arrangement state        |
| `bmux.tabs/personal-views`       | `tabs-plugin`         | personal view documents  |

Each participant serializes its own section independently (serde-JSON
inside the opaque `bytes` field). Sections are validated and routed back
by `id` on restore, in dependency order. Sections of plugins that are not loaded
are logged + skipped; sections whose restore fails are counted as failures but
never abort the rest of the restore. A session whose record cannot be read is
taken out of every section first, and counts as a failure too. A participant restores what it can of its section and
fails with what it left out (the pane runtime: each session it could not
restore). The orchestrator then keeps a copy of the source beside it
(`bmux-snapshot-v1.unrestored-<checksum>.json`), reports what was left out to
whoever attaches first, and goes on saving. It keeps a copy for skipped sections
too, without calling the restore failed. A copy with a
session that does not run after the restore stays until the user removes it. Of
those without one (`….leftover-<time>-<checksum>.json`), the five newest are kept,
and the one the current status names. A managed target's copy is a catalog that
holds only that target's entry.

Without that copy, or when the source cannot be read at all, writes stay blocked
so that nothing replaces the source. A copy that failed is tried again until it
works, at least every 10 seconds while there is a change to save. The next save a
user asks for, and the final one, goes on if the source was moved away. A source that
was never restored, because it could not be read or the restore was abandoned, is
replaced only by a save a user asks for: the final save leaves it for the next
start, and writes the sessions that run to `….running-<time>.json`.

Sections are collected one after another, so a session can start or end in
between. The orchestrator compares the sections that name sessions, collects
again when they disagree, and leaves a session that is still only in some of
them out of all of them, as it does a context whose session is in none.

What belongs to a connected client (its selection, follow, session
membership) is neither saved nor restored: a client id names one connection,
which ends with the server. Files of older versions still list such clients;
a restore drops them and keeps the state of clients connected now. A
floating pane that only the client that opened it sees is restored without an
owner: the next client that attaches to its session gets it.

### Orchestrator and lifecycle

`BmuxSnapshotOrchestrator` in `plugins/snapshot-plugin/src/orchestrator.rs`
persists to `<data dir>/runtime/bmux-snapshot-v1.json` (or a managed
target's entry in the shared catalog beside it) with an fsynced atomic
replace on the host's blocking pool. One lifecycle lock serializes
collection, replacement and finalization.

- Participants that change saved state report it with the typed
  `snapshot-changes-v1` `mark-dirty` command (coalesced on their side by
  `bmux_plugin::coalesced_report::CoalescedReport`). A plugin that keeps its
  state in a `bmux_snapshot_runtime::SavedState` reports every write that
  changes the part it saves without saying so at each one. A plug-rt task saves
  once a change has settled for `debounce-ms` (1000 by default), or after ten
  windows if changes never pause. A removal (`snapshot-removals-v1`
  `mark-removed`, for a closed tab, session or pane, and for the end of a command
  that is saved as running) is saved in a moment: it would come back, its command
  running again, if the server were killed before.
  A save takes the mark before it collects the
  sections, so a change meanwhile leads to another save, and sets it again if it
  fails.
- A restore a user asks for (`bmux server restore --yes`) only adds what is
  missing, after what is there. What runs or was made since the save stays as it
  is: sessions and their contexts, workspaces, the places of tabs, personal views.
  It is refused, before it changes anything, when a participant rejects its
  section. It keeps saves waiting until it is done. After one that failed or was
  abandoned, nothing is saved before a copy of the file it read is kept. Whoever
  asked for it may leave: it goes on, for 30 seconds at most if it hangs.
- At startup, workspaces, places and personal views are added in the same way to
  those in the plugins' own storage.
- The plugin's host lifecycle startup step restores the saved file after
  every plugin is active and before the server reports ready; participant
  restores are admitted only during that step.
- When a signal asks the server to stop, the host first sends plugins that
  subscribe to it the event `bmux.core/server_stop_requested`, whose payload has
  the signal's time as `requested_at_epoch_ms`. The signal may have reached what
  the server runs as well: the pane runtime keeps the commands of panes from
  then on, and those that ended in the second before.
- Its persist-phase shutdown step quiesces every participant and saves the
  final snapshot, then seals writes; participant quiesce is admitted only
  during that step.

Settings: `[plugins.settings."bmux.snapshot"]` `enabled` (default true;
`behavior.restore_last_layout = false` implies `enabled = false`) and
`debounce-ms`. A managed server names its exact target with
`BMUX_MANAGED_TARGET_ID` and `BMUX_MANAGED_TARGET_IDENTITY`.

### Offline path (`offline_kill_sessions`)

When the server is not running, `bmux kill-all-sessions` still needs to
prune the tabs from the persisted snapshot so
they don't resurrect on the next server start. The
`bmux_snapshot_plugin_api::offline_snapshot::offline_kill_sessions`
utility handles this path — it reads the combined envelope,
decodes each relevant section through the matching neutral primitive
crate (`SessionManagerSnapshot` from `bmux_session_state`,
`ContextStateSnapshot` from `bmux_context_state`,
`FollowStateSnapshot` from `bmux_client_state`, pane-runtime via
`serde_json::Value` since its schema is plugin-owned), mutates
the in-memory structures, rebuilds the envelope checksum, and writes
atomically.

A file-level `.lock` sidecar (acquired via `O_CREATE|O_EXCL` with 3s
timeout + 50ms retry backoff) serializes concurrent mutations.

### Boundary properties

The persistence boundary is closed:

- `packages/server` carries no snapshot types or dependency on
  `bmux_snapshot_runtime`; it runs plugins' startup and shutdown steps
  generically.
- `packages/server/src/persistence.rs` does not exist; the whole
  legacy `SnapshotV4` + `SnapshotManager` pipeline was deleted.
- The CLI bootstrap has no snapshot special case: the plugin configures
  itself from its settings and the host's data directory.
- Plugin-api crates own the wire format (envelope + sections), the
  participant point and the offline utility. The plugin impl crate owns
  the orchestrator, the debounce task and the atomic file I/O.

Enforced at test time by architecture guardrails
(`server_does_not_define_snapshot_schema`, `snapshot_plugin_exists`,
`state_plugins_implement_stateful_plugin`,
`pane_runtime_plugin_implements_stateful`).

## Interaction patterns

Plugins interact through four typed patterns, all declared in BPDL:

1. **Query** (`query`): synchronous read-only lookup. E.g.
   `WindowsState::pane_state(id) -> PaneState?`.
2. **Command** (`command`): write / mutating call. May fail with a
   typed error. E.g. `WindowsCommands::focus_pane(id) -> result<unit, focus-error>`.
3. **Event** (`events`): pub/sub stream with per-interface ordering.
   Publishers emit typed events; subscribers receive them via the
   plugin host's event bus.
4. **Future**: resources (long-lived typed handles), richer streams.

Under the hood, calls travel via the existing `ServiceRequest` /
`ServiceResponse` envelope in the plugin host. Typed dispatch
(`bmux_plugin_sdk::typed_dispatch`) wraps that envelope with
type-erased handles that generated client/server stubs downcast to the
interface trait.

### Event bus

In-process event delivery goes through `bmux_plugin::EventBus`, a
`PluginEventKind`-keyed typemap of
`tokio::sync::broadcast::Sender<Arc<dyn Any + Send + Sync>>`. Each
plugin that emits events calls `register_channel::<E>()` in its
`activate` callback; publishers then call `emit::<E>(event)` and
subscribers call `subscribe::<E>()` to receive an untagged
`Receiver<Arc<E>>`. Zero-serialization fanout is used for in-process
subscribers; cross-process subscribers bridge through the existing
`bmux_ipc::Event` stream.

There is no process-wide bus. The host owns one root bus and registers
`bmux_plugin::event_bus_activation_binder` on each in-process plugin
execution, which offers every activation its own view
(`EventBus::scoped`). A plugin takes it while activating:

```rust
fn activate(&mut self, context: NativeLifecycleContext) -> Result<i32, PluginCommandError> {
    self.events = bmux_plugin::activation_event_bus(&context); // Option<Arc<EventBus>>
    if let Some(bus) = &self.events {
        bus.register_channel::<MyEvent>(my_events::EVENT_KIND);
    }
    Ok(EXIT_OK)
}
```

`PluginInstance` implementors call
`bmux_plugin::take_activation_event_bus(&context.capabilities)`. A view
shares the root's channels but owns the channels registered through it:
they are removed when the view drops or its activation scope closes, and
every operation through a closed view fails with `EventBusError::Closed`.
Keep the view in plugin instance state and pass it to the code that
publishes or subscribes; never cache a bus in a `static`. A dynamically
loaded artifact receives the same view as a remote `EventBus` over its
instance's plug-rt event port, so the code above is identical in both
packaging modes: registrations are made on the host and owned by the
activation, and typed values cross serialized. A host that bound no bus
(a standalone `bmux plugin run`, say) gives a dynamic artifact no view, just
as a bundled plugin receives none: the guest asks the host whether its scope
has an event port before building the remote view. Every payload type is an
`EventPayload` (BPDL generates the impl for every declared type) whose
schema identity the host checks on each typed registration, publication
and subscription; a mismatch is an `EventBusError::PayloadTypeMismatch`,
never a guess from the JSON's shape. Channels with a binary wire format
carry `bmux_plugin_sdk::EventBytes`.

### Host events

The host delivers its own events (`bmux.core/server_starting`,
`server_started`, `server_stopping`, and what the server reports) to every
plugin that subscribes to them. Each plugin instance has its own queue: it
gets its events in order, one at a time, whatever the other plugins do. A
plugin that is more than 256 events behind misses the oldest ones.

A plugin that missed events is told so by the event `bmux.core/events_missed`,
whose payload has `count`: how many, at most, that concern it. A count of 0
means that no event was lost, but what plugins may keep was replaced as a whole. It comes where
the events are missing, whatever kinds the plugin subscribes to, and several
gaps in a row are one event. It means: read again whatever you keep, such as a
list built from earlier events. The changes that were lost are then in what is
read, and later ones follow as events, of which some may repeat what was read.
In Rust, `on_events_missed` handles it (its documentation has an example).

`server_started` comes after the startup steps of all plugins, so what they
restored from saved state is there: read what you keep when you hear it. No
event tells of each restored thing, such as a session, and `session_created`
means a new one. No client was served before it. A plugin that starts or is
replaced later hears `server_starting` and `server_started` as well, so it needs
nothing else to find what is there already (`examples/live-plugin` does this).
Startup steps that take longer than 60 seconds do not keep it back; the plugins
then get `events_missed` with a `count` of 0 once the steps are done.

They get the same after a restore while the server runs, once for each. A bundled
plugin that replaces state others may keep says so with the host's service
`host-events-commands`, `state-replaced` (capability `bmux.events.manage`): the
host tells every plugin that handles host events. An installed plugin may not
call it.

A starting host, and a stopping one, waits up to 5 seconds for the plugins to
handle its event. A plugin that fails or takes longer is named in
the log, and the host goes on.

## Context model (canonical)

`Context` is the generic, attachable execution resource in core.

### What a context represents

A context is not a session and not a window by definition. It is a
composable workspace primitive that can back many plugin concepts
(windows, tabs, views, workspaces, etc.).

Each context owns at least:

- pane tree/layout
- focused pane
- attach routing target
- per-context runtime/view state

### Identity and sharing

- `ContextId` is globally unique (UUID).
- Contexts are shareable across plugins.
- Core does not hardcode one plugin as owner of contexts.

### Attributes

Contexts include `attributes: map<string,string>` for plugin
coordination and metadata.

Attributes are for discovery/coordination hints, not direct security
policy decisions.

Recommended naming:

- `core.*` reserved for core-defined keys
- `<plugin_id>.*` for plugin-defined keys

### Session relationship

- Contexts are not always scoped to sessions.
- Core should support contexts as first-class resources without
  mandatory session ownership.
- Session behavior may itself become plugin-owned in the future.

### Activation and close semantics

- On close of the active context, select the most-recent-active
  context (MRU).
- `ContextClose` supports `force`.

### Plugin API direction

Expose context operations through the contexts plugin's BPDL services
(`contexts-state`, `contexts-commands`, and `contexts-events`). Core
does not advertise context host-service convenience interfaces.

### Command outcome contract

Plugin command execution should support a generic outcome contract
(for keybinding/runtime flows), including selecting a target context
after command success.

This enables behavior like `ctrl-a c` to create and immediately switch
to a newly created context without embedding windows-domain logic in
core runtime.

Plugins record outcome metadata with
`bmux_plugin_sdk::record_command_outcome_metadata` (for example
`COMMAND_OUTCOME_STATUS_MESSAGE_KEY` for the attach status line). The metadata
is part of the returned value: `CommandOutcome` carries the exit code, error
text and a generic metadata map, and the shared ABI returns it as data for
statically bundled and dynamically loaded packaging alike. A synchronous
command body is wrapped in `CommandOutcome::capture(|| ...)`, which brackets
the recording in the plugin's own SDK copy and returns the map with the
outcome; an async command records through `Call::record_outcome`. There is
no exported "take last outcome" symbol and no
cross-call thread-local slot. Keys are host-interpreted; the SDK attaches no
domain meaning to them.

### Tab-bar contributions from plugins

Plugins add right-side tab-bar status modules and attach toasts through the
typed `bmux.tab_bar` services in `bmux_tab_bar_plugin_api` (`status-items`,
`status-items-state`, `notifications`). Only serialized BPDL payloads cross
the plugin boundary, and the calls go through the plugin's explicitly bound
host services (see
[Calling services from plugins](#calling-services-from-plugins)). Items are
namespaced by the caller id the host authenticated. See
[`plugins/tab-bar-plugin/README.md`](../plugins/tab-bar-plugin/README.md#plugin-contributions).

### Calling services from plugins

Statically bundled and dynamically loaded plugins share one author API and
one dispatch contract. A plugin never reaches other plugins through a
registry of its own (a dynamic plugin's linked runtime copy has none, and
none is consulted): every service call goes through the
`PluginHostServices` the host bound for the current scope, and the host
dispatches it with its own registries. The static path is only a faster
transport for the same contract and the same authorization.

1. **Bound per scope, passed explicitly.** The host admits an
   `InvocationScope` (a command, a service invocation, a lifecycle hook) or
   an `ActivationScope` and binds `PluginHostServices` to it. Authors receive
   it in `PluginCallContext::host_services` and on the native contexts
   (`host_service_port`); `bmux_plugin::ServiceCaller` is implemented for
   `PluginHostServices` itself, so it can be handed to typed BPDL clients
   (`ServiceCallerDispatchClient`). Across the dynamic ABI only opaque
   handles and serialized bytes travel, never Rust objects or futures.
   There are no ambient or thread-local authority routes and no opt-in
   relay export: if a scope has no bound services, the call fails.
2. **Identity comes from the admitted scope.** Every host dispatcher checks
   that the invocation belongs to the instance it was bound to, and the
   host bound that instance to the plugin declaration it selected and
   loaded. That declaration supplies the caller id and the declared
   capabilities (required, optional and provided); nothing the plugin sends
   can change them. Inside the server process the selected dispatch runs
   in-process as that plugin. When a command runs in a CLI process (for
   example `bmux plugin run <id> ...`), its calls travel on the command's
   selected connection as `Request::InvokeServiceAsPlugin` carrying that
   host-derived id, but only to servers that negotiated
   `core.service_invocation.caller_plugin.v1`; other servers get the plain
   `InvokeService`, which they attribute to the host. `bmux.core` is used
   only for calls the host itself originates (the CLI, attach, server
   internals).

Scopes and lifetimes:

| Bound services                                | Valid for                                                                                       |
| --------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| activation (`activate`'s `host_service_port`) | from `activate` until deactivation begins; each call mints a fresh invocation of the activation |
| `deactivate`                                  | the `deactivate` call                                                                           |
| command                                       | the command invocation                                                                          |
| service (provider side)                       | the service invocation, as the provider's own id                                                |

A plugin hands its activation services to its own background work
explicitly (see `examples/native-plugin`); those calls are attributed to the
plugin as well. Deactivation closes the activation scope before the author's
`deactivate` hook runs, so retained activation services fail closed from
then on even though the plugin still holds them. Calls during `activate`
work too: the server routes every declared provider before activating
plugins, so a call reaches any provider that is already active, and a provider
that is not active yet rejects it (nothing is queued or replayed).

Note that a command run in a CLI process executes in a fresh command-scoped
instance whose `activate` and `deactivate` hooks run around the command.
State a plugin publishes for the whole plugin id (for example tab-bar items)
is shared with the server's long-lived activation, so `deactivate` must not
blindly tear it down.

Security properties:

- A plugin cannot claim another identity. The host never reads a caller id
  from plugin data, and plugin kernel requests asserting one
  (`InvokeServiceAsPlugin`) are rejected on every kernel route, including the
  legacy host kernel bridge. Bridge requests never carry plugin attribution.
- A provider dispatch runs under the provider's own bound services, never its
  caller's.
- Capability checks run on the host against the selected declaration, so
  editing the plugin's copy of its context grants nothing.
- Servers honor `InvokeServiceAsPlugin` attribution only from same-user local
  streams, which are already inside the host trust boundary (they can run
  `bmux plugin run <id> ...` themselves). Admitted (remote) streams may send
  it, but the attribution is dropped and the call is treated as a plain
  host-attributed request.
- These guarantees cover the plugin API. Native plugin code runs in-process
  with the user's privileges, so they are not a sandbox against plugin code
  that bypasses the API (for example by opening its own socket connection).

Compatibility: a plugin library works with every bmux that has the plugin
interface it was built with (`PLUGIN_INTERFACE`), whatever the versions of
either; a plugin declared `exact-host` works only with its own build. Libraries
from before the interface was recorded count as made for one build. In them,
the former opt-in relay export, the unbound "legacy bridge" downgrade and the
`bmux_plugin_take_command_outcome_v1` export are gone. Dynamic artifacts
advertise callback authority in their shared descriptor so the host can bind
each lifecycle hook's services to its admitted scope; an artifact that does
not is refused at activation instead of running with unbound services.

## Scene and rendering

Each surface in the scene (`bmux_ipc::AttachSurface`) carries:

- `rect` — outer bounds.
- `content_rect` — the PTY interior (authoritative; renderer, PTY
  sizer, image compositor, and mouse hit-tester all read this field).
- `interactive_regions` — named sub-rectangles owned by a plugin that
  route mouse events back to the declaring plugin.

Today the server's scene producer emits a default 1-cell ASCII border
geometry matching what the core renderer paints. When the decoration
plugin's scene-layout integration ships, the decoration plugin will
publish the `content_rect` and `interactive_regions` for each surface
via the layout protocol, and the server will compose those
contributions instead of applying the default geometry.

## Mouse dispatch (architecture)

Core's mouse handling is a pure hit-test → event emitter:

1. Hit-test identifies the topmost `AttachSurface` containing the
   click.
2. If the click is inside `content_rect`, core encodes the click in
   the pane's mouse protocol and forwards the bytes to the PTY.
3. If the click is inside an `interactive_region`, core emits a
   `SurfaceRegionClicked` plugin event targeting the region's
   `owning_plugin_id`. The owning plugin's subscribers react. (This
   path is scaffolded — the event stream carries the required data —
   and will be wired into full region-click dispatch in a follow-up.)

Coordinate translation uses `content_rect` so that clicks at the
visual top-left content cell encode as pane-local `(1, 1)` regardless
of the thickness or style of the surrounding decoration.

## Mouse gestures (config)

Mouse gestures can trigger built-in runtime actions or plugin commands
through `behavior.mouse.gesture_actions`.

```toml
[behavior.mouse]
enabled = true
# OSC 22 pointer feedback on supported hosts, independent of mouse capture.
pointer_shapes = true
focus_on_click = true
click_propagation = "focus_and_forward"
focus_on_hover = false
# 0 = immediate/event-based focus; set >0 to require hover dwell before focusing.
hover_delay_ms = 0
scroll_scrollback = true
# auto = terminal-like: forward to mouse-aware panes, otherwise use bmux scrollback.
# Explicit alternatives: forward_only, scrollback_only, forward_and_scrollback.
wheel_propagation = "auto"
scroll_lines_per_tick = 3
exit_scrollback_on_bottom = true
# Alternate-screen panes that did not request mouse tracking (less, man) get cursor keys,
# unless they turned mode 1007 off. Alternatives: ignore, forward_only, scrollback_only.
alternate_screen_wheel = "cursor_keys"
# Mouse selection release behavior: select, copy, copy_and_exit, or auto: copy in a
# terminal, select in a bterm window (which has a key that copies).
selection_release = "auto"

[behavior.mouse.gesture_actions]
click_left = "plugin:bmux.tabs:new-tab"
hover_focus = "focus_next_pane"
scroll_up = "scroll_up_line"
scroll_down = "scroll_down_line"
```

Supported gesture keys in current core runtime:

- `click_left`
- `hover_focus`
- `scroll_up`
- `scroll_down`

When terminal mouse capture is enabled, bmux owns mouse selection for regular
shell output. Host-terminal native selection usually remains available through
the terminal's bypass modifier (commonly Shift-drag), matching tmux/zellij-style
mouse behavior.

## Permissions and policy

- Enforcement is config/policy-file driven and non-interactive for now.
- No interactive permission prompts at this stage (may be added later).
- Policy actions should be explicit, no aliases.

Examples of explicit action style:

- `context.create`
- `context.select`
- `context.close`
- `context.list`

## Windows plugin mapping

Windows is a plugin UX/domain concept. It should map to generic
contexts rather than forcing core windows types.

Expected behavior:

- `new-tab` creates a context
- `switch/next/prev/last-tab` select contexts
- `kill-tab` closes a context
- `ctrl-a c` immediately switches attach context to the newly created
  context

## Core defaults when plugins are missing

Per AGENTS.md:

- **Tabs plugin missing**: baseline single-terminal attach / session
  / pane flow still works. Core falls back to painting a default
  1-cell border in the renderer
  (`packages/attach_pipeline/src/render.rs`).
- **Permissions plugin missing**: permissive single-user behavior.
- **Decoration plugin missing**: surfaces render with
  `content_rect == rect - 1 on each side` and the renderer paints the
  default ASCII border. A follow-up will let the scene producer emit
  `content_rect == rect` (no chrome) when no decoration plugin is
  present, and have the renderer no-op on border painting.

## Writing a plugin

See [`bpdl-spec.md`](./bpdl-spec.md) for full BPDL grammar and
semantics.

Minimal shape:

1. **Write your BPDL schema** (`bpdl/my-plugin.bpdl`):

   ```bpdl
   plugin my.example version 1;

   interface my-state {
       query hello(name: string) -> string;
   }
   ```

2. **Create the API crate** (`my-plugin-api/src/lib.rs`):

   ```rust
   bmux_plugin_schema_macros::schema!("bpdl/my-plugin.bpdl");
   ```

3. **Create the impl crate** (`my-plugin/src/lib.rs`):

   ```rust
   use my_plugin_api::my_state::MyState;

   pub struct MyPlugin;

   impl MyState for MyPlugin {
       fn hello(&self, name: String) -> Pin<Box<dyn Future<...>>> {
           Box::pin(async move { format!("hello {name}") })
       }
   }
   ```

4. **Register with the host** (via the existing plugin-sdk registration
   macros). Consumers import `my_plugin_api` and use the trait
   generically.

See the windows and decoration plugins for reference.

### Plugin manifests come from BPDL

The package BPDL is the plugin's whole manifest; there is no hand-written
`plugin.toml` for a Rust plugin. Its `world` declares services, capabilities,
features (`provide feature`), ready signals (`provide signal`), plugin
dependencies (`require plugin`), event publications (`publish`) and
subscriptions (`subscribe`); a `component { ... }` block declares the display
name, roles, execution class, ABI ranges and the `bundled-only` packaging
constraint; `cli-command`, `cli-help`, `cli-shared-namespace` and
`keybinding` declare the CLI surface and default bindings. CLI ownership
(`owns_namespaces`/`owns_paths`) is derived from the command paths, and the
version is the implementing crate's Cargo version.

`schema! { ..., manifest: true }` (package in the plugin crate) or
`plugin_manifest! { package: ... }` (package in the `-api` contract crate)
generates `PLUGIN_MANIFEST` at compile time. Bundled registration, dynamic
artifacts (`scripts/package-plugin.py` embeds it and publishes it as the
installed sidecar `plugin.toml`, with installation-local `entry` and
`artifact_sha256`), `bmux plugin rebuild` (component roles, selectors) and
the tests (`bmux_plugin_schema::workspace`) all read that generated
manifest. Only interpreter (process) plugins without a Rust crate keep a
hand-written deployment manifest.

A packaged library carries its metadata (descriptor version and capabilities,
identity, roles and the generated manifest) in a dedicated object-file section
(`.bmux_plugin` on ELF, `__DATA,__bmux_plugin` on Mach-O, `.bmuxplg` on PE).
The metadata is produced by plugin code, so the packager evaluates it once per
build (`bmux-plugin-artifact observe`, compiled by the plugin's own toolchain)
and the SDK compiles it into the record. Install, discovery and
`--declaration-of` read it with `bmux-plugin-artifact inspect`
(`packages/plugin-artifact`) without loading the library, so packaging never
depends on the packaging interpreter's C library matching the plugin's.

## Guardrails and validation

The `packages/cli/tests/architecture_guardrails.rs` file contains
string-matching tests that fail if forbidden markers appear in the
core crates. The current invariants include:

- `runtime_production_code_is_domain_agnostic` — CLI runtime files
  reference only generic service/plugin APIs.
- `core_packages_do_not_reference_domain_plugin_markers` — core
  crates (`server`, `client`, `session/models`, `event`, `event/models`)
  don't reference windows/permissions interface ids or legacy IPC
  request variants.
- `plugin_production_code_uses_generic_host_api_only` — bundled
  plugins reach core via `ServiceCaller::execute_kernel_request` or
  plugin-api crates, not raw IPC.
- `event_core_crate_has_no_domain_event_types` — the `packages/event`
  crates carry no `SessionEvent`/`PaneEvent`/`ClientEvent`/`InputEvent`
  enums or helper constructors.
- `event_models_crate_has_no_domain_dependencies` — `bmux_event_models`
  never depends on `bmux_session_models` or `bmux_terminal_models`.
- `client_core_crate_has_no_domain_convenience_methods` — the IPC
  client library exposes no `new_session`/`list_contexts`/`split_pane`/
  etc. convenience methods; callers route through
  `BmuxClient::invoke_service_raw` with typed plugin-api payloads.
- `cli_crate_does_not_reexport_domain_types` — `packages/cli/src/lib.rs`
  doesn't re-export `SessionId`/`SessionManager`/`TerminalInstance`/etc.
- `bmux_umbrella_has_no_domain_reexports` — the top-level `bmux` crate
  re-exports only domain-agnostic building blocks.
- `plugin_manifests_are_generated_from_bpdl_only` — no Rust plugin crate
  carries a hand-written `plugin.toml` or reads one; manifest settings live
  in BPDL.
- `session_models_is_minimal` — `packages/session/models` carries
  only the minimum types the server still needs (`SessionId`,
  `ClientId`, `Session`, `SessionInfo`). Dead types (`LayoutError`,
  `PaneError`, `ClientError`, `ClientInfo`, `SessionError`, `PaneId`)
  are deleted and can't be reintroduced.

When adding functionality, new guardrail tests should be added to
lock in any new structural invariants the change establishes.

- Required validation for runtime/code changes follows `AGENTS.md`.

## Routing policy (config)

Command ownership requirements are host-policy driven, not hardcoded
by plugin ID.

```toml
[plugins.routing]
conflict_mode = "fail_startup"

[[plugins.routing.required_namespaces]]
namespace = "plugin"

[[plugins.routing.required_paths]]
path = ["terminal", "doctor"]
```

Claims may optionally pin ownership to a specific plugin:

```toml
[[plugins.routing.required_namespaces]]
namespace = "playbook"
owner = "example.playbook"
```

Resolution behavior is deterministic:

- exact path claim takes precedence over namespace claim
- conflicting plugin claims fail startup
- unmet required claims fail startup

## Compatibility policy

- Pre-baseline plugin command bridge behavior is intentionally
  unsupported (clean break).
- Current baseline is versioned and explicit:
  - capability: `bmux.commands`
  - service interface: `cli-command/v1`
  - operation: `run_path`
  - bridge protocol marker: `BMUXCMD1`
  - bridge protocol version: `1`
- Future compatibility changes should be additive:
  - add `.../v2` interfaces or operations, do not mutate `v1`
    semantics silently
  - negotiate by advertised capabilities/interfaces before selecting
    newer versions
  - keep compatibility seams in shared constants/helpers rather than
    ad-hoc call sites

## Accepted direction: asynchronous service routing

Background caller-process work needs an explicitly negotiated, versioned generic
asynchronous service handle captured in its command context. This direction was
approved to repair service calls that outlive the synchronous command
invocation.
The bundled in-process command path implements version 1 through
`enter_async_command_route` and `capture_async_command_route`. The host
captures the route installed on the issuing thread when the command call
begins and carries it on the invocation's callback binding, so the command's
callback entries (a blocking body, or `cx.blocking_entered` inside an async
command body, which holds its entry as a host task) see it on whichever
thread they run. Capture must occur inside such an entry before spawning; the
captured
handle survives scope exit.
Unsupported versions and absent routes fail explicitly. Dynamic-plugin wire
negotiation is not implemented by this in-process capture mechanism.

The handle must retain its original invoking transport and authority, use
bounded
requests and responses, and close permanently when that attachment ends. Old
tasks
must never acquire a later attachment's route. Closed or unsupported handles
return
explicit errors; they do not fall back to fresh connections. The attach loop
must
continue servicing input, presentation, and requests while plugin work is
pending.

The existing native bridge representation and semantics remain unchanged. Hosts
advertise the new version before plugins select it. Generated BPDL clients
remain
the modeled service interface; this mechanism adds no domain operations to
`HostRuntimeApi`. Host-side checks bind the handle to the issuing context and
its
permitted services rather than trusting caller-supplied identity.

Acceptance requires coverage of task migration and command return, cancellation,
detach and reattach isolation, bounded backpressure, unsupported versions, and a
live picker preview/cancel/confirm workflow using the original attachment route.

## Process runtime protocol v1

`runtime = "process"` plugins communicate with BMUX over framed stdio
messages.

- transport marker: `BMUXPRC1`
- frame layout: `<magic><u32_be_payload_len><payload_bytes>`
- payload encoding: service codec message
  (`encode_service_message` / `decode_service_message`): typed-stable
  `bmux_codec`, the only encoding the host reads; responses echo the
  request's `invocation_id`. `packages/plugin-ui-python/bmux_ui/codec.py` and
  the Node and Python examples encode it by hand.
- protocol version field in request/response envelopes: `1`

Environment passed to the process runtime:

- `BMUX_PLUGIN_RUNTIME_PROTOCOL=stdio-v1`
- `BMUX_PLUGIN_ID=<plugin-id>`
- `BMUX_PLUGIN_RUNTIME_PERSISTENT_WORKER=1` (only when
  `process_persistent_worker = true`)

Process runtime manifest knobs:

- `entry` - process command/path to execute
- `entry_args` - default process arguments
- `process_persistent_worker = true|false` - optional worker mode
  (reuse one process for multiple invocations)
- `process_protocol = 1|2` - the protocol it speaks; see
  [v2](#process-runtime-protocol-v2)

Runtime behavior and constraints:

- `stdout` is reserved for framed protocol responses only.
- non-protocol diagnostics should be written to `stderr`.
- host enforces a process timeout (default 30000ms).
- timeout may be overridden with `BMUX_PROCESS_PLUGIN_TIMEOUT_MS`.
- if a process exits without framed `stdout`, host treats it as
  unsupported for framed operations.
- a plugin is active only when it answers its activation with status 0. One
  that answers otherwise, crashes or misses the timeout is left out, with the
  plugins that require it: the log says why, and the host starts without them.
- an error or another status than 0 in answer to an event is logged as a
  failure to handle it. A plugin without use for an event answers it with
  status 0 or none.

A persistent worker (`process_persistent_worker = true`) also has to know:

- It gets one request at a time. Its answer must carry the request's
  `invocation_id`; one with another id is dropped.
- Reading a request and answering it share the timeout. A worker that misses
  it is killed, and the request fails.
- A request is repeated only when the worker did not get all of it, so a
  command that crashes its worker or times out does not run twice.
- A worker that ends is started again, at once and after repeated failures
  with a growing delay of up to 30 seconds, until its plugin is deactivated.
  Each new process gets the activation request (`bmux_plugin_activate_v1`)
  first: that is where a plugin publishes what it shows.
- Its `stderr` goes to the server's log line by line (level `info`), and the
  latest lines are part of the error when a request fails.
- When its plugin stops, it has a second to answer the request it is busy
  with. Then it is killed, without its deactivation.

Examples:

- `examples/process-plugin-node/`
- `examples/process-plugin-python/`
- `examples/process-plugin-python-ui/` (a long-running process drawing attach
  UI with the Python SDK)

These examples focus on frame transport and process lifecycle behavior
and emit BMUX service-codec-compatible response payloads.

Troubleshooting:

- error: `missing BMUXPRC1 frame prefix`
  - cause: process emitted non-protocol bytes to stdout
  - fix: write diagnostics to stderr only; keep stdout framed
    responses only
- error: `truncated frame header` or `truncated payload`
  - cause: incomplete write to stdout
  - fix: write a single complete frame and flush stdout before exit
- error: process entry is not executable
  - cause: entry path exists but lacks execute permissions
  - fix: `chmod +x <entry>` (or use a launch command like `python3`
    with script args)
- error: process plugin timed out
  - cause: process did not return in time
  - fix: optimize startup/handler path or increase
    `BMUX_PROCESS_PLUGIN_TIMEOUT_MS`

Versioning policy for process runtime mirrors other plugin
compatibility rules:

- keep `v1` semantics stable once published
- a plugin names the version it speaks (`process_protocol`, 1 without it); a
  host refuses a version it does not have, and one from before v2 starts every
  plugin with v1
- frames, their variants and fields are only appended to within a version

## Process runtime protocol v2

With `process_protocol = 2` in its manifest (and `process_persistent_worker =
true`, which it needs), a process plugin asks its host as well as answering it,
and serves checked contracts, streams included. Everything above about starting,
activating, replacing and stopping a worker holds here too. A plugin without the
key speaks v1, which has not changed. In Python, use `bmux_plugin`
([Plugins in Python](plugin-author-api.md#plugins-in-python)); the frames are
defined in `packages/plugin-sdk/src/process_runtime_v2.rs`.

- `BMUX_PLUGIN_RUNTIME_PROTOCOL=stdio-v2`, transport marker `BMUXPRC2`, the
  frame layout and encoding of v1, `protocol_version` `2` in the envelopes.
- Every frame names the invocation or the call it belongs to, so several run at
  a time. An invocation that waits for the host keeps no other from being
  served: a call may lead back to the plugin that made it.

| From the host                            | Meaning                                                |
| ---------------------------------------- | ------------------------------------------------------ |
| `Invoke { request, streaming }`          | a request of v1, and whether its caller takes events   |
| `HostAnswer { call, response }`          | the answer to a call of the plugin                     |
| `HostEvent { call, payload }`            | an event of its streaming call                         |
| `Cancel { invocation_id }`               | nobody waits for this any more; answer it all the same |
| `Credit { invocation_id, frames }`       | the caller can take this many more events              |

| From the plugin                          | Meaning                                                |
| ---------------------------------------- | ------------------------------------------------------ |
| `Answer(response)`                       | a response of v1, or a publication                     |
| `HostCall(call)`                         | call a service; the plugin numbers its calls           |
| `Cancel { call }`                        | it does not wait for this any more, and gets no answer |
| `Event { invocation_id, payload }`       | an event of the streaming operation it serves          |
| `Credit { call, frames }`                | it can take this many more events                      |
| `Turn { invocation_id, turn }`           | it `Runs`, is `Queued` behind others, or `Waits`       |

**Rights.** A call made for an invocation (`invocation_id`) has the rights that
both the plugin's manifest declares and the calling client has, and ends with
the invocation. A call without one has the plugin's own rights, and is possible
while the plugin is active. A refused call is answered with an error:

- `capability_denied`: the manifest does not declare the capability. The message
  names it.
- `not_dispatched`: refused before it had any effect.
- `deadline_exceeded`: no answer in time. It may have taken effect.
- `failed`: anything else, such as the called plugin's own error or a right the
  calling client lacks.

**Limits.** A frame has at most 4 MiB, a payload in it 1 MiB. A plugin
may have 64 calls open, and is asked for at most 64 invocations at a time. Of a
stream, 16 events may be under way; each `Credit` allows more. A call or event
over a limit is refused, and a plugin that breaks the protocol is replaced. From
one that does not read its stdin the host takes nothing more once 8 MiB wait for
it, so a plugin has to read while it writes. An active one that reads none of that
for the timeout below is replaced.

**Activation.** Until the plugin has answered its activation, also that of a
process started again, other invocations wait. They are refused after the timeout,
or when the plugin's first activation fails. A call of the plugin to itself is
refused at once then, as it would wait for ever.

**Time.** The timeout of v1 holds for each invocation, but does not run while it
streams, waits for the host, or is `Queued` or `Waits`. A plugin that serves one
at a time therefore says which are `Queued`; without a `Turn` an invocation counts
as running. One that stays `Queued` while the plugin does nothing for that long,
because a stream keeps the others waiting, fails alone. A cancelled invocation has
to be answered within the timeout too; otherwise the worker is replaced. When a worker ends, its invocations
fail and its calls are cancelled. A caller that leaves a stream cancels it. A
client that disconnects cancels nothing: the server lets what it began finish.

`examples/process-plugin-python-services/` serves, streams, stores and calls.

## Migration direction

As context substrate work lands:

- move pane/layout ownership to context runtime structures
- add context IPC/client/plugin host primitives
- keep fallback behavior when plugins are missing
- add persistence migration from legacy single-target state to default
  context state

## Status

This document reflects current agreed decisions from architecture
discussions and should be updated whenever these decisions change.

Operator workflows and related references:

- [`bpdl-spec.md`](./bpdl-spec.md)
- [`plugin-ops.md`](./plugin-ops.md)
- [`plugin-triage-playbook.md`](./plugin-triage-playbook.md)
- [`plugin-perf-troubleshooting.md`](./plugin-perf-troubleshooting.md)
