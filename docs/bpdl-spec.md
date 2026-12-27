# BMUX Plugin Definition Language (BPDL) — Specification

BPDL is the typed interface description language BMUX plugins use to
declare their public contracts. It is a small, purpose-built DSL
designed to be **easy to write simple plugins with** while scaling to
**robust, typed, multi-plugin ecosystems**.

This document is the normative grammar and semantics.

## File structure

A BPDL source file represents **one plugin package**. Each file has a
header declaring the package identity, optional `import` directives
referencing other packages, capability constants, then interfaces and
plugin-level declarations (worlds, commands, contributions, extension
points) in any order.

```bpdl
plugin bmux.tabs version 1;

interface tabs-state {
    // items...
}

interface tabs-events {
    // items...
}
```

## Grammar (informal)

`///` documentation lines may precede every declaration (plugin header,
capability, interface, type, field, case, flag, method, operation, world
entry, command, extension point). Plain `//` comments are ignored.

```
schema     := plugin_header import* capability* top_item*
plugin_header
           := "plugin" dotted_ident "version" integer ";"
import     := "import" ident "=" dotted_ident ";"
capability := "capability" ident "=" dotted_ident ";"
top_item   := annotation* ( interface | world | plugin_command
                          | contribution | extension_point
                          | component | cli_command | cli_help
                          | cli_shared | keybinding )

annotation := "@" ident ( "(" ( ident | integer ) ")" )?
              // interface: @capability(NAME) @provider-scoped @access(CLASS) @interface-version(N) @major(N)
              // items:     @reentrant (query) @access(CLASS) (query, command)
              //            @state (events) @default (case)
              // anywhere:  @since(N) @unstable(feature) @deprecated(N)

interface  := "interface" ident "{" ( annotation* interface_item )* "}"
interface_item
           := record | variant | enum | flags | resource | newtype
            | query | command | events

record     := "record" ident "{" field_list? "}"
variant    := "variant" ident "{" variant_case_list? "}"
enum       := "enum" ident "{" enum_case_list? "}"
flags      := "flags" ident "{" ident ( "," ident )* ","? "}"
newtype    := "newtype" ident "=" type ";"
resource   := "resource" ident "{" resource_method* "}"
resource_method
           := "constructor" "(" param_list? ")" ";"
            | "static"? ( "query" | "command" ) ident "(" param_list? ")" "->" type ";"
query      := "query" ident "(" param_list? ")" "->" type ( "emits" type )? ";"
command    := "command" ident "(" param_list? ")" "->" type ( "emits" type )? ";"
events     := "events" type ";"

world      := "world" ident "{" world_item* "}"
world_item := "provide" interface_ref ( "capability" dotted_ident )? ";"
            | "provide" "opaque" ident ( "@" integer )? ":" service_kind
                  "capability" dotted_ident ";"
            | "provide" "capability" dotted_ident ";"
            | "require" "optional"? interface_ref ";"
            | "require" "optional"? "capability" dotted_ident ";"
            | "provide" "feature" dotted_ident ";"
            | "provide" "signal" ident string? ";"
            | "require" "optional"? "plugin" dotted_ident string? ";"
            | "publish" string ( "state" | "stream" )? "forward"? ";"
            | "subscribe" string ( "," string )* ";"
interface_ref
           := ( ident "." )? ident ( "@" integer )?
service_kind
           := "query" | "command" | "events"

plugin_command
           := "command" ident "(" param_list? ")" ( "title" string )? ";"
contribution
           := "contribute" ( ident "." )? ident "@" integer
                  "{" ( ident ":" literal ( "," ident ":" literal )* ","? )? "}"
component  := "component" "{" component_setting* "}"
component_setting
           := ( "name" string | "description" string | "homepage" string
              | "roles" ( "backend" | "frontend" )+
              | "execution" ( "native-fast" | "native-standard" | "interpreter" )
              | "native-abi" string string? | "plugin-api" string string?
              | "provider-priority" integer | "disabled-by-default"
              | "live-reload" | "live-settings"
              | "exact-host"
              | "bundled-only" string ) ";"
cli_command
           := "cli-command" word string ( ";" | "{" cli_item* "}" )
cli_item   := ( "path" word+ | "alias" word+ | "description" string
              | "execution" ( "provider-exec" | "background-task"
                            | "caller-process" | "runtime-hook" )
              | "accepts-repeat" | "forward-help" | "host-instance"
              | "owns-terminal" | "hidden" | "internal" ) ";"
            | ( "option" | "positional" integer | "arg" ) word ":" arg_kind
                  arg_modifier* ";"
arg_kind   := "string" | "integer" | "boolean" | "path" | "choice"
arg_modifier
           := "required" | "multiple" | "trailing-var-arg" | "allow-hyphen-values"
            | "long" string | "short" string | "summary" string
            | "value-name" string | "default" string
            | "values" "(" string ( "," string )* ")"
            | "choice-alias" string string
            | "conflicts-with" "(" word ( "," word )* ")"
cli_help   := "cli-help" string "{" ( ( "summary" string | "order" integer
                                      | "before" string ) ";" )* "}"
cli_shared := "cli-shared-namespace" word ";"
keybinding := "keybinding" ( "runtime" | "global" | "scroll" ) string "="
                  ( string | word string? ) ";"
word       := ident | keyword        // any keyword spelling is a CLI word
extension_point
           := "extension-point" ident "version" integer "{"
                  "data" "{" field_list? "}"
                  ( "interface" "{" ( annotation* ( query | command ) )* "}" )?
              "}"

field      := field_attr* member ":" type   // each attribute at most once
field_attr := "@secret" | "@boxed" | "@default" ( "(" literal ")" )?
variant_case
           := ( "@default" )? member ( "{" field_list "}" | "(" type ")" )?
enum_case  := ( "@default" )? member
member     := ident | keyword        // fields, parameters, cases, flags

type       := primitive
            | named
            | qualified
            | "list" "<" type ">"
            | "map" "<" type "," type ">"
            | "result" "<" type "," type ">"
            | "tuple" "<" type ( "," type )* ">"
            | "stream" "<" type ">"
            | "future" "<" type ">"
            | "own" "<" ( named | qualified ) ">"
            | "borrow" "<" ( named | qualified ) ">"
            | "unit"
            | type "?"

qualified  := ident "." ident           // alias.type-name

primitive  := "bool" | "u8" | "u16" | "u32" | "u64" | "u128"
            | "i8" | "i16" | "i32" | "i64"
            | "f32" | "f64" | "char" | "string" | "bytes" | "uuid" | "json"

literal    := string | integer | "true" | "false" | "[" ( literal ( "," literal )* )? "]"
ident          := [a-zA-Z_] [a-zA-Z0-9_\-]*
dotted_ident   := ident ( "." ( ident | keyword ) )*
integer        := [0-9]+
string         := '"' ( [^"\\\n] | '\"' | '\\' | '\n' | '\t' )* '"'
```

