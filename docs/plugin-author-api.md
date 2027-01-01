# Plugin author API: `Plugin`, `Declarations` and `plugin!`

The author API of the shared plugin architecture: how the single `Plugin`
trait, the `Declarations` builder and the `plugin!` macro consume the
bindings BPDL generates, how the bundled fast path and the dylib path
differ, and how a plugin crate builds its own dynamic library without a
generated wrapper crate.

All of it is implemented (`bmux_plugin_sdk::author`,
`scripts/package-plugin.py`, `bmux_plugin_test`) and proven by the reference
plugins, each tested bundled and as a real dylib under `TestHost`:

| Example                    | Exercises                                                                                                                                                                     |
| -------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `examples/hello-plugin`    | a BPDL command with typed arguments                                                                                                                                           |
| `examples/counter-plugin`  | provided services, a streaming operation, a retained contract event (`emits`), a command calling back through the host                                                        |
| `examples/watcher-plugin`  | required services, a streaming call to another plugin, a typed event subscription in an activation-owned task, a provided query                                               |
| `examples/live-plugin`     | `live-reload`: one plugin built as several editions, which a running server replaces, restores or refuses to replace; `live-settings`: it takes a changed label or refuses it |
| `examples/io-probe-plugin` | sockets and child processes through plug-rt, and refusal of undeclared host IO                                                                                                |

`examples/native-plugin` covers BPDL `cli-command`s (raw argv) through the
generated
handler trait (`commands::<dyn declaration::Commands>()`).
Every BMUX workspace plugin is defined this way; the legacy author trait,
its adapter and the generated-wrapper packager are gone.

## What BPDL generates today

All of this is generated from the canonical IR (`bmux_plugin_schema::ir`).
The runtime types it targets live in `bmux_plugin_sdk::author`.

For every service interface that has a capability, the interface module
(`counter_commands`) gains a module `v<N>` (`N` = `@interface-version`, else
1):

| Item                                                | Purpose                                                                                                                                                                                                                  |
| --------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `trait CounterCommands`                             | Async provider trait. Methods take `&author::Call` and return `author::Result<T>`. Every method is `where Self: Sized`, so authors write plain `async fn` and `dyn CounterCommands` stays a valid type for declarations. |
| `Client<T = PluginHostServices>`                    | Typed client. `Client::direct(..)`/`from_handle(..)` calls a bundled provider with no serialization; `Client::remote(transport)` uses any `TypedDispatchClient` through the checked codec.                               |
| `dispatch(provider, call, context)`                 | Serves one `PluginInstance::invoke` call: accepts checked and plain frames, maps provider failures to error responses.                                                                                                   |
| `dispatch_streaming(provider, call, context)`       | Serves one `PluginInstance::invoke_streaming` call: ordered event frames into the invocation's sink, then the single terminal response.                                                                                  |
| `impl ServiceClient for Client<PluginHostServices>` | Lets `Activation::service::<Client>()` connect a declared requirement through the host.                                                                                                                                  |
| `Portable<P>`                                       | `PortableServiceProvider` over a provider: the checked byte adapter for dylib and cross-process callers (streams included).                                                                                              |
| `register(provider, base, registry)`                | Registers the direct `Arc<dyn Erased>` and the portable adapter in a `TypedServiceRegistry`. Calls without host context run with `base`, the provider-bound `Call`.                                                      |
| `impl Provides<P> for dyn CounterCommands`          | Type-level proof that `P` implements the interface; carries `dispatch`, `register` and `portable` as associated functions.                                                                                               |
| `impl RequiredInterface for Client<T>`              | Type-level marker for consumed interfaces.                                                                                                                                                                               |
| `impl ContractEvent for Changed`                    | An `events` payload bound to its channel (`STATE_KIND`/`EVENT_KIND`) and delivery, so `cx.emit(Changed { .. })` is typed.                                                                                                |

A `@provider-scoped` service interface (one contract that many plugins
serve, each under the capability its own world names, such as the attach
input contract in `packages/attach-input-protocol`) generates the same
provider trait, `dispatch` and `Portable<P>`, with the capability bound where
it is known instead of fixed:

- `service_descriptor(capability)` instead of `SERVICE_DESCRIPTOR`; the
  providing plugin's `SERVICE_CONTRACTS` holds the descriptor built with the
  capability its world names.
- `impl ProvidesScoped<P> for dyn I` instead of `Provides<P>`; the plugin
  declares it with `provide_scoped::<dyn I>()`, and `register`/`Portable`
  take the descriptor the world generated.
- `Client::remote(transport, capability)` and the transport function
  `client::<op>(transport, &capability, ..)` (through
  `bmux_plugin_sdk::invoke_scoped_service`) call the provider guarded by
  `capability`. A caller that hands the call to a generic invoker encodes
  the checked request with `encode_scoped_request::<client::<Op>Endpoint>`.
  There is no `RequiredInterface`: a plugin requires the capability of the
  provider it calls.

An events interface (`counter_events`, which has an `events` item and no
operations) generates, in its `v<N>` module, a subscription client:

| Item                                              | Purpose                                                                                                                        |
| ------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| `Client<T = PluginHostServices>`                  | `Client::remote(source)` over any `author::EventSource`; the activation's `PluginHostServices` is one in both packaging modes. |
| `subscribe_<event>().await`                       | An `author::Subscription<Changed>`: typed items in order (a state channel yields its current value first).                     |
| `impl EventClient for Client<PluginHostServices>` | Lets `Activation::events::<Client>()` connect a declared subscription.                                                         |

Package-level declarations generate:

- `commands::BumpArgs` (typed, parsed from the manifest's `--long` arguments
  with `author::CommandArgParser`) and `commands::BUMP:
  CommandDecl<BumpArgs>`.
- `extension_points::<name>_v<N>`: the `Data` record, a `Behavior` trait
  (async, `where Self: Sized`), a wire `Request` enum, a `Point` type
  implementing `author::ExtensionPoint` (`ID`, `VERSION`, `Data`) and
  `impl<B: Behavior> Extends<B> for Point`. By convention, a data field
  named `order` (an integer) generates `ExtensionPoint::order` and one named
  `id` (a string) generates `ExtensionPoint::key`; hosts sort and
  deduplicate contributions with them.

The manifest macros (`schema! { manifest }`, `plugin_manifest!`) emit, next
to `PLUGIN_ID` and `PLUGIN_MANIFEST`:

- `Commands` (when the manifest declares commands): the command handler
  trait, generated by `codegen_rust::emit_command_handlers` from the
  complete manifest, with `impl CommandSet`/`impl HandlesCommands<P>` on
  `dyn Commands`. See [Generated command handlers](#generated-command-handlers).

- `provides`: re-exports exactly the provided interfaces;
- `requires`: re-exports exactly the required interfaces, so a client for an
  undeclared dependency has no path;
- `SERVICE_CONTRACTS`: the provided interfaces' generated descriptors.
  `author::metadata(PLUGIN_MANIFEST, SERVICE_CONTRACTS)` builds the plugin
  metadata and embeds them as `modeled_service_contracts`, the evidence a
  host needs to route checked frames to a dylib.

BPDL keeps one service kind per interface (queries, commands and events are
separate interfaces), so the spec's single `counter::v1::Counter` is three
generated traits here (`counter_commands`, `counter_state`,
`counter_events`). Relaxing that needs a service kind per operation in the
manifest and host routing; it is not required for Wave 2.

## Wire attributes: strict records, defaults, `json` and tagged variants

Generated types decode both from typed-stable `bmux_codec` frames (the
checked frames every generated client and provider speak) and from JSON.
Four BPDL constructs control how strictly they decode and how they are
spelled; `examples/counter-plugin-api/bpdl/counter.bpdl` (`counter-notes`)
uses all of them and `examples/counter-plugin/tests/notes_wire.rs` proves
them bundled and as a dylib over the host's checked-frame route.

| BPDL                            | Generated Rust                                                                          | On the wire                                                                                    |
| ------------------------------- | --------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `@strict record r { .. }`       | `#[serde(deny_unknown_fields)]`; no implicit `#[serde(default)]`                        | an unknown field fails the decode; every field without `@default` must be present, except `T?` |
| `@default f: T`                 | `#[serde(default)]`                                                                     | absent: `T`'s default (an enum's or variant's `@default` case, `null` for `json`)              |
| `@default(3) f: u32`            | `#[serde(default = "__bpdl_default_r_f")]` and a private function returning the literal | absent: the literal                                                                            |
| `json`                          | `bmux_plugin_sdk::JsonValue` (`serde_json::Value`)                                      | any JSON value; a self-describing value in typed-stable frames; JSON text in WIT               |
| `@tag("kind") variant v { .. }` | `#[serde(tag = "kind")]`                                                                | `{"kind": "case", ..fields}`                                                                   |
| `@tag("kind") @content("data")` | `#[serde(tag = "kind", content = "data")]`                                              | `{"kind": "case", "data": {..}}`                                                               |
| `@strict variant v { .. }`      | `#[serde(deny_unknown_fields)]`                                                         | case payloads refuse unknown fields                                                            |

A record whose fields all declare `@default` also gets `impl Default`.

Unannotated records stay lenient: in typed-stable frames a field the reader
does not declare is stepped over whole (the frames describe their own
values), so a newer writer's additions reach an older reader intact. A
generated operation's parameter envelope is always lenient; make the
record parameter `@strict` to fail closed, as `counter-notes`' `note` does.
A provider never runs for a strict request it would refuse: the generated
dispatch decodes the request first and answers with the decode error.

Strictness is per type (see `docs/bpdl-spec.md`, "`@strict` records"), and
every attribute is part of the type's contract identity, so an interface
changes identity exactly when a type it reaches gains, loses or changes
one. Internally tagged payloads are limited to types that decode from a
buffered value (no externally tagged variant with payload, no `result`);
validation names the offending type.

### Calling generated services with JSON

Generic tools that hold JSON (a CLI, a script, another application's plugin
host) reach generated providers through the JSON bridge, never by guessing an
encoding. Every generated manifest carries each provided interface's
contract (`service_schemas`), so both bundled definitions and packaged
dylibs bring theirs:

```rust
use bmux_plugin_schema::json_bridge::manifest_service;

let service = manifest_service(&manifest_toml, "counter-notes/v1")?;
let payload = service.schema.encode_request("annotate", &request_json)?;
let frame = bmux_plugin_sdk::service_contract::encode(
    &service.schema.interface_id, &service.contract, &payload)?;
// invoke `service.capability` / `service.kind` with `frame`, then:
let accepted = bmux_plugin_sdk::service_contract::decode_response(&response)?;
let answer = service.schema.decode_response("annotate", accepted)?;
```

JSON spellings are the generated types' `serde_json` spellings (fields and
cases in `snake_case`, `result` as `{"Ok": ..}`, `bytes` as a number array,
`uuid` as a string, an operation without parameters takes `null`), and the
bridge refuses exactly what the generated types refuse.
`examples/counter-plugin/tests/notes_json.rs` runs it bundled and as a
dylib; `bmux plugin invoke example.counter counter-notes/v1 annotate
'{"note": {"text": "peak"}}'` uses it from the command line.

## `Plugin` and `Declarations`

```rust
pub trait Plugin: Send + Sync + 'static {
    fn declare(d: &mut Declarations<Self>) where Self: Sized;
    async fn activate(&self, cx: &mut Activation) -> Result<()> { Ok(()) }
    async fn deactivate(&self, cx: &mut Deactivation) -> Result<()> { Ok(()) }
}

impl Plugin for Counter {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn counter_commands::v1::CounterCommands>()
            .provide::<dyn counter_state::v1::CounterState>()
            .command(BUMP, bump); // async fn bump(&Call, BumpArgs) -> Result<()>
    }
}
bmux_plugin_sdk::plugin!(Counter);
```

`Declarations<P>` stores type-erased entries built from the generated
markers; nothing in it is product specific:

| Method                                    | Entry                                                                                                                                                          |
| ----------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `provide::<dyn I>()`                      | `I::DESCRIPTOR` plus the generated `dispatch`, `dispatch_streaming`, `register` and `portable` functions. Does not compile unless `P: I`.                      |
| `provide_scoped::<dyn I>()`               | A `@provider-scoped` interface: the descriptor the world generated with the capability it names, plus the generated functions. Does not compile unless `P: I`. |
| `require::<C>()`                          | The client's descriptor; `Activation::service::<C>()` refuses undeclared requirements.                                                                         |
| `command(decl, handler)`                  | A BPDL command with typed arguments; `handler` is a free `async fn(&Call, Args) -> Result<()>`, with no provider receiver.                                     |
| `commands::<dyn declaration::Commands>()` | Every manifest command through the generated handler trait (see below): one `async fn(&self, ..)` per command, on this instance.                               |
| `native_command(name, handler)`           | A BPDL `cli-command` (raw argv), handled with the raw `NativeCommandContext` (`native-plugin` uses it).                                                        |
| `extend::<E>()`                           | A contribution to extension point `E` with `P` implementing its `Behavior`; its data is the package's BPDL `contribute` for `E`.                               |
| `emits::<E>()`                            | A contract event `P` publishes: its channel is registered for the activation before `activate` runs.                                                           |
| `subscribe::<C>()`                        | An events interface `P` follows; `Activation::events::<C>()` refuses undeclared subscriptions.                                                                 |
| `on_event(handler)`                       | Host events delivered to the plugin.                                                                                                                           |
| `on_events_missed(handler)`               | How many host events were lost at most: read again whatever the plugin keeps. Without it `on_event` gets the event.                                             |
| `typed_services(register)`                | Context-aware registration of typed handles that are not generated providers; may refuse.                                                                      |
| `registrations(register)`                 | Activation-time contributions (state, readiness, frontend extensions).                                                                                         |

`DeclaredInstance::new` validates the declarations against the generated
manifest before any instance runs: every interface the world provides with
generated bindings (`SERVICE_CONTRACTS`) is provided exactly once and nothing
else, every `require` names a capability the world requires, the handled
commands are exactly the manifest's, and the `extend` contributions are
exactly the manifest's `[[extensions]]` (BPDL `contribute`): the same
extension point ids (name and version), each taking its entry's data, which
must decode as the point's `Data`.
Paths make most mistakes compile errors
already: an author can only spell
`declaration::provides::counter_commands::v1::CounterCommands`, and
`provide::<dyn I>()` for a type that does not implement `I` does not compile
(`packages/plugin-schema-macros/tests/ui/fail/undeclared_provider.rs`).

`Activation` gives the plugin id, settings, the lifecycle context, the host
services, typed clients (`service::<C>()`), typed event clients
(`events::<C>()`), activation-owned tasks (`spawn`, on the host runtime
through plug-rt) and `bind_events` to replace the emitter behind every
`Call::emit`.