`world`, `resource`, `flags`, `tuple`, `stream`, `future`, `own`, `borrow`,
`provide`, `require`, `opaque`, `contribute`, `extension-point`, `data`,
`title`, `component`, `cli-command`, `cli-help`, `cli-shared-namespace`,
`keybinding`, `feature`, `signal`, `publish` and `subscribe` are contextual:
without their following syntax (for example a `<`
after `stream`) they remain ordinary names, so existing schemas keep using
them as field, type and interface names.

The reserved keywords (`plugin`, `version`, `interface`, `import`,
`record`, `variant`, `enum`, `query`, `command`, `emits`, `events`, `list`,
`map`, `result`, `unit`) are also names wherever only a name can stand: a
record or case field, an operation, resource method, plugin command or
extension point parameter, an enum or variant case, a flag and a
contribution field (`version: u32`, `enum { ... }`). Generated Rust spells a
field or parameter that is a Rust keyword as a raw identifier (`r#enum`,
`r#type`), and serde keeps the BPDL name on the wire.

### Example

```bpdl
/// Files exposed by an example host.
plugin acme.files version 2;

import clock = acme.clock;

capability READ = acme.files.read;

/// File access.
@capability(READ)
@since(1)
interface files {
    /// Permission bits.
    flags mode { read, write, exec }

    /// An open file handle.
    resource file {
        constructor(path: string);
        query size() -> u64;
        static query exists(path: string) -> bool;
    }

    record stat { pair: tuple<u64, char>, mode: mode, modified: clock.instant }

    @deprecated(2) @since(1)
    query stat(f: borrow<file>) -> stat;
    query open(path: string) -> own<file>;
    query lines(path: string) -> stream<string>;
}

interface changes {
    @state events files.stat;
}

/// What the plugin provides and requires.
world files-plugin {
    provide files;
    provide changes capability acme.files.read;
    provide opaque legacy-files@2: command capability acme.files.write;
    require clock.clock;
    require optional capability acme.storage;
}

command cat(path: string, lines: u32?) title "Print a file";

extension-point file-preview version 1 {
    data { id: string, order: u32, label: string? }
    interface { query render(width: u16) -> list<string>; }
}

contribute file-preview@1 { id: "text", order: 10 }
```

## Naming conventions

Identifiers use `kebab-case` (`pane-state`) or `snake_case`
(`pane_state`). The Rust codegen normalizes `kebab-case` → `snake_case`
for field/module names and to `PascalCase` for type/trait names.

An interface's wire identifier defaults to its source name. Add
`@interface-version(N)` when a stable service uses a slash-versioned wire ID:

```bpdl
@capability(CLUSTER_READ)
@interface-version(1)
interface cluster-query {
    query list-clusters() -> list<string>;
}
```

This generates the Rust module `cluster_query` and wire identifier
`cluster-query/v1`. Versions must be positive `u32` integers. An interface may
have at most one `@capability` and one `@interface-version` annotation; their
order is not significant.

### Provider-scoped interfaces

A service interface normally names the one capability guarding it. A
contract that many plugins serve, each under a capability of its own, is
`@provider-scoped` instead and declares no `@capability`: every world that
provides it names its provider's capability, and callers name the capability
of the provider they call. The host routes by capability, kind and interface,
so the providers never collide.

```bpdl
plugin bmux.attach_input version 1;

@provider-scoped
@access(input)
interface attach-input {
    record input-event { event-kind: string, phase: string }
    record input-result { consumed: bool }
    command handle-input(event: input-event) -> input-result;
}
```

```bpdl
plugin example.presentation version 1;
import attach_input = bmux.attach_input;
world presentation {
    provide attach_input.attach-input capability example.presentation.input;
}
```

A world cannot `require` a provider-scoped interface (it requires the
capability of the provider it calls), and provider-scoped operations are
unary for now. The generated bindings bind the capability where it is known:
`service_descriptor(capability)`, `ProvidesScoped<P>` (declared with
`provide_scoped::<dyn I>()`) and `Client::remote(transport, capability)`.
`@provider-scoped` is routing metadata and never enters contract identity.

## Types

### Primitives

| BPDL         | Rust (generated)                                   |
| ------------ | -------------------------------------------------- |
| `bool`       | `bool`                                             |
| `u8` … `u64` | `u8` … `u64`                                       |
| `u128`       | `bmux_plugin_sdk::U128` (`bmux_codec::U128`)       |
| `i8` … `i64` | `i8` … `i64`                                       |
| `f32`, `f64` | `f32`, `f64`                                       |
| `string`     | `String`                                           |
| `bytes`      | `Vec<u8>`                                          |
| `uuid`       | `::switchy_uuid::Uuid`                             |
| `char`       | `char`                                             |
| `json`       | `bmux_plugin_sdk::JsonValue` (`serde_json::Value`) |
| `unit`       | `()`                                               |

`json` is any JSON value: tool arguments, JSON schemas and other payloads a
contract carries without modeling. Typed-stable `bmux_codec` frames carry
it as a self-describing value (objects, arrays, strings, booleans, `null`
and numbers keep their kind), JSON carries it as itself, and WIT carries
it as JSON text (`string`), since WIT has neither a dynamic nor a
recursive type. It cannot be a map key and takes no `@default(literal)`;
`@default` makes it `null` when absent.

`u128` is a `u128` that travels as its decimal string on every wire:
`"340282366920938463463374607431768211455"` in JSON and the same string in
`bmux_codec` frames. serde hands a bare `u128` to `serialize_u128`, which the
codec does not implement and `serde_json::Value` cannot hold above
`u64::MAX` (nor can a JavaScript number above 2^53), so the generated type
is the newtype `U128(pub u128)` (with `new`, `get`, `From<u128>`,
`Display`, `FromStr`, `Ord` and `Hash`), whose serde form is that string. It
round-trips the full range through JSON text, `serde_json::Value`,
typed-stable, stable and positional frames, and works as a map key.
Decoding reads digits only (no sign, no empty string); JSON also accepts a
non-negative integer (`5` reads as `"5"`), and so does the JSON bridge,
which writes the canonical string back. `@default(N)` takes any integer
literal.

### Containers

| BPDL           | Rust (generated)                     |
| -------------- | ------------------------------------ |
| `T?`           | `Option<T>`                          |
| `list<T>`      | `Vec<T>`                             |
| `map<K, V>`    | `::std::collections::BTreeMap<K, V>` |
| `result<T, E>` | `::std::result::Result<T, E>`        |
| `tuple<A, B>`  | `(A, B)`                             |

`map<K, V>` lowers to `BTreeMap` for deterministic JSON key order in
RPC payloads. Keys must be one of `string`, `uuid`, or an integer
primitive (`u8`…`u64`, `u128`, `i8`…`i64`); other key types are rejected at
validation time.

### Qualified references (imports)

A type from another plugin's schema is referenced via
`<alias>.<type-name>`, where the alias is declared at the top of the
file with `import`:

```bpdl
plugin bmux.decoration version 1;

import windows = bmux.tabs;

interface decoration-state {
    command focus-imported-pane(source: windows.pane-state)
        -> result<unit, string>;
}
```

At validation time the alias must be declared; at codegen time the
caller supplies a mapping from alias to Rust crate path (see the
`schema!` macro section below) and the qualified reference is emitted
as `::<crate>::<interface>::<Type>`.

## Items

### `record`

Structs with named fields.

```bpdl
record pane-state {
    id: uuid,
    focused: bool,
    name: string?,
}
```

A record whose every field declares a `@default` also gets an
`impl Default`.

#### Optional fields

An optional field (`T?`) is written only when set: every generated struct
(records, variant case payloads, operation request types and extension
point data and requests) gives it
`#[serde(default, skip_serializing_if = "::core::option::Option::is_none")]`,
so `None` leaves the field off the wire, in JSON and in `bmux_codec` frames
alike (named frames leave it out and count one field fewer; positional
frames, which cannot leave a position out, write it as `None`). Decoding
accepts both an absent field and `null` as `None`, in lenient and `@strict`
records, so frames from a writer that still spells `None` out keep
decoding. Omission is how every optional field is written, not an
attribute, so it does not enter contract identity.

The one exception is an optional field with a `@default(literal)`: an
omitted `None` would decode as `Some(literal)`, so that field keeps writing
`null` for `None` (and an absent field still decodes as the literal).

#### `@strict` records

```bpdl
@strict
record tool-call {
    name: string,
    arguments: json,
    @default timeout-ms: u32,
    @default(["tools"]) tags: list<string>,
    caller: string?,
}
```