A component that declares `live-settings` takes settings that change while it
runs. Its backend registers a handler, `d.on_settings(Self::settings_changed)`,
an `async fn(&self, Option<bmux_toml::Value>) -> Result<()>` that gets what
`Activation::settings` would give now; an error means that the plugin goes on
with the settings it has, and clients show it. The handler is required, also
when only the frontend uses the settings: check them there. Answer within a
few seconds: after 10 the host gives up on the plugin and runs it no more.
A frontend needs no handler: every
client starts it again with the new settings, and with the previous ones when
its activation refuses them, so check them in `activate`. When only the backend
refuses them, the clients of the same machine give the frontend the settings
that the backend keeps.

## Generated command handlers

Every command a plugin's manifest declares gets one method on the generated
`declaration::Commands` trait, in manifest order:

```rust
// BPDL `command bump(by: u64?)`: typed arguments, unit result.
fn bump(&self, cx: &Call, args: commands::BumpArgs) -> impl Future<Output = Result<()>> + Send;
// BPDL `cli-command kill-session`: the raw host context
// (positional and choice arguments stay as the CLI forwards them) and an
// exit code.
fn kill_session(&self, cx: &Call, context: NativeCommandContext) -> impl Future<Output = Result<i32>> + Send;
```

```rust
impl declaration::Commands for Sessions {
    async fn kill_session(&self, cx: &Call, context: NativeCommandContext) -> Result<i32> {
        let host = cx.require_host("kill-session")?.clone();
        let ack = sessions_commands::v1::Client::remote(host).kill_session(..).await?;
        cx.set_status_message(format!("killed {}", ack.id));
        Ok(EXIT_OK)
    }
    // ... one method per manifest command; a missing one does not compile.
}

impl Plugin for Sessions {
    fn declare(d: &mut Declarations<Self>) {
        d.commands::<dyn declaration::Commands>();
    }
}
```

- `commands::<dyn Commands>()` registers every manifest command at once, so
  `Declarations::validate`'s "commands are exactly the manifest's" check
  holds by construction. A typed command's arguments are parsed with its
  generated `CommandArgs` first; a parse failure is the command's error.