A lenient (unannotated) record accepts fields it does not declare, so a
newer writer can add fields, and lets any field of a primitive or container
type be absent (it decodes to that type's default). A `@strict` record fails
closed: decoding refuses an unknown field (`#[serde(deny_unknown_fields)]`)
and requires every field that has no `@default`. An absent `T?` field is
still `None` in both (see Optional fields above). The refusal holds in JSON and
in typed-stable
`bmux_codec` frames, which name their fields, so a provider never sees a
strict request carrying anything it did not declare.

Strictness is declared per record (and per variant, below), not per
interface: it is a property of how one type decodes, a type is shared by
every interface and package that references it, and its identity
(contract identity and `EventPayload::SCHEMA`) is computed from its own
definition. A per-interface default would let one type's meaning depend on
the interface it happens to be declared in, and would hide which types
evolve additively and which fail closed.

#### Field defaults

`@default` before a record field (or a variant case field) makes the field
optional on the wire:

- `@default` uses the type's default: zero, `false`, empty string, list or
  map, `none`, `null` for `json`, the `@default` case of an enum or
  variant, or a record whose every field has a default. Validation refuses
  a type without one.
- `@default(literal)` uses the value: `@default(3)`, `@default(true)`,
  `@default("x")`, `@default(case)` (a case of the field's enum, or a unit
  case of its variant) and lists of those. Integer literals must fit the
  field type. It generates `#[serde(default = "...")]` through a private
  function.

Operation parameters, extension point data and plugin commands take no
`@default`.

#### `@secret` fields

`@secret` before a record field, a variant case field or an operation
parameter keeps its value out of diagnostics: the generated type implements
`Debug` by hand, in the derived layout, printing the field as
`"[REDACTED]"` (a variant's handwritten `Debug` never binds the secret
field). Only `Debug` changes: serde, the wire form and contract identity
are the same as without it, and WIT records it as documentation. It marks
fields only; a type, case or operation cannot be secret.

```bpdl
variant credential {
    @default anonymous,
    token { label: string, @secret value: string },
}
```

#### `@boxed` fields

`@boxed` before a record field or a variant case field holds the value
behind a pointer in generated Rust: `T` becomes `Box<T>`, and `T?` becomes
`Option<Box<T>>`, so an absent value allocates nothing (rather than
`Box<Option<T>>`, which would allocate for `None` too). A `@default` of a
boxed field is boxed (`@default(3) @boxed n: u8?` decodes an absent `n` as
`Some(Box::new(3))`). Use it to keep a large or rarely set payload from
inflating every value of its type, for example an error variant whose
`Result` would otherwise be hundreds of bytes:

```bpdl
variant provider-error {
    rate-limited { @boxed details: rate-limit-details },
    http { status: u16, @boxed body: response-excerpt? },
}
```

serde reads and writes a `Box` as its contents, so the wire form is
exactly the unboxed one: a boxed and an unboxed peer interoperate, and
`@boxed` is not identity-bearing (adding or removing it changes neither
`SERVICE_CONTRACT` nor `EventPayload::SCHEMA`, and no pinned identity
moves). It changes only the generated Rust API, which is the crate's own
semver concern. The JSON bridge carries no trace of it, and WIT records
it as documentation.

`@boxed` refuses a `string`, `bytes`, `list` or `map` field (or an option
of one): those already hold their contents on the heap, so boxing only adds
an allocation (clippy's `box_collection`). Streams, futures and resource
handles are not boxed either. Operation parameters, extension point data
and plugin commands take no `@boxed`. A boxed field still forms a cycle
edge: a required self-reference has no finite value however Rust holds it;
make it `T?` (boxed or not).

### `variant`

Tagged unions. Cases may be unit (`running`), carry a struct-like
payload (`exited { code: i32 }`) or carry one value (`failed(error-detail)`).
By default a variant is externally tagged (`{"exited": {"exit_code": 1}}`,
a unit case as `"running"`), with case names in snake_case. A single unit
case may be marked `@default` to emit an `impl Default`.

#### Value cases

A value case carries a single value of any type, written in parentheses:
`dot(point)`, `many(list<point>)`, `maybe(point?)`, `nested(shape)`,
`count(u32)`. It generates a newtype variant (`Dot(Point)`, a `bytes` or
`list<u8>` value through the codec's byte-buffer adapter), and serde writes
the value where a struct case writes its fields:

| Tagging                   | `dot(point)`                          | `maybe(point?)` with `None`                                 |
| ------------------------- | ------------------------------------- | ----------------------------------------------------------- |
| external                  | `{"dot": {"x": 1, "y": 2}}`           | `{"maybe": null}`                                           |
| `@tag("kind")`            | `{"kind": "dot", "x": 1, "y": 2}`     | not allowed                                                 |
| `@tag("t") @content("c")` | `{"t": "dot", "c": {"x": 1, "y": 2}}` | `{"t": "maybe", "c": null}` (a missing `c` reads as `None`) |

An internally tagged case puts its tag beside its payload's fields, so in a
`@tag` variant without `@content` a value case must carry a record (not an
optional one: serde has no tagged form of `None`), whose fields may not be
named like the tag; the record's own strictness and defaults apply. Use
adjacent tagging to carry any other value. A value case takes no
`@default` and no field attributes (`@secret`, `@boxed`, `@default` belong
to fields; wrap the value in a record for them), and its type forms a cycle
edge like a required field (`neg(expr)` in `variant expr` is refused;
`all(list<expr>)` is fine). WIT lowers it to `case(type)` directly.
Contract identity hashes a variant with any value case under its own item
tag, so variants without one keep their identity.

`@tag("name")` tags internally: the case name becomes a field of the case's
own payload (`{"kind": "exited", "exit_code": 1}`; a unit case is
`{"kind": "running"}`). Adding `@content("name")` tags adjacently:
`{"kind": "exited", "data": {"exit_code": 1}}`. `@strict` makes case
payloads refuse unknown fields. Validation refuses an internally tagged
case field named like the tag.

```bpdl
@strict
@tag("kind")
variant tool-result {
    ok { output: json },
    failed { message: string, @default retryable: bool },
}
```

Internal tagging decodes by buffering the payload and reading the tag from
it. Typed-stable frames support that (they describe their own values), but
serde's buffer has no form for an externally tagged variant with payload
cases (or a `result`, which is one), so an internally tagged variant's
payloads may only reach other `@tag`ged variants, unit-only variants,
records, enums, `json` and the primitives and containers of those.
Validation names the type that breaks this; tag it too, or use adjacent
tagging, which decodes the payload without buffering when the tag comes
first (as every BMUX writer puts it).

```bpdl
variant pane-status {
    @default running,
    exited { exit-code: i32 },
}
```

### `enum`

Pure unit-only tag sets. No payloads. Use `variant` if payloads are
needed. At most one case may be marked `@default`.

```bpdl
enum border-style {
    none,
    @default ascii,
    single,
    double,
}
```

The generated code includes `impl Default for BorderStyle { fn default() -> Self
{ Self::Ascii } }`.

### `query`

Read-only operations. Synchronous-semantics but returned as `async`
from the generated service trait.

```bpdl
query pane-state(id: uuid) -> pane-state?;
```

#### `@reentrant`

By default the host rejects a callback that would re-enter a plugin
instance which already has a live entry on the same call chain (for
example plugin A → plugin B → plugin A). This prevents deadlocks when
the outer entry holds instance locks. A query that is genuinely safe to
re-enter can opt in at the contract level:

```bpdl
@reentrant query current-stream-provenance() -> result<stream-provenance, identity-error>;
```

Only mark a query `@reentrant` when it is stateless or read-only, takes
no instance-exclusive locks, and never blocks on outbound calls.

- `@reentrant` is accepted only directly before `query`. It is a parse
  error on `command` operations, on operations with `emits`
  (streaming), and on any other item.
- An unmarked query keeps its exact canonical contract bytes, so
  existing interface identities and digests do not change. A marked
  query is encoded with a distinct item tag, because the marker changes
  concurrency semantics and so changes the interface identity.
- Codegen emits `REENTRANT_OPERATIONS: &[&str]` in each service
  interface module and carries it in `SERVICE_DESCRIPTOR`
  (`ServiceInterfaceDescriptor::reentrant_operations`). The generated
  `service_declarations()` copies it into
  `PluginService::reentrant_operations`, which is how the host sees it
  without running plugin code. Manifests may omit the field, and it is
  left out of serialized manifests when empty.
- The host marks a nested provider binding re-entrant only when the
  request kind is `query` and the provider's declaration lists that
  operation for the interface. That binding skips only the same-instance
  ancestor rejection. The ancestry depth limit, liveness, admission and
  the one-author-entry-per-invocation checks all still apply.
- A re-entrant entry never waits on instance-local admission (the
  adapter's instance gate or the callback slots). If its ancestor holds
  the gate, or a writer is queued ahead of it, the call fails immediately
  with an `unavailable` error ("reentrant call would deadlock on
  exclusive instance gate") instead of hanging.
- Native dynamic components on callback authority v1 cannot be told an
  entry is a re-entry, so the host rejects re-entrant entries over that
  ABI.

### `command`

Operations that may mutate state. May be fallible via `result<_, _>`.

```bpdl
command focus-pane(id: uuid) -> result<unit, focus-error>;
```

### `events`

Declares the event type emitted by this interface's event stream. An
interface has **at most one** `events` declaration. Subscribers receive
typed events via `PluginEvent::decode_typed(...)` on the plugin host.

```bpdl
events pane-event;
```

### `flags`

A set of independent named booleans. Rust lowers a `flags` type to a
transparent `u64` bit set (flag *i* is bit *i* in declaration order, so at
most 64 flags), with `empty`, `all`, `contains`, `union` and
`from_bits_truncate`.

### `newtype`

A distinct named type around a primitive, so the compiler keeps one kind
of id from being passed where another is expected:

```bpdl
/// Identifies one workflow run.
newtype run-id = string;
newtype task-id = u64;

record run {
    id: run-id,
    by-task: map<task-id, run-id>,
}
```

The inner type is any primitive except `bytes` (a byte buffer has no
transparent byte-buffer encoding). Every wire carries a newtype exactly as
its inner type, so replacing a `string` field with a `string` newtype keeps
the bytes, JSON and stored data identical; a lenient record still lets the
field be absent, and `@default`/`@default(literal)` take the inner type's
default and literals. A newtype of a valid map key primitive is a valid
map key. `newtype` is a contextual keyword, still usable as a name.

Rust lowers it to a `#[serde(transparent)]` tuple struct with a public
field (`pub struct RunId(pub String)`) deriving `Debug`, `Clone`,
`Default`, `PartialEq`, serde, and, by inner type: `Copy` for everything
but `string` and `json`; `Eq`, `Ord` and `Hash` except for floats (and no
`Ord`/`Hash` for `json`). It has `new`, `get` (by value for `Copy`
types, by reference otherwise), `into_inner` for non-`Copy` types,
`From` both ways and `Display`; a `string` newtype's `new` takes any
`impl Into<String>`, and it also has `as_str`,
`From<&str>`, `AsRef<str>` and `Borrow<str>` (a map keyed by it reads with
a `&str`). WIT lowers it to a type alias (`type run-id = string;`).

A newtype is its own named type in contract identity (see below), so
introducing one changes the interface's identity even though the wire does
not change.

### `resource`

A handle type with methods. Values of a resource type are handles:
`own<R>` (or a bare `R`) transfers ownership, `borrow<R>` lends the handle
for one call and is only legal in parameters. `query` methods are
read-only, `command` methods mutate, `static` methods take no receiver and
`constructor` returns a new owned handle.

### `tuple`, `char`, `stream<T>`, `future<T>`

`tuple<A, B, ...>` is a positional product (Rust tuple); `char` is a Unicode
scalar value (Rust `char`). `stream<T>` delivers zero or more values and
`future<T>` exactly one value asynchronously; both may appear in any type
position.

Resources, handles, `stream<T>` and `future<T>` are part of the language,
the IR, contract identity and the WIT lowering. The Rust tier has no
binding for them yet (they need the host handle table and stream
transport): generated Rust fails with an explicit `compile_error!` naming
the construct rather than degrading the contract.

## Documentation and stability

`///` lines document the declaration that follows them. Rust codegen keeps
them on generated types, fields and cases; WIT keeps them as WIT docs.

`@since(N)` and `@deprecated(N)` name package versions (at most the
`plugin ... version` of the file; a deprecation needs an earlier or equal
`@since`), and `@unstable(feature)` gates an item behind a named feature
(and excludes `@since`/`@deprecated`). They lower to the WIT gates
`@since(version = N.0.0)`, `@deprecated(version = N.0.0)` and
`@unstable(feature = ...)`.

Documentation and stability are metadata: neither enters contract
identity.

## Route access (`@access`)

`@access(CLASS)` declares what a service route lets its caller do. The
server checks it for every request on an admitted stream, a stream
accepted from outside the host, such as a paired device's connection.
Requests on local streams are never checked.

`CLASS` is one of:

| Class         | Meaning                                      |
| ------------- | -------------------------------------------- |
| `observe`     | Read state and receive output.               |
| `input`       | Change what runs or what is shown.           |
| `manage`      | Change durable configuration of the runtime. |
| `owner-local` | Never reachable from an admitted stream.     |

Put it on an interface to set the class of every operation, and on a
`query` or `command` to override it for that operation:

```bpdl
@capability(READ) @access(observe)
interface state {
    query get() -> u32;                    // observe
    @access(owner-local) query keys() -> list<string>;
    @reentrant @access(observe) query current() -> u32;
}

@capability(WRITE)
interface edit {
    @access(input) command set(n: u32) -> unit;
    command reset() -> unit;               // undeclared
}
```

- An operation's class is its own `@access`, else its interface's.
- At most one `@access` per interface or operation; a second one, an
  unknown class or a missing argument is a parse error.
- `@access` is accepted only on interfaces and directly before `query` or
  `command`. On any other item (`events`, `record`, ...) it is a parse
  error, and on an interface without queries or commands it is a
  validation error.
- An omitted annotation is not an error. The operation is undeclared:
  codegen emits `ACCESS = None` (or no override entry) and admitted
  streams can never reach it. `provide opaque` services carry no class
  either. Declare a class on every route a remote device should reach.

The permissions plugin decides which classes a remote principal may use,
by the device's role:

| Role        | `observe` | `input` | `manage` | `owner-local` |
| ----------- | --------- | ------- | -------- | ------------- |
| `full`      | yes       | yes     | yes      | no            |
| `view-only` | yes       | no      | no       | no            |

`owner-local` is refused before the permissions plugin is asked, so no
role or authorizer can grant it. A request on an admitted stream is also
refused when no plugin contributes to the host's remote access extension
point (`bmux.host.remote-access/v1`, see `bmux_plugin::host_remote_access`),
and when any contribution refuses it.

Codegen emits `ACCESS: Option<RouteAccess>` and
`OPERATION_ACCESS: &[(&str, RouteAccess)]` in each service interface
module and carries both in `SERVICE_DESCRIPTOR`
(`ServiceInterfaceDescriptor::access` and `operation_access`). Generated
manifests list them as `access` and `operation_access` on each service,
omitted when absent, so the host knows each route's class without running
plugin code.

`@access` is authorization metadata: it does not enter contract identity.
Adding, changing or removing a class keeps the interface's
`SERVICE_CONTRACT` unchanged.

## Plugin declarations

### `world`

A world lists what the plugin provides (`provide`, WIT `export`) and what
it requires (`require`, WIT `import`):

- `provide iface;` serves a local or imported (`alias.iface`) service
  interface. `@N` selects one member of a versioned family. The
  capability comes from the interface's `@capability`; event interfaces
  and `@provider-scoped` interfaces, which declare none, must name it:
  `provide iface capability <id>;`.
- `provide opaque name[@N]: <kind> capability <id>;` routes a service whose
  operations are not modeled in BPDL yet. It carries no contract identity
  and no WIT lowering; every opaque entry is a modeling debt. The Rust
  author API (`impl Plugin`) serves only generated providers, so an author
  plugin cannot serve an opaque entry: model the interface instead.
- `provide capability <id>;` grants a capability that has no service.
- `require [optional] iface;` and `require [optional] capability <id>;`
  name what the plugin calls; an interface requirement contributes the
  interface's capability.

Manifest-only world entries describe the plugin's runtime wiring. They have
no WIT counterpart (they lower to comments) and never affect contract
identity:

- `provide feature <id>;` — a feature id other plugins may require.
- `provide signal <name> ["description"];` — a named readiness signal the
  plugin marks ready during activation (`ready_signals`).
- `require [optional] plugin <id> ["<version-req>"];` — a plugin to
  activate first (`dependencies`; optional means `required = false`).
- `publish "<namespace>/<name>" [state | stream] [forward];` — an event kind
  the plugin publishes: `state` for retained (reactive) delivery, `stream` for
  an ordered stream of opaque frames (a presentation stream,
  `<plugin id>/presentation-stream`), otherwise broadcast; `forward` sends
  every emission to each streaming client.
- `subscribe "<kind>", ...;` — host event kinds delivered to the plugin.

A plugin's package is the BPDL file whose `plugin` id equals the plugin
id: the plugin API crate's schema when one exists, otherwise a
`bpdl/<plugin>.bpdl` in the plugin crate. It declares exactly one world.

### Plugin `command`

A plugin-level `command name(params) title "..."` declares a CLI command.
Parameters must be scalars, optional scalars or `list<string>`; they lower
to long options (`string`, `integer`, `boolean`).

### `component`

Declares the plugin component the package describes: its display `name`
(required to generate a manifest), `description`, `homepage`, component
`roles` (default `backend`), `execution` class (default `native-standard`),
`native-abi`/`plugin-api` version ranges, `provider-priority`,
`disabled-by-default`, `live-reload`, `live-settings`, `exact-host` and
`bundled-only "<reason>"`:

```bpdl
component {
    name "bmux Tabs";
    roles backend;
    execution native-fast;
    bundled-only "uses Tokio tasks and timers directly instead of plug-rt";
}
```

`bundled-only` records how the implementation may be deployed (it uses host
facilities plug-rt does not proxy into a dynamic library), not what it
provides or requires. Removing the constraint is deleting that one line.

`live-reload` says a running host may replace or remove the plugin: its
deactivation stops all its work, releases what it holds outside the process and
leaves nothing the next version cannot take over. Without it, a change to the
plugin waits for a restart.

`live-settings` says the running plugin takes changed settings
(`[plugins.settings.<id>]`). Its backend gets them in the handler it registers
with `Declarations::on_settings`, without which the plugin does not load; its frontend is started again with them in
every attached client, and when it does not start, the client goes on with the
settings before. Without it, changed settings wait for a restart, and bmux says
so.

`exact-host` says the plugin works only with the exact bmux build it was made
with. Leave it out unless the plugin depends on something outside the plugin
interface: without it, every bmux with the same plugin interface loads the
plugin, and with it each bmux release needs a new build.

### `cli-command`, `cli-help`, `cli-shared-namespace`, `keybinding`

`cli-command` declares a CLI command handled with raw argv
(`native_command`); typed commands use plugin-level `command`. The summary
follows the name. `path` sets the CLI path (default: the name), `alias` adds
paths, `hidden` keeps the command out of the CLI (`bmux plugin run` only),
`internal` marks plumbing the plugin dispatches to itself (such as delivering
a prompt's answer) and keeps it out of the CLI and the command palette,
`execution` picks where it runs, `accepts-repeat` allows keyboard
auto-repeat and `forward-help` passes `--help` to the command.
`host-instance` runs the command on the invoking host's own instance of the
plugin (an attachment keeps one activation for its lifetime) instead of a
fresh instance retired when the command returns, so work the command leaves
running, such as an open picker, outlives it; a one-shot CLI still runs it on
a fresh instance. `owns-terminal` says the command reads and draws on the
terminal itself, or that its output is a program's own: the CLI process running
it logs to its file only and prints nothing around it. `@access(...)`
before it is the class a remote caller needs. Arguments are `option NAME:
KIND` (a `--NAME` flag; `long "x"` renames it), `positional N NAME: KIND`
or `arg NAME: KIND`, followed by modifiers:

```bpdl
@access(input)
cli-command new-tab "Create a workspace tab" {
    alias tab new;
    option name: string short "n" value-name "NAME";
    positional 0 target: choice values("left", "right") required;
}
```

CLI ownership is derived: every command claims the first word of each of its
paths as a namespace (`owns_namespaces`), except under a
`cli-shared-namespace WORD;` (a namespace other plugins or the host also
contribute to), where it claims exactly its paths (`owns_paths`). A `hidden`
command without
a `path` is reached only through `bmux plugin run` and claims nothing.
`cli-help "<path>" { summary "..."; order N; before "sibling"; }` sets help
presentation of a contributed leaf or namespace.

`keybinding <runtime|global|scroll> "<key>" = <command> ["<arguments>"];`
proposes a default binding running one of the plugin's commands
(`plugin:<id>:<command> <arguments>`); `= "<action>";` binds any runtime
action verbatim. Validation rejects unknown commands, duplicate keys, paths
claimed twice, repeated flags or positions, choices without values and
conflicts with unknown siblings.

### `extension-point` and `contribute`

An extension point is a host- or plugin-declared contract: a `data`
record every contribution supplies (readable before activation) and an
optional `interface` of operations contributing plugins implement. Its id
is `<package>.<name>/v<version>` and it has its own contract identity.
`contribute name@N { field: literal, ... }` supplies data; validation
checks field names, literal types and required (non-optional) fields. A
literal is a string, integer, `true`/`false`, a `[..]` list, or a bare
name: a case of the field's `enum` (declared in an interface of the
extension point's package, `shutdown: release`). The
generated manifest lists each contribution under `[[extensions]]`: the
extension point id and the data encoded exactly as the runtime encodes the
generated `Data` value (typed-stable `bmux_codec`). `Declarations::validate`
requires a plugin's `extend` calls to match these entries exactly, and each
contribution takes its entry's data.

## Canonical IR and contract identity

After validation the compiler lowers each file into a span-free,
serializable IR (`bmux_plugin_schema::ir::Package`). Every backend reads
the IR: contract identity, the WIT emitter, manifest generation and,
later, other language SDKs. A `PackageSet` holds every package of a
contract closure and resolves imports by package id, like a WIT
`Resolve`. Rust codegen still walks the validated syntax tree.

Interface identity (`SERVICE_CONTRACT`) is a SHA-256 computed from the
IR with the canonical v2 byte scheme documented in
`packages/plugin-schema/src/canonical.rs`. Every construct that existed
before the IR hashes byte-for-byte as before, so all pinned repository
identities (`packages/plugin-schema/tests/fixtures/contract-identities.txt`)
are unchanged. New constructs (flags, resources, tuples, streams, futures,
handles) use type and item tags no earlier schema could produce, which is
why they extend v2 instead of requiring v3. So do wire attributes: a
record or variant declaring `@strict`, `@tag`/`@content` or a field
`@default` is hashed under its own item tag (attributed record 9,
attributed variant 10) with the attributes, a variant with a value case
under item tag 11 (each case's payload marked as fields or a value), a
`newtype` under item tag 12 (its name, then its inner type), and
`json` and `u128` are the primitive keywords `json` and `u128`. A type without
attributes keeps its exact bytes, so only
interfaces that reach an attributed type change identity, and every
attribute change (making a record strict, changing a default value or the
tag name) is a new identity. `@major`, `@access`, field `@secret` and
`@boxed` (diagnostics and Rust representation, never the wire),
documentation and stability gates are not identity-bearing. Ambiguous or
unresolved imported
names produce empty evidence, never a guess.

A newtype hashes as a named definition reached through a reference, not
as its inner type. Identity names a contract's types, not only its bytes
(record names are not on the wire either, yet renaming a record is a new
identity), and the generated Rust of `id: run-id` differs from `id:
string`: a caller compiled against one does not type-check against the
other. So introducing a newtype, renaming one or changing its inner type
is a new identity, while existing contracts, which contain no newtypes,
keep theirs.

Contract evolution is exact identity plus multi-version adapters: a wire
change is a new `@interface-version`, and providers serve each version
they support. Additive compatibility is not inferred.

`@major(N)` records the contract major of an interface whose wire id has
no `/vN` suffix (legacy ids such as `presenter-view-v2`). Versioned
interfaces use their version as their major; everything else is major 1.

## WIT lowering

`bmux_plugin_schema::wit::emit` lowers a package to WIT
(`plugin a.b version N` becomes `package a:b@N.0.0`). Records, enums,
flags and resources map directly; a `newtype` becomes a type alias of its
inner type; variant case payloads become
`<variant>-<case>` records and value cases keep their type (`dot(point)`);
`uuid` and `u128` become `tuple<u64, u64>`
(WIT has no 128-bit integer), `bytes`
`list<u8>`, `map<K, V>` `list<tuple<K, V>>`; streaming operations return
`tuple<stream<E>, future<R>>`; `events T` becomes `subscribe: func() ->
stream<T>`; worlds map `provide`/`require` to `export`/`import`;
extension points become `<name>-vN` interfaces and plugin commands a
`plugin-commands` interface. Capabilities, retained-state delivery and
`@secret` survive as documentation; opaque services, bare capabilities
and contributions as comments. `json` lowers to `string` (JSON text).
`@strict`, `@tag`/`@content` and `@default` keep the lowered shape and are
recorded as documentation: the canonical ABI is positional and carries
every field, so it is strict by construction, has no tag field and never
needs a default.

WIT worlds cannot export an interface that other exports `use` types
from, so an interface holding both types and operations lowers to
`<name>-types` (its types) plus `<name>` (operations only, `use`-ing the
types). Functions and types share one WIT namespace per interface, so
name clashes resolve deterministically, never by renaming the wire-facing
BPDL name:

- In a split interface, a function keeps its BPDL name and a clashing
  imported type is brought in under an alias prefixed with its owning
  interface: `stat: func(...)` with `use files-types.{stat as files-stat}`.
  The same alias rule applies to any `use` of a type whose name is
  already taken locally.
- In an unsplit interface (a type and a function declared together), the
  function takes a `-fn` suffix (`stat-fn`).

Lowering never affects contract identity, which is computed from the IR.

`packages/plugin-schema/tests/repo_contracts.rs` lowers every repository
contract schema and validates the result with the reference `wit-parser`.
`cargo run -p bmux_plugin_schema --example emit -- --wit <file>` prints
the lowering of a self-contained schema.

## Manifest generation

Plugin manifests are generated from BPDL alone;
`bmux_plugin_schema::manifest::generate` reads the package and the
implementing crate's Cargo version (`Release`). There is no hand-written
manifest input:

| Key                                                                                                                                                                                            | Generated from                                                                 |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------ |
| `id`                                                                                                                                                                                           | the package id                                                                 |
| `version`                                                                                                                                                                                      | the implementing crate's Cargo version (`CARGO_PKG_VERSION`)                   |
| `name`, `description`, `homepage`, `execution_class`, `component_roles`, `bundled_only`, `native_abi`, `plugin_api`, `provider_priority`, `enabled_by_default`, `live_reload`, `live_settings` | `component { ... }`                                                            |
| `services`                                                                                                                                                                                     | `provide` entries (capability, kind, `@reentrant` operations, `@access`)       |
| `contracts`                                                                                                                                                                                    | each provided service: wire id, major (`@interface-version`, `@major`, else 1) |
| `provided_capabilities`                                                                                                                                                                        | provided services and `provide capability`                                     |
| `required_capabilities`                                                                                                                                                                        | `require` entries                                                              |
| `optional_capabilities`                                                                                                                                                                        | `require optional` entries                                                     |
| `provided_features`                                                                                                                                                                            | `provide feature`                                                              |
| `ready_signals`                                                                                                                                                                                | `provide signal`                                                               |
| `dependencies`                                                                                                                                                                                 | `require [optional] plugin`                                                    |
| `event_publications`                                                                                                                                                                           | `publish`                                                                      |
| `event_subscriptions`                                                                                                                                                                          | `subscribe`                                                                    |
| `commands`                                                                                                                                                                                     | plugin-level `command` and `cli-command` declarations                          |
| `owns_namespaces`, `owns_paths`                                                                                                                                                                | command paths and `cli-shared-namespace`                                       |
| `cli_help`                                                                                                                                                                                     | `cli-help`                                                                     |
| `keybindings`                                                                                                                                                                                  | `keybinding`                                                                   |
| `extensions`                                                                                                                                                                                   | `contribute`                                                                   |
| `service_schemas`                                                                                                                                                                              | provided query and command interfaces and the IR of what they reach, see below |

`service_schemas` makes a plugin's contracts reachable at run time by
callers that hold JSON rather than generated types: `interfaces` names each
provided query or command interface and its package, and `packages` holds,
as JSON, the IR of every wire definition they reach
(`json_bridge::contract_closure`: their operations and events and the types
those reach across interfaces and imports, without documentation or
anything else off the wire), shared by all of them.
`json_bridge::manifest_service(manifest, interface)`
reads one, checks that it reproduces the interface's contract identity (and
the manifest's `modeled_service_contracts` evidence when present), and
converts JSON requests to the exact typed-stable payload the operation's
generated request type encodes, and responses back. The conversion follows
the generated serde attributes: `@strict` refuses unknown fields and
requires undefaulted ones, `@default` fills absent fields, unset optional
fields are left out (and read absent or `null`), `@tag`/`@content` pick the
tagging and `json` crosses as itself; whatever the generated type refuses,
the bridge refuses. `bmux plugin invoke <plugin> <interface>
<operation> [JSON]` is built on it.

Installation-local keys — `entry`, `runtime` and the optional
`artifact_sha256` pin — are written by packaging into the installed sidecar
`plugin.toml`, never declared in BPDL. Interpreter (process) plugins without
a Rust crate, such as `examples/process-plugin-python`, ship that sidecar as
written.

A plugin crate generates its manifest at compile time:

```rust
// Package in a plugin API crate (which exports it with `export: export_schema`).
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_tabs_plugin_api::export_schema,
            crate_path: ::bmux_tabs_plugin_api,
        },
    }
}

// Package in the plugin crate itself.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/clipboard-plugin.bpdl",
        manifest: true,
    }
}
```

Both emit `PLUGIN_ID`, `PLUGIN_MANIFEST` (passed to the plugin
definition, embedded in dynamic artifacts and published by
`scripts/package-plugin.py --install-root` as the sidecar `plugin.toml`,
so the host reads it without running plugin code) and `provides`, which
re-exports exactly the provided interfaces. Providers name their
interfaces through it, so an interface the world does not declare fails
to compile:

```rust
use crate::declaration::provides::workspaces_state::v1::WorkspacesState;
d.provide::<dyn WorkspacesState>();
```

## Code generation

The `bmux_plugin_schema_macros::schema!` proc macro takes a braced
argument block:

```rust
// Simple schema with no imports.
bmux_plugin_schema_macros::schema! {
    source: "bpdl/tabs-plugin.bpdl",
}

// Schema that imports types from another plugin.
bmux_plugin_schema_macros::schema! {
    source: "bpdl/decoration-plugin.bpdl",
    imports: {
        windows: {
            source: "../tabs-plugin-api/bpdl/tabs-plugin.bpdl",
            crate_path: ::bmux_tabs_plugin_api,
        },
    },
}
```

The macro expands to a module containing:

- One submodule per `interface` (its name normalized to snake_case).
- Each submodule contains:
  - Rust structs for each `record` (serde-derived; a `@boxed` field as
    `Box<T>` or `Option<Box<T>>`).
  - Rust enums for each `variant` (tagged, snake_case serde rename; a value
    case is a newtype variant).
  - Rust enums for each `enum` (tagged, snake_case serde rename).
  - `impl Default` for any `enum` or `variant` with a `@default` case.
  - A `pub const INTERFACE_ID: &str = "<interface-name>"` matching the
    BPDL name verbatim.
  - A `pub trait <PascalName>Service` that bundles all queries and
    commands as async methods returning
    `Pin<Box<dyn Future<...> + Send>>`. Consumers call through
    `&dyn Service`; providers `impl` the trait directly.

  - For an interface with a capability and operations, a `v<N>` module of
    author bindings generated from the canonical IR: an async provider
    trait (`counter_commands::v1::CounterCommands`, methods taking
    `&author::Call`), a typed `Client` (direct bundled calls or any
    transport through the checked codec), a `dispatch` adapter for
    `PluginInstance::invoke`, a `Portable<P>` checked adapter, `register`
    for the typed registry, and `Provides`/`RequiredInterface` markers.
    An `events` payload defined in the package implements
    `author::ContractEvent`.
- A `commands` module (typed `<Name>Args` and `CommandDecl` constants) for
  plugin-level `command` declarations.
- An `extension_points` module (`<name>_v<N>`: `Data`, `Behavior`,
  `Request`, `Point`) for `extension-point` declarations.

Every schema also gets a `Contract` type implementing
`bmux_plugin_sdk::PluginContract`, and `service_declarations()`. A schema
whose interfaces only declare types gets them too, empty. Generated code
compiles without warnings both as a macro expansion and when a build script
writes `codegen_rust::emit`'s text and `include!`s it (where rustc reports
lints a macro expansion hides).

`codegen_rust::emit_types(schema, imports)` emits only the data types
(records, variants, enums, flags and newtypes, with their serde, `Default` and
redacted
`Debug` code) and the interface identity, in the same per-interface modules,
and none of the other items above. The identity is every plain constant of
the full emission: the `capabilities` module, and in each interface module
`SERVICE_CONTRACT`, `INTERFACE_ID`, the `OP_*` operation ids and, for an
`events` interface, `EVENT_KIND` or `STATE_KIND` with its `EventPayload` or
`StatePayload` alias. They have the full emission's paths, values and types:
the identifier newtypes live in `bmux_plugin_ident`, which `bmux_plugin_sdk`
re-exports, so code naming `contract::INTERFACE_ID` builds against either
emission. Service descriptors, `ACCESS`, service traits, clients and
endpoints need the SDK and stay out. Its output references no plugin SDK or
IPC crate (`json` is `::serde_json::Value`, `u128` is `::bmux_codec::U128`,
`uuid` stays `::switchy_uuid::Uuid`, the identifiers are
`::bmux_plugin_ident::*`), so a crate that reads and writes contract values
without hosting or calling the plugin's services (a browser frontend built
for `wasm32-unknown-unknown`, say) can `include!` it with only `serde`,
`serde_json` and `bmux_plugin_ident` (plus `bmux_codec`, which builds without
the SDK, when the schema uses `bytes` or `u128`, and `switchy_uuid` for
`uuid`).

With `manifest:` (or `plugin_manifest!`) the macro also emits `PLUGIN_ID`,
`PLUGIN_MANIFEST`, `SERVICE_CONTRACTS` and the `provides`/`requires`
modules. See `docs/plugin-author-api.md` for how the author API consumes
these items.

Qualified type references are resolved against the `imports` table.
For the example above, `windows.pane-state` emits as
`::bmux_tabs_plugin_api::tabs_state::PaneState`.

### Inline schemas

For small self-contained schemas and proc-macro tests, a sibling
`schema_inline!` macro takes the BPDL source as a string literal
without touching the filesystem:

```rust
bmux_plugin_schema_macros::schema_inline!(r#"
    plugin my.plugin version 1;
    interface iface { record r { id: uuid } }
"#);
```

Only the single-schema form is supported; imports require `schema!`.

## Semantic rules (validated at compile time)

- Plugin id must be non-empty.
- Import aliases within a single schema must be unique.
- Type names are unique within an interface.
- All `Named` type references must resolve to a declared type in the
  same interface.
- Qualified type references (`alias.type-name`) must reference a
  declared `import` alias. When the `schema!` macro supplies the
  imported schema, the type must also exist in that schema.
- Variant case names are unique within their variant.
- Enum case names are unique within their enum.
- At most one case per `enum` or `variant` may be annotated `@default`.
- A value case carries exactly one type; in an internally tagged variant
  (`@tag` without `@content`) that type must be a record that names no
  field like the tag.
- `@default` on a variant case is legal only when the case is unit
  (no payload).
- `@default` and `@boxed` annotate only record and variant case fields;
  `@boxed` never holds a `string`, `bytes`, `list`, `map`, stream, future
  or handle (nor an option of one).
- Operation names (queries + commands) share a namespace and must be
  unique within an interface.
- An interface declares at most one `events` item.
- `@reentrant` may only annotate a non-streaming `query`.
- `@access` may only annotate an interface, a `query` or a `command`; an
  interface carrying it must declare at least one query or command.
- A service interface declares `@capability(NAME)` unless it is
  `@provider-scoped`; a `@provider-scoped` interface declares no
  `@capability`, at least one query or command, and no streaming operation.
  A world providing it names the capability; no world may `require` it.
- `map<K, _>` keys must be one of `string`, `uuid`, or an integer
  primitive (`u8`…`u64`, `u128`, `i8`…`i64`), or a newtype of one.
- A `newtype` wraps a primitive other than `bytes`, and takes no
  annotations but documentation and stability gates. Its inner type
  names no other type, so newtypes form no cycles.
- `record`/`variant` types must be acyclic in their required fields.
  Cycles through `T?`, `list<T>`, or `map<_, T>` *value* position are
  allowed because the generated Rust compiles; direct `T` fields
  (including via `result<T, _>` or `result<_, T>`) form cycle edges
  and are rejected, `@boxed` or not (such a value would be infinite).

Validation is performed by `bmux_plugin_schema::validate` (or
`validate_with_imports` for full cross-schema resolution) and produces
`Error::Validate` with a descriptive message on failure.

## Runtime registry

`bmux_plugin_schema::registry::SchemaRegistry` is the in-memory store
the plugin host uses at load time:

```rust
let mut reg = SchemaRegistry::new();
reg.register(windows_schema_source)?;
reg.register(decoration_schema_source)?;
reg.check_compatibility("bmux.tabs", "bmux.decoration", "tabs-events")?;
```

`check_compatibility` returns `Err(Vec<CompatError>)` listing every
facet that doesn't match — version mismatches, missing interfaces,
missing operations, and operation signature disagreements.

## Future extensions (not yet supported)

Planned additions, each additive:

- Rust bindings for resources, handles, `stream<T>` and `future<T>` (needs
  the host handle table and stream transport).
- Rust codegen from the IR instead of the syntax tree.
- Default values on record fields (with serde `#[serde(default)]`).

## Example — windows plugin

See `plugins/tabs-plugin-api/bpdl/tabs-plugin.bpdl` for the
production schema defining the windows plugin's complete public API
(three interfaces: state queries, commands, and a pane-event stream).