- Handlers run on the plugin instance. `command(decl, free_fn)` bodies do
  not: they are free functions with no provider receiver, so the host loads
  a fresh CLI instance for the command (`PluginCreateContext::cli_command`)
  that holds only that command. By design it does not construct the plugin
  value, run `activate`, or register its providers; the body reaches
  providers (its own plugin's included) through the host like any other
  consumer, as the counter's `bump` does.
- Every command body (`command`, `commands`, `native_command`) holds its
  invocation's callback entry for its whole run, like provider bodies (see
  [Async bodies and the callback entry](#async-bodies-and-the-callback-entry)).
- **Outcome metadata.** The thread-local `record_command_outcome_metadata`
  capture does not survive an `.await`, so async handlers record through
  their `Call`: `cx.record_outcome(key, value)` and
  `cx.set_status_message(text)` (the generic
  `COMMAND_OUTCOME_STATUS_MESSAGE_KEY`). Legacy synchronous helpers that
  still call `record_command_outcome_metadata` run inside
  `cx.capture_outcome(|| ..)` (no suspension) or
  `cx.blocking_captured(name, || ..)` (on the host's blocking pool); both
  keep what they record. Every command form (`command`, `native_command`,
  `commands`) returns the recorded metadata with its `CommandOutcome`.

## Async bodies and the callback entry

Author bodies the host invokes hold the invocation's callback entry for
their whole async run, across every await, as `blocking_*` bodies do on the
blocking pool: generated provider bodies (`provide::<dyn I>()`) and every
command body (`command(decl, free_fn)`, `commands::<dyn Commands>()`,
`native_command`), in both packaging modes. Onward calls through
`cx.host()` or the command context (services, kernel requests, nested
plugin commands through `plugin_command_run` or the generated
`cli_command` client, synchronous calls from `author::blocking` work)
therefore carry the entry as their call-chain parent and the invocation's
attribution: a same-instance re-entry is admitted only for a provider query
its BPDL marks `@reentrant`, any other recursion is refused, and a nested
plugin command runs as the entry's child. A call made after the body
returned (from work it spawned) has no entry and is refused. The legacy
`on_event` form keeps running without an entry.

Synchronous work that needs the entry's thread context (capturing the
issuing command's async route with `capture_async_command_route`, say)
runs with `cx.blocking_entered(name, work)`: on the blocking pool, inside the
entry the body holds.

`examples/watcher-plugin/tests/both_modes.rs` checks it in both modes: the
watcher's CLI-scoped `relay` body suspends, then runs the counter's `bump`
as a nested plugin command and calls the counter; both calls are attributed
to the watcher and carry its entry, and a nested command back into the
watcher is refused as recursion.

Inside a dylib, `PluginHostServices::call_service_async` runs each call as a
host task owned by the instance's scope (plug-rt `rt::services`), awaited
with real wakers; dropping the future cancels the call on the host.

The provider-bound base call that registered typed handles use (the
bundled direct fast path, `Client::from_handle`) carries the activation's
host services, so a provider can make onward calls there too.

## Contract events

```rust
impl Plugin for Counter {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn counter_commands::v1::CounterCommands>()
            .emits::<counter_events::v1::Changed>();
    }
}
// in a provider method: cx.emit(counter_events::v1::Changed { value })?;

impl Plugin for Watcher {
    fn declare(d: &mut Declarations<Self>) {
        d.subscribe::<counter_events::v1::Client>();
    }
    async fn activate(&self, cx: &mut Activation) -> Result<()> {
        let mut changes = cx
            .events::<counter_events::v1::Client>()?
            .subscribe_changed()
            .await?;
        cx.spawn("observe-changes", async move {
            while let Some(change) = changes.next().await {
                // change: author::Result<Changed>
            }
        })
    }
}
```

Both sides go through the activation's host services, the same in both
packaging modes:

- Publishing: `PluginHostServices::register_event_channel(kind, state)` and
  `publish_event(kind, json)`. In process they use the activation's scoped
  view of the host `EventBus`. Inside a dylib they use the instance's plug-rt
  event port, which carries registrations (retained state channels with
  their initial value), publications and subscriptions, each with the
  caller's payload schema for the host to check. The legacy typed
  `EventBus` API (`activation_event_bus`) rides the same port, so typed
  channels work identically from a dylib. `DeclaredInstance` registers every `emits`
  channel before `activate` and binds `Call::emit` to the route. A channel
  emitted without a declaration is registered on first use. Without a
  route (a host that bound no event bus), events stay unbound as before.
  Channels belong to the activation and go away with it.
- Payloads cross as JSON, the bus's serialized form: `Call::emit` encodes
  with `serde_json`, and subscriptions decode the same bytes.
- Subscribing: `subscribe_<event>()` wraps
  `PluginHostServices::subscribe_event`. The subscription is owned by the
  activation: it ends when the activation is released, and dropping it
  releases it. Waits are woken by the host; nothing polls. A registered
  state channel with no publication yet yields nothing. A payload that does
  not decode arrives as an `Err` item, never silently dropped.

## `plugin!`

`bmux_plugin_sdk::plugin!(Counter)` (optionally `create = expr` for a
`Fn(&PluginCreateContext) -> Result<Counter>`, evaluated once per
`plugin_definition()` so it may capture per-definition ports, and
`declaration = path` when
the generated module is not `crate::declaration`) emits
`plugin_definition()`:

- metadata = `author::metadata(declaration::PLUGIN_MANIFEST,
  declaration::SERVICE_CONTRACTS)`, so the definition can never disagree with
  its declaration;
- a factory creating a fresh `P` per host scope wrapped in
  `DeclaredInstance<P>`, a generic implementation of today's
  `PluginInstance` (the host is unchanged):
  - `invoke` / `invoke_streaming` route by interface id to the stored
    `dispatch` / `dispatch_streaming`, with a host-built `Call`;
  - `register_typed_services` and `portable_services` use the stored
    `register` / `portable` functions with the provider-bound base `Call`;
  - `command` parses through the stored `CommandDecl` and calls the handler;
  - `extension` dispatches through the stored `Extends` entry, and
    `registrations` reports each `extend` as an extension contribution;
  - `activate_with_async` / `activate` / `deactivate` call the `Plugin` hooks
    with `Activation` / `Deactivation`.

It also emits `plugin_crate()`: the definition plus the crate's
`Cargo.toml`, which is what `TestHost` loads in either mode.

Later Wave 2 swaps `PluginInstance` for the slim host trait without changing
author code.

## Static fast path and dylib

|                   | Bundled                                                                    | Dylib                                                                                              |
| ----------------- | -------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| Provider entry    | Typed registry: `Arc<dyn Erased>` (a `Bound<P>`) plus the portable adapter | `PluginInstance::invoke` → generated `dispatch`; `Portable<P>` for checked callers                 |
| Consumer          | `Client::direct`/`from_handle`: one virtual call, no serialization         | `Client::remote(host)`: checked `bmux_codec` frames tagged with the interface's `SERVICE_CONTRACT` |
| Contract evidence | Rust types                                                                 | `modeled_service_contracts` from `SERVICE_CONTRACTS` (the host refuses checked routes without it)  |
| Call context      | Host-built per call in Wave 2; `base` today                                | Host-built from the invocation                                                                     |
| Events            | `Call::emit` → activation's bus view                                       | `Call::emit` → plug-rt event port → the same bus view                                              |
| Subscriptions     | `subscribe_<event>()` → bus view                                           | `subscribe_<event>()` → plug-rt event port, woken by the host                                      |
| Contributions     | registrations → host `ExtensionPoints`; behavior via `extension`           | Same, across the boundary                                                                          |

Both modes run the same contract tests: every example's
`tests/both_modes.rs` under `TestHost`, and
`packages/cli/tests/author_api_dylib_integration.rs` (counter and watcher
packaged as dylibs in a real server, including the watcher observing the
counter's changes).

`bmux-bench run --plugin` measures what the dylib path costs: service
calls, commands, events, streams, host IO, timers and activation of one
plugin (`examples/bench-plugin`) in both modes (see
`packages/bench-cli/README.md`, "Plugin benchmarks").

`cx.service::<counter::v1::Client>()` (Wave 2) resolves the provider's
registry handle and returns `Client::direct` when the provider is bundled in
the same host, otherwise `Client::remote` over the scope's host services.
Admission and authorization stay in the host for both: a direct handle is a
lease checked per call, never a raw reference.

## Testing in both modes: `TestHost`

`bmux_plugin_test::TestHost` runs any `Plugin` under the same assertions,
bundled and as a real dynamic library:

```rust
async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_counter_plugin::plugin_crate())
        .await?;
    let mut changes = host.subscribe::<counter_events::v1::Changed>()?;
    let host = host.load(bmux_example_watcher_plugin::plugin_crate()).await?;
    assert_eq!(host.client::<counter_state::v1::Client>().get().await?, 5);
    assert_eq!(host.command("example.watcher", "watch", &["--by", "4"]).await?, 0);
    host.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_contract() {
    bmux_plugin_test::both_modes(contract).await.unwrap();
}
```

- The host is the real scoped loader (`DefinitionArtifact`,
  `LoadedExecution`), one host `EventBus`, an `ExtensionPoints` registry and a
  service router standing in for the server's. `Mode::Bundled` loads
  `plugin_definition()` in process. `Mode::Dylib` packages the crate with
  `scripts/package-plugin.py` into `<target>/plugin-dylib`, once per test
  process (python3 3.11+), and loads it into a process-wide host runtime: a
  library image is installed into one runtime and never unloaded.
- Plugins activate in load order. Calls between plugins, and from the test
  through `remote::<C>()`, go through the host as checked frames,
  attributed to the caller and checked against its granted capabilities
  (what it requires, plus what it provides). `client::<C>()` uses the
  bundled direct-handle fast path when there is one
  (`ServiceClient::direct`), otherwise the codec.
- Streaming operations (`emits`) route through the host too, in order and
  within the credit window, to a provider plugin or a fake.
- Each host has its own installation data directory (under
  `BMUX_TEST_TMP_ROOT` when set) and serves the host storage primitive
  (`bmux.storage`: `storage-query/v1` get, `storage-command/v1` set) in
  memory, per plugin, on both the synchronous and the asynchronous route, as
  a real host does. Every other host call is served asynchronously only.
- `subscribe::<E>()` records contract events from the bus. `events::<C>()`
  returns an events client. `fake::<dyn I, _>(provider)` serves an interface
  from the test. `command(plugin, name, args)` runs a plugin command.
  `extension_point::<E>()` and `extensions::<E>()` declare a point and read
  its contributions. `shutdown()` deactivates in reverse order and fails if
  an activation left tasks behind.

### Virtual time

`TestHost::new(mode).virtual_clock()` puts the `rt::time` of the plugins it
loads afterwards on a clock the test moves, in both modes: their
`Instant::now()` stands still, and their sleeps, intervals and timeouts fire
only when the test advances it. A test never waits out a plugin's timer:

```rust
let host = TestHost::new(mode).virtual_clock().load(plugin).await?;
host.wait_for_timers(1).await?; // the plugin reached its timer
host.advance(Duration::from_secs(60))?; // or advance_to_next_timer()
// then wait for what the woken task does (an event, its next timer)
```

- `advance(d)` moves the clock in one jump, as Tokio's paused clock does:
  every timer it reaches fires in deadline order and its task is woken;
  timers due at the same new time complete together. The woken tasks run
  afterwards on the host's runtime, so wait for their effect, never for time.
  `advance_to_next_timer()` jumps to the earliest waiting deadline and returns
  how far it moved. `wait_for_timers(n)` waits until plugins wait on at least
  `n` timers; `clock()` reads the clock (`elapsed()`, `pending_timers()`).
- The clock belongs to the plugins' activation scopes (`rt::clock`): plugin
  code reads it while the host polls it (activation, commands, services,
  extension calls) and in tasks it spawns through plug-rt. Bundled, `rt::time`
  finds it through the entered scope; in a dylib, the host resolves the
  instance handle the table call names (`clock_now_ns`, `clock_timer_new`).
  Everything else keeps real time: the host (call deadlines, teardown), the
  test's own waits, `switchy_async::time` used directly (in both modes), and
  a provider the test calls through `client()`'s bundled direct path, which
  runs in the test's own task (call it through `remote()` to put its handler
  on the clock).
- Activation, deactivation and shutdown steps that sleep wait for the test
  too: advance the clock alongside them, or keep such plugins on the real
  clock.
- Production never creates a virtual clock. `rt::time` then reads the real
  clock after one load of a process-wide count of virtual clocks.

## Host-declared extension points

The framework lets a host program declare extension points and plugins
contribute to them in
`declare()` (`Declarations::extend::<Point>()`, implementing the point's
generated
`Behavior`, with the data of the package's BPDL `contribute`). Contribution data
lives only in BPDL: the generated manifest's `[[extensions]]` carries it
(encoded as the runtime encodes the generated `Data`), so a host can read
contributions without creating an instance, and an instance registers that
same data for each `extend`;
`author::manifest_contribution::<Point>(PLUGIN_MANIFEST)` decodes it for a
plugin's own checks.

The BMUX server declares the points of `packages/plugin-sdk/bpdl/host.bpdl`
on one `ExtensionPoints` (`BmuxServer::extension_points`) and collects every
loaded plugin's contributions once it activated, bundled or as a dynamic
library (process-packaged plugins contribute nothing):

| Point                        | Consumer in the server                                                                                                                                                                  |
| ---------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `bmux.host.lifecycle/v1`     | `host_lifecycle::register`: startup steps join the startup registry (run before the server reports ready), shutdown steps the shutdown registry, phase by phase                         |
| `bmux.host.remote-access/v1` | `host_remote_access::RemoteAccess`: asked for every request on a stream admitted from outside the host                                                                                  |
| `bmux.host.connections/v1`   | `host_connections::Connections`: `connected` before a bound connection's first request, `disconnected` when it ends, `attached` when the server picks a connection to show something on |

An attachment declares `bmux.attach_input.presentation/v1` on its own
`ExtensionPoints` and collects the contributions of the instances it keeps
for their presentation (see [Attach presentations](#attach-presentations)).

Every loaded plugin also owns the points under its id
(`bmux.snapshot.participant/v1` is the snapshot plugin's), read through its
activation's port (`bmux_plugin::owned_extensions`). At shutdown the server
withdraws each plugin's contributions before deactivating it.
`packages/cli/tests/foundational_dylib_integration.rs` runs the foundational
plugins' contributions as dynamic libraries in a real server.

Status-line segments are not an extension point: they are contributed
through the tab bar's `status-items` service (`set-status-item`, see
`examples/native-plugin`), its one status model.

- `bmux_plugin::ExtensionPoints` is the generic host side. A host declares
  points (`declare::<Point>()`) and collects contributions from each
  instance's registrations (`contribute_registrations`, both packaging
  modes). Consumers read `set::<Point>()`, an `ExtensionSet` holding a
  snapshot sorted by `order` with the plugin id as a stable tiebreak, plus a
  change stream (`changed()`). Each entry's `call(&Request::Render { .. })`
  runs the contributor's behavior through its extension port.
- Refused, with the plugins named: a contribution to an undeclared point,
  data that does not decode as the point's `Data`, and a duplicate `id`.
  `withdraw(plugin)` removes a plugin's contributions when its instance
  goes away.
- Plugins can still declare their own extension points in their package
  (`counter-display`, `bmux.snapshot.participant/v1`). Such points are typed
  the same way, no host declares them, and only the owning plugin reads
  their contributions.

## Host IO and child processes

Plugins never build a runtime or reach Tokio's runtime-bound APIs
(`tokio::net`, `tokio::process`, `tokio::signal`, `tokio::spawn`,
`tokio::time`). Sockets, child processes and signals are host IO through plug-rt
(`bmux_plugin_sdk::rt`), one API
in both packaging modes:

| Module              | Types                                                                                                                                                                                                                                                                                                                                              | Capability                                |
| ------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------- |
| `rt::net`           | `TcpStream::connect`, `TcpListener::bind`/`accept`/`poll_accept`, `UdpSocket::bind`/`connect` (`send`/`recv`, `send_to`/`recv_from`), `local_addr`, `peer_addr`                                                                                                                                                                                    | `tcp-connect`, `tcp-listen`, `udp`        |
| `rt::net` (Unix)    | `UnixStream::connect`, `UnixListener::bind`/`accept`, paths as `Option<PathBuf>`, `UnixStream::peer_uid`                                                                                                                                                                                                                                           | `unix-connect`, `unix-listen`             |
| `rt::net` (Windows) | `NamedPipeStream::connect` (only `\\.\pipe\` names; refused unless the current user owns the pipe), `NamedPipeListener::bind` (the first instance of a name, owned by and granted to the current user only, rejecting remote clients) and `accept` (its one client), `NamedPipeStream::client_pid`; on other platforms every open is `Unsupported` | `named-pipe-connect`, `named-pipe-listen` |
| `rt::process`       | `Command` (`args`, `env*`, `current_dir`, `stdin`/`stdout`/`stderr`, `kill_on_drop`, `spawn`, `output`, `status`, `get_program`/`get_args`/`get_envs`), `Child` (`stdin`/`stdout`/`stderr` fields, `id`, `wait`, `try_wait`, `start_kill`, `kill`, `wait_with_output`), `Stdio` (`inherit`, `piped`, `null`, `file`)                               | `process`                                 |
| `rt::signal`        | `Signal::new(SignalKind)`, `recv`/`poll_recv`, `ctrl_c()` (interrupt, terminate, hangup, Unix suspend, Windows logoff and shutdown)                                                                                                                                                                                                                | `signal`                                  |

Streams and pipes implement Tokio's runtime-agnostic `AsyncRead` and
`AsyncWrite`, so `tokio::io::{split, copy, AsyncReadExt, AsyncWriteExt}`,
codecs, TLS and WebSocket layers work on top unchanged. Addresses are
resolved by the host (`"host:port"` strings, `SocketAddr`, `(ip, port)`).

Each kind is a declared capability:

```rust
impl Plugin for Relay {
    fn declare(d: &mut Declarations<Self>) {
        d.host_io(HostIo::TcpConnect).host_io(HostIo::Process);
    }
}
```

`Declarations::host_io` is embedded in the generated manifest
(`host_io = [...]`, read back as `PluginDeclarations::host_io`). The loader
grants exactly those kinds to every scope of the plugin's instances
(`BackgroundTasks::with_host_io`); every bind, connect and spawn is checked
against the scope it is made from and fails with
`io::ErrorKind::PermissionDenied` when undeclared, and code outside any
plugin scope holds no grant. Accepted connections and a child's pipes belong
to their listener's or child's grant.

- **Bundled:** thin wrappers over Tokio's sockets and processes (one match,
  no copy); the grant is checked in the facade.
- **Dynamic:** the host owns each object and polls it only when the plugin
  polls, with the plugin task's own waker (no background task, no repoll);
  reads and writes copy straight between the object and the caller's
  buffer. The table entries are `io_open`, `io_open_poll`, `io_info`,
  `io_accept`, `io_read`, `io_write`, `io_flush`, `io_shutdown`, `io_wait`,
  `io_kill` and `io_close`; `RT_DENIED` is an undeclared kind and
  `RT_IO_ERROR` carries the error kind, raw OS error and message. Objects
  belong to the instance scope and close when it is unbound (a
  `kill_on_drop` child is then killed).

`Child::wait` closes stdin first, as Tokio does. `UdpSocket` is proxied for
datagrams a plugin relays itself (forwarded UDP apps). Iroh endpoints are
served separately through `rt::quic` (the host owns and drives each one).

### Libraries linked into plugins

A library that hosts and plugins both link, and that spawns tasks, sets
timers or opens sockets for its caller (`bmux_tui_runtime`, `bmux_web_host`,
the presenter transport in `bmux_presenter_runtime`), reaches the runtime
through `rt::linked` and `rt::time`, never Tokio directly: a dynamic
plugin's image has no runtime of its own. (`bmux_client` does the same with
its own task wrapper and `rt::net`.)

`switchy_async` used directly (its tasks, `spawn_blocking`, timers and
clock: `switchy_connect`'s links, say) runs on the host's runtime too: a
dynamic build selects `switchy_async`'s `injected` backend (plug-rt enables
it under `--cfg bmux_plugin_dylib` only), and plug-rt installs an executor
over the host table when the host installs the table (`rt::injected`). Its
sockets, processes and signals are not served this way; use plug-rt's. A
dependency that enables `switchy_async/tokio` (or `simulator`) overrides the
injected backend, and the host then refuses to load the plugin, naming the
cause (`RT_RUNTIME_MISMATCH`; find it with `cargo tree -e features -i
switchy_async` under the cfg). A plugin whose image runs on Tokio by design
(broadcast and presenter, through their HTTP stacks) opts out with
`bmux_plugin_sdk`'s `dylib-tokio` feature: plug-rt then leaves
`switchy_async` alone. Such an image (and every Windows image, which runs
Tokio for its named pipes) gets its own small Tokio runtime, which plug-rt
enters whenever the host runs the image's code (a task poll, a blocking job,
an instance entry), so `switchy_async` work started there runs on it.

- `rt::linked::{spawn, spawn_blocking, JoinSet}` and
  `rt::linked::net::{bind, connect}` are exactly the image's runtime in hosts
  and bundled plugins (unscoped tasks, the runtime's own `JoinSet`, sockets
  with no host IO check), so host behaviour does not change. Inside a dynamic
  plugin they are plug-rt: tasks join the calling instance's scope, and
  sockets are host IO, checked against what the plugin declared.
- `rt::time` is the runtime's own timers in hosts and bundled builds,
  behind plug-rt's own types (a test host's virtual clock replaces them in
  its plugins' scopes): hand its instants and timers to nothing but
  `rt::time` (and plain `Future` combinators).
- Plugin code itself uses `rt::spawn` and `rt::net`; a guardrail keeps
  `rt::linked` out of plugin crates, since bundled it would skip the host IO
  check.

## Prompts and runtime actions

A frontend opens prompts and dispatches runtime actions only through the
`PromptPort` and `ActionDispatchPort` its host minted for the current
activation; there is no process-global prompt host. Keep them with
`bmux_plugin::activation_ports::ActivationPorts` (bind in `activate`,
`close` and `drained` in `deactivate`, read with `ports()`), or take them
once with `activation_ports::take(cx.lifecycle())`.

The same author code works bundled and as a dylib. In process the host
offers the ports as activation capabilities. A dynamic library cannot
receive live channels, so the loader serves the same ports as plug-rt
activation services of the instance's scope (`ScopeServices`,
`scope_service_open`), and the plugin's ports call them: a prompt's events
and answer come back under a credit window, dropping the answer receiver
cancels the prompt on the host, and the scope's teardown releases both
ports.

Only hosts that run frontends supply ports: an attachment, to the instances
it keeps (every frontend-only plugin, and a dual-role plugin's frontend for
a `host-instance` command, or the one component its dynamic library
exports). An activation that binds ports is that kept instance. Work that awaits
a prompt outlives the command
that opened it, so such a command declares `host-instance` and its plugin
declares a frontend role; a command-local instance gets no ports.

A program that embeds an attachment (`bmux_cli::attach`) gets ports of its
own the same way: `attach::EmbedderFrontend::new()` returns a prompt and an
action port and the frontend that serves them, and
`attach::run_with_client_and_frontend` runs the attachment with it. Prompts
queued before the attachment starts open once it does; they fail with
`OwnerClosed` once it ends.

## Host ports

A host object a plugin needs (not a typed service of another plugin) is a
host port: one interface with an in-process route and a plug-rt route,
offered to each activation by the host's activation binder
(`bmux_plugin::host_ports::offer`). The plugin takes the port from its
activation's capabilities, in process the host object itself, inside a
dynamic library the scope service the loader bound for it; a synchronous
port method is answered while the call opens (`host_ports::query`), so the
author API is the same in both modes. A long call (the session terminal
runs a whole attach on the invoking CLI's terminal) is answered with the
call's outcome instead.

| Port                          | Offered by                                                    | Taken with                                                           |
| ----------------------------- | ------------------------------------------------------------- | -------------------------------------------------------------------- |
| Wire events (`WireEventSink`) | the server                                                    | `wire_events::WireEventPort::for_activation`                         |
| Connection principals         | the server                                                    | `connection_principals::PrincipalPort::for_activation`               |
| Stream admission              | the server                                                    | `stream_admission::IngressPort::for_activation`                      |
| Performance capture settings  | the server                                                    | `host_ports::take::<PerformanceSettingsHandle>`                      |
| Shutdown progress             | the server                                                    | `shutdown_progress_port::ShutdownProgressPort::for_activation`       |
| Recording bridge              | a host, to `bmux.recording`                                   | `bmux_recording_bridge::take_bridge`                                 |
| Recording producer sink       | a host, to `bmux.pane_runtime`                                | `bmux_recording_bridge::take_producer`                               |
| Startup ready gates           | an attachment                                                 | `StartupGatePort::for_activation`                                    |
| Attach presentation           | an attachment, to each instance it keeps for its presentation | `bmux_attach_input_protocol::kept::KeptPresentation::for_activation` |
| Session terminal              | the CLI, to `bmux.sessions`                                   | `bmux_session_terminal::take`                                        |

A host offers a port to every activation, or to one plugin's alone (a
port's object may carry what only its owner may see: the recording sink
receives pane input). There is no shared host state registry: what a plugin
needs from its host is a port, a host extension point, or its activation
settings.

A dynamic library's remote pull source (`register_pull_source`) is read one
payload ahead: when a woken recipient has nothing waiting on the host, and
again once the host took what was waiting. State one plugin keeps for
another is a typed BPDL service of its owner (for example
`clients-attachments-v1`, `contexts-bindings-v1`), never a shared object.

## Attach presentations

What a plugin shows inside an attach client (a tab bar, a sidebar, alerts on
the attached terminal) is the presentation of an instance the attachment
keeps for its lifetime. The attachment declares the extension point
`bmux.attach_input.presentation/v1`
(`packages/attach-input-protocol/bpdl/attach-input-protocol.bpdl`) and, when
it starts, keeps one instance of every enabled plugin whose manifest
contributes to it: the plugin's frontend component when it declares one, else
the one component its dynamic library exports. Nothing names a plugin: the
contribution in the manifest is the key. The same code runs bundled and as a
dynamic library.

```bpdl
import attach_input = bmux.attach_input;
contribute attach_input.presentation@1 { order: 10 }
```

```rust
impl Plugin for Bar {
    fn declare(d: &mut Declarations<Self>) {
        d.extend::<presentation_v1::Point>();
    }
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        // Only an attachment's activation carries the port.
        let kept = KeptPresentation::for_activation(cx.plugin_id(), cx.capabilities());
        if let Some(presentation) = kept {
            let ui = MountedUi::mount(&presentation.scope(), app, mount, None);
            let tabs = follow_state(&cx.host()?, tabs_list::STATE_KIND.as_str(), empty)?;
            self.kept.set(presentation, (ui, tabs));
        }
        Ok(())
    }
}
impl PresentationContributor for Bar {
    fn kept_presentation(&self) -> Option<Arc<KeptPresentation>> {
        self.kept.presentation()
    }
}
```

- **Output.** The activation's attach presentation port
  (`bmux_plugin::attach_presentation_port`) is a host port: its surfaces and
  layout requests (`KeptPresentation::scope`, a `PresentationScope` a
  `bmux_plugin_ui::MountedUi` mounts on), alerts for the attached terminal
  (`post_alert`, `alert_state`: its bell policy and focus) and presentation
  facts (`publish_facts`). What crosses it is serializable data; the host
  binds one port per plugin, so a plugin publishes only its own surfaces,
  layouts and facts.
- **Input.** The presentation keeps its own input and allocation registries.
  Every registration reaches the host as routes (which endpoints take which
  input, which presentation commands it answers), and the attachment forwards
  what matches as the point's operations (`input`, `shortcut`, `paste`,
  `focus-changed`, `focus-lost`, `committed`, `response`, `run-command`,
  `allocated`), one call after another, awaiting each answer it needs. The
  blanket `presentation_v1::Behavior` for `PresentationContributor` dispatches
  them into those registries.
- **State.** A presentation reads what it follows (forwarded server state,
  the attachment's own state such as `tabs-local-view` or the local
  presentation, the facts every presentation of the attachment published on
  `bmux.attach/presentation-facts`) as JSON state through its activation's
  host services (`follow_state`, `follow_facts`), registering a channel
  nobody registered yet. Settings are the activation's; state kept across
  attaches goes under the connection's `state_dir`.

`kept::in_process` shows a presentation on an attach runtime's registries in
the host's own process image, for tests standing in for an attachment. The
tab bar's `both_modes` test keeps the bar under a `TestHost` standing in for
an attachment (its point and port), bundled and as a dynamic library, and
`packages/cli/tests/frontend_ports_dylib_integration.rs` runs the tab bar and
the sidebar as dynamic libraries in a real attachment.

## Logging

A dynamic library's `switchy_log`, `log` and `tracing` records, and its
spans, reach the host's logger as a bundled plugin's do. A dynamic library has
its own copy of each of those crates, so when the host installs its plug-rt
table the library's `switchy_log` gets a subscriber that forwards to the host,
and its `log` and `tracing` crates get `switchy_log`'s bridges into it: a
library the plugin links that logs through `log` or `tracing` needs nothing.
Bundled plugins share the host's crates, so they use the host's logger,
subscriber and bridges directly.

- **Events** are offered with their own level, target and module path, so
  `BMUX_LOG_LEVEL` and target directives filter them as a bundled plugin's,
  and written with the same metadata (file, line) and typed fields (a `log`
  record's message and `log.*` fields, as `switchy_log`'s bridge writes them),
  plus `plugin_id` (the plugin of the library whose table carried it).
- **Spans** (`switchy_log`'s and `tracing`'s) become host spans with the same
  name, target, level, location and fields, plus `plugin_id`. A span's parent
  is the library span it was opened in (the host's current span when there is
  none); fields recorded later are recorded on the host span; entering and
  exiting it enters and exits the host span on the same thread, so the host's
  span stack holds host and library spans in the order they were entered; and
  the host span is released when the library drops its last handle. An event
  is written in the library span it happened in (the host's current span when
  there is none), so subscribers, span-aware filter directives and layers see
  the same structure as for a bundled plugin.
- **Level filters** apply inside the library: it keeps the host logger's
  maximum level, so a record above it is refused without crossing into the
  host (the `log` crate's maximum level and `tracing`'s call-site interest
  are rebuilt from it). The host tells libraries its maximum when it installs
  a table and whenever a forwarded record finds it changed; a host that
  changes its logger after loading libraries (installs a subscriber, or
  enters a scoped one) calls `bmux_plugin_runtime::rt::log::refresh()`.
  Records within the maximum ask the host's subscriber each time, so a filter
  the host changes at run time applies at once.

The host interns field names, at most 4096 distinct names of at most 128
bytes in a process; a field beyond that is written as `name=value` text under
`dylib.field`. It interns span call sites too, at most 4096; a span of a call
site beyond that is not opened on the host, and its events are written in its
nearest forwarded ancestor.

## Streaming service calls

A BPDL operation with `emits T` streams: the provider gets a
`TypedServiceEventSink<T>` and a `ServiceCancellation`, and every event it
emits reaches the caller in order before the single terminal value.
`emit` is async: it waits for the consumer's credit, then delivers.

```rust
for value in 0..to {
    events.emit(value).await?;
}
```

A stream may run as long as the provider likes: there is no per-call budget
of events or bytes. It flows at the consumer's pace instead. Every sink on
the way (`ServiceEventSink::poll_ready`) reports whether the consumer holds
credit for the next frame; while it does not, `emit` suspends the provider
and is woken when credit returns, so memory stays within the consumer's
window and nothing is dropped. Cancellation, or a consumer that goes away,
ends the wait promptly with an error.

```rust
let last = counter_commands::v1::Client::remote(host)
    .count(10, TypedServiceEventSink::new(|value: u64| Ok(record(value))), ServiceCancellation::new())
    .await?;
```

A sink made with `TypedServiceEventSink::new` handles each event as it is
delivered, so it is always ready. A consumer that queues events for a slower
task bounds its queue with `TypedServiceEventSink::with_credit(deliver,
ready)`: `ready` returns `Pending` (keeping the waker) while its queue is
full, and the consumer wakes it as it takes events.

`PluginHostServices` implements `supports_service_streaming` and
`invoke_service_stream_raw` whenever the host bound a streaming route
(`with_async_streaming`), so `Client::remote(host)` streams in both modes:

- **In process:** the call goes through `HostServiceDispatch::invoke_stream_async`
  on the invocation's bound port with the same admission, attribution and
  declared-capability checks as unary calls; the provider's frames are handed
  synchronously to the caller's sink (no copy, no queue). The BMUX server
  routes it through `ServiceInvokeContext::invoke_service_stream` to the
  provider's streaming handler (`register_checked_service_stream_handler`;
  checked BPDL frames only); `TestHost` routes it to the provider plugin or a
  fake. The caller's sink's credit is the provider's.
- **Dynamic consumer:** the call is a host task owned by the instance scope
  (`service_stream`, `service_stream_poll`, `service_stream_cancel`). The
  plugin grants a credit window (at most `MAX_STREAM_WINDOW` = 1024 frames,
  and `MAX_STREAM_WINDOW_BYTES` = 1 MiB queued); the host queues at most
  that, and a provider awaiting `emit` waits while the window is full (one
  that pushes without waiting is refused). Each frame the plugin takes
  returns its credit and wakes the provider with a real waker.

A sink that refuses a frame fails the call (it never ends in success), and
dropping the call cancels the provider, ending any wait for credit.
A refusal fails the provider's `emit` and so that one call; the provider's
instance keeps serving, bundled or as a dylib. A dylib provider learns of it
through the native event port's `STREAM_REFUSED` status (version 3 ports,
`CAP_STREAM_REFUSAL_V1`, which the loader requires of every native guest):
the host returns it only when the frame reached the consumer's sink and the
sink returned an error. Every other delivery error (a closed or malformed
port, a panicking sink) stays `FAILED`/`PANICKED`, which retires the
instance; neither status ever implies the frame was delivered.
A dylib provider's frames cross that port as they are: a guest declaring
`CAP_STREAM_FRAME_BYTES_V1` gets it selected on its version 3 tables, and
`emit_event` then carries the payload bytes alone (the port names the
invocation) instead of a JSON `ServiceEvent`, whose payload is an array of
numbers. When either side predates it, frames stay JSON. A guest declaring
`CAP_STREAM_CREDIT_V1` gets the port's `emit_ready` tail, which it asks
before each frame: `PENDING` keeps the guest's waker (lent as a
`NativeHostWakerV1`) until credit returns, so a dylib provider waits on the
consumer exactly as a bundled one does. Against a host that predates it,
a frame beyond the consumer's window is refused at `emit_event` instead.
Unsupported hosts reject the call; nothing falls back to a unary dispatch.

## Packaging without wrapper crates

A plugin crate builds its own dynamic library; nothing is generated.

- The crate keeps `[lib] crate-type = ["rlib"]` and declares the role
  features:

  ```toml
  [features]
  dynamic-backend = []
  dynamic-frontend = []
  ```

- `plugin!` emits the single C entry symbol only under
  `--cfg bmux_plugin_dylib` plus exactly one role feature (enabling both is a
  compile error), and restricts the packaged definition to that role: its
  metadata and its embedded manifest's `component_roles` (published as the
  artifact's declaration) both name only the packaged role. The cfg
  is evaluated inside the SDK's own macro definitions, so plugin crates never
  name it. The packager's build label (`BMUX_PLUGIN_ARTIFACT_ID`) is retained
  in the artifact bytes.
- Product author layers that build a `PluginDefinition` without `impl Plugin`
  (bcode's `define_plugin!`) export the same entry with
  `bmux_plugin_sdk::packaged_entry!(<fn() -> PluginDefinition>)`; `plugin!`
  is that call over its generated `plugin_definition`.
- `scripts/package-plugin.py --implementation-manifest <crate>/Cargo.toml
  --component backend --build` runs
  `cargo rustc --lib --crate-type cdylib --no-default-features
  --features <component features>,dynamic-backend` on the crate in its own
  workspace, with `--cfg bmux_plugin_dylib` added to `CARGO_ENCODED_RUSTFLAGS`
  (existing flags preserved) and a target directory reserved for dylib builds
  (`<target>/plugin-dylib`, or `--cargo-target-dir`). `--crate-type` applies
  to that invocation only, so workspace builds never produce a cdylib.
- The SDK is whatever the crate's own dependency graph resolves (`cargo
  metadata` over its Cargo.lock): a path SDK in this workspace, or bmux pinned
  from git (`git = "...", branch = "master"`) in bcode. It may be linked
  directly or through an author layer that re-exports it; exactly one SDK
  must be linked, and build or dev dependencies don't count. The receipt
  (`--output/packaging.json`) records it, e.g.
  `git+https://…?branch=master#<commit>`. There is no `--sdk-manifest`.
  `packages/cli/tests/plugin_packaging_git_source_integration.rs` packages a
  plugin whose bmux dependencies come from a `file://` git repository.
- Two gates keep host builds clean: the cfg is never set by a workspace build
  (it is not a feature, so it cannot unify), and the feature only selects the
  role. A host that accidentally enabled `dynamic-backend` still gets no entry
  symbol without the cfg.
- The artifact embeds the manifest generated from BPDL; the installed sidecar
  `plugin.toml` is that embedded manifest (`package-plugin.py
  --declaration-of`) plus installation-local fields.

Every BMUX workspace plugin declares the role features and is packaged this
way by `bmux plugin rebuild`; there is no generated-wrapper path. A crate
without the role feature for a component cannot be packaged as that component.

The whole manifest is generated from the BPDL package (see
`docs/bpdl-spec.md`, "Manifest generation"): typed `command`s claim their
paths (`owns_paths`), `cli-command`s claim their namespaces or, under a
`cli-shared-namespace`, their exact paths. `bmux plugin rebuild` reads the
component roles from the same package.

## Plugins in Python

A process plugin in Python has the same contracts as a Rust plugin: it calls
bmux and other plugins, keeps values, writes the host's log and serves typed
operations, streams included. The SDK is the `bmux_plugin` package in
`packages/plugin-ui-python` (Python 3.10 or newer, no dependencies), beside
`bmux_ui`, which draws. `examples/process-plugin-python-services` is a whole
plugin.

```python
import counter_commands, tabs_commands          # generated from BPDL
from bmux_plugin import Failed, Plugin


class Counter(counter_commands.Service):
    value = 0

    def incr(self, call, by):
        self.value = value = self.value + by
        call.storage.set("count", b"%d" % value)
        return value

    def count(self, call, to):                  # `emits`: yield the events
        while self.value < to:
            yield self.incr(call, 1)
        return self.value


plugin = Plugin()


@plugin.command("next")
def next_tab(call, arguments):
    try:
        tabs_commands.Client(call).switch_tab(arguments[0])
    except Failed as failed:                    # the `E` of `result<T, E>`
        call.log(f"no: {failed.error}", level="warn")
        return 1


plugin.provide(Counter())
plugin.run()
```

**Contract and manifest.** Declare the plugin in BPDL as for Rust. One command
makes the module of an interface, for calling as well as serving it, and one the
complete `plugin.toml`:

```sh
emit() { cargo run -q -p bmux_plugin_schema --example emit -- "$@"; }
emit --python tabs-commands plugins/tabs-plugin-api/bpdl/tabs-plugin.bpdl > tabs_commands.py
emit --manifest 0.1.0 python3 plugin.py -- --import OTHER.bpdl my-plugin.bpdl > plugin.toml
```

Pass `--import` for every package the schema imports whose types or interfaces
are used. A module has a `Client`, a `Service` to derive from, and the types: a
record is a dataclass, a variant a class with one derived dataclass for each case
(`TabErrorDenied`), an enum an `enum.Enum`. It carries the contract's identity,
so a call between two versions of an interface is refused, not misread. An
interface that uses resources, or streams as values, has no Python module.

**Calls.** Every handler gets a `call`; what it asks the host for has the rights
that the manifest declares *and* that the client has whose request led there. A
capability the manifest lacks raises `HostError` with the code
`capability_denied` and its name. `plugin.background` is a call of the plugin's
own, for its own threads while it is active.

- `call.storage.get(key)` / `.set(key, bytes)`: `require capability bmux.storage`
- `call.log(message, level="info")`: `require capability bmux.logs.write`
- `Client(call).operation(...)`: `require` its interface. `timeout=` bounds the
  wait. A streaming operation returns a `Stream`: iterate over it, then read
  `result`; leaving its `with` block cancels it. After `cancel()` on another
  thread, the reader may still get one event that had already arrived.

**Handlers** run one at a time and in turn, each on its own thread. Two requests
that arrive almost together may swap. While one waits for the host, others run,
so a call that comes back to the plugin is answered. So they do after each event a
stream yields. A handler that waits for something else, such as the next event of
a stream, does it with `call.sleep(seconds)`, or in a `with call.aside():` block
for a child process or a socket. With `time.sleep` it keeps all others waiting.
State handlers share needs no lock, but may have changed after each of these.

A handler has 30 seconds, not counting while it waits in one of these ways or for
its turn; after that the plugin's process is replaced. So it is when a cancelled
handler stays in `call.aside()` for more than 30 seconds. When nobody waits for an
invocation any more, its next call to the host and `call.sleep` raise `Cancelled`;
let it pass. One that computes for long looks at `call.cancelled`. `sys.exit` ends
the handler, not the plugin: its status is the command's.

`on_activate` runs before anything else is served, also when the process is
started again. So the plugin cannot serve what its own activation asks for: such
a call is refused.

`plugin.show(app, layout=...)` shows a `bmux_ui` app from the same process, whose
`update` calls through `plugin.call`. What `print` writes goes to the host's log.

Not there yet: generated types for contract events and extension points
(`plugin.on_event` gets the event as a dict, and `call.publish` takes bytes), and
running plugin commands from Python. The protocol is described in
`docs/plugins.md`, "Process runtime protocol v2".

## Known gaps

- `block_in_place` and private executors have no plug-rt equivalent by
  design: synchronous work goes to `rt::spawn_blocking` (or
  `HostAsyncHandle::run_blocking`), and bodies awaiting it become async.
