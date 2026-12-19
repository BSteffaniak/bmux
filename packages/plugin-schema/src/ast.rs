//! Typed AST for a BPDL schema.
//!
//! A [`Schema`] represents a complete `.bpdl` file. It carries the plugin
//! header (`plugin <id> version <n>;`), optional [`Import`]s referencing
//! other plugin schemas, and a list of [`Interface`] blocks. Each
//! interface defines user types (records, variants, enums) and
//! operations (queries, commands, and at most one event stream).

use crate::Span;

/// Complete parsed schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schema {
    pub plugin: PluginHeader,
    /// `import <alias> = <plugin.id>;` directives. Resolved against a
    /// caller-provided imports table at validation and codegen time.
    pub imports: Vec<Import>,
    /// `capability <NAME> = <capability.id>;` declarations emitted as
    /// typed [`bmux_plugin_sdk::CapabilityId`] constants.
    pub capabilities: Vec<CapabilityDecl>,
    pub interfaces: Vec<Interface>,
    /// `world <name> { ... }` blocks: what this plugin provides and requires.
    pub worlds: Vec<World>,
    /// Plugin-level `command <name>(...)` declarations (CLI commands).
    pub commands: Vec<PluginCommand>,
    /// Declarative `contribute <extension-point> { ... };` data.
    pub contributions: Vec<Contribution>,
    /// Host- or plugin-declared `extension-point <name> version <n> { ... }`.
    pub extension_points: Vec<ExtensionPoint>,
    /// Manifest-only declarations: `component`, `cli-command`, `cli-help`,
    /// `cli-shared-namespace` and `keybinding`.
    pub surface: crate::component::PluginSurface,
}

/// `///` documentation lines attached to the following declaration.
///
/// Documentation is metadata only: it never enters contract identity.
pub type Docs = Vec<String>;

/// Feature-gate and lifecycle annotations (`@since`, `@unstable`,
/// `@deprecated`). Like documentation they are metadata only and never
/// enter contract identity; they lower to the matching WIT gates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stability {
    /// `@since(N)`: the package version that introduced the item.
    pub since: Option<u32>,
    /// `@unstable(feature-name)`: the item exists only behind a feature.
    pub unstable: Option<String>,
    /// `@deprecated(N)`: the package version that deprecated the item.
    pub deprecated: Option<u32>,
}

impl Stability {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.since.is_none() && self.unstable.is_none() && self.deprecated.is_none()
    }
}

/// The plugin header: `plugin <dotted.id> version <n>;`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginHeader {
    pub docs: Docs,
    pub plugin_id: String,
    pub version: u32,
    pub span: Span,
}

/// An `import <alias> = <plugin.id>;` declaration at the top of a schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// Local alias used in qualified type references (`windows.pane-state`).
    pub alias: String,
    /// The imported plugin's `plugin <id>` value.
    pub plugin_id: String,
    pub span: Span,
}

/// A named capability constant declared at schema top level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityDecl {
    pub docs: Docs,
    /// Rust constant name emitted under `pub mod capabilities`.
    pub name: String,
    /// Canonical capability id, for example `bmux.foo.read`.
    pub id: String,
    pub span: Span,
}

/// An `interface <name> { ... }` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub docs: Docs,
    pub stability: Stability,
    pub name: String,
    /// Optional wire-version suffix for the generated service identifier.
    /// `@interface-version(1) interface foo` produces `foo/v1` while
    /// retaining `foo` as the source/module name.
    pub interface_version: Option<u32>,
    /// `@major(N)`: contract major of an interface whose wire id carries no
    /// `/vN` suffix (legacy ids such as `presenter-view-v2`). Negotiation
    /// metadata only; it never enters wire identity.
    pub major: Option<u32>,
    /// Capability constant required to invoke this service interface.
    /// Present only for query-only or command-only interfaces.
    pub capability: Option<String>,
    /// `@provider-scoped`: a service interface without `@capability`. Each
    /// world that provides it names the capability guarding its provider
    /// (`provide iface capability <id>;`), so many plugins serve one
    /// contract, each under its own capability; callers name the provider's
    /// capability when they call. Routing metadata only; never wire identity.
    pub provider_scoped: bool,
    /// `@access(class)`: the route access class of every operation that does
    /// not override it. Authorization metadata only; never wire identity.
    pub access: Option<Access>,
    pub items: Vec<InterfaceItem>,
    pub span: Span,
}

/// Route access class from `@access(observe|input|manage|owner-local)`.
///
/// Streams admitted from outside the host may reach a route only when its
/// class is declared, is not `owner-local`, and the host's authorizer allows
/// the class for the stream's principal. Local streams are not checked.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Access {
    /// Read state and receive output.
    Observe,
    /// Change what runs or what is shown.
    Input,
    /// Change durable configuration of the runtime.
    Manage,
    /// Never reachable from an admitted stream.
    OwnerLocal,
}

impl Access {
    /// Every class.
    pub const ALL: [Self; 4] = [Self::Observe, Self::Input, Self::Manage, Self::OwnerLocal];

    /// BPDL spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Input => "input",
            Self::Manage => "manage",
            Self::OwnerLocal => "owner-local",
        }
    }

    /// Parse a BPDL spelling.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|access| access.as_str() == value)
    }

    /// Variant name of the matching `bmux_plugin_sdk::RouteAccess`.
    #[must_use]
    pub const fn rust_variant(self) -> &'static str {
        match self {
            Self::Observe => "Observe",
            Self::Input => "Input",
            Self::Manage => "Manage",
            Self::OwnerLocal => "OwnerLocal",
        }
    }
}

/// Items allowed inside an `interface { ... }` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterfaceItem {
    Record(RecordDef),
    Variant(VariantDef),
    Enum(EnumDef),
    /// `flags <name> { a, b }`: a set of named booleans.
    Flags(FlagsDef),
    /// `resource <name> { ... }`: a handle type with methods.
    Resource(ResourceDef),
    /// `newtype <name> = <primitive>;`: a distinct named wrapper whose wire
    /// form is exactly its inner type's.
    Newtype(NewtypeDef),
    Query(Operation),
    Command(Operation),
    /// Declares the event type emitted by this interface's event stream.
    /// An interface has at most one event declaration.
    Events(EventsDecl),
}

/// An event-stream declaration. The delivery mode distinguishes
/// one-shot broadcast events (default) from state channels that
/// retain the latest value and replay it to late subscribers.
///
/// - `@state events T;` → [`DeliveryMode::State`]
/// - `events T;` → [`DeliveryMode::Broadcast`] (default)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventsDecl {
    pub docs: Docs,
    pub stability: Stability,
    pub ty: TypeRef,
    pub delivery: DeliveryMode,
    pub span: Span,
}

/// Delivery semantics for an interface's event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeliveryMode {
    /// Classic broadcast: emissions fan out to current subscribers.
    /// Late subscribers miss prior emissions. Suitable for transient
    /// events (bell, recording-started, per-tick updates).
    #[default]
    Broadcast,
    /// Reactive state channel: the most-recently-published value is
    /// retained and replayed synchronously to new subscribers before
    /// any live updates. Suitable for shared state (focused pane,
    /// zoom status, session list).
    State,
}

/// A `record <name> { field: type, ... }` definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordDef {
    pub docs: Docs,
    pub stability: Stability,
    pub name: String,
    /// `@strict`: decoding refuses fields the record does not declare, and
    /// only fields with an explicit `@default` may be absent (optional
    /// `T?` fields may always be absent). Wire semantics, so part of the
    /// record's identity when set.
    pub strict: bool,
    pub fields: Vec<Field>,
    pub span: Span,
}

/// A single field inside a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub docs: Docs,
    /// Diagnostic-only: redact Debug without altering serialization.
    pub secret: bool,
    /// `@boxed`: generated Rust holds the value behind a `Box` (`T?` as
    /// `Option<Box<T>>`). Representation only: the wire and contract
    /// identity are unchanged. Only record fields and variant case fields
    /// take it.
    pub boxed: bool,
    /// `@default` / `@default(literal)`: the value a decoder uses when the
    /// field is absent. Only record fields and variant case fields take one.
    pub default: Option<FieldDefault>,
    pub name: String,
    pub ty: TypeRef,
    pub span: Span,
}

/// What a field decodes to when it is absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldDefault {
    /// `@default`: the type's own default (zero, empty, `none`, the
    /// `@default` case, or a record whose every field has a default).
    Type,
    /// `@default(literal)`: this value.
    Value(Literal),
}

/// How a variant's case is represented in self-describing encodings
/// (JSON, typed-stable `bmux_codec`). WIT and the canonical ABI are
/// positional and carry every representation the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VariantTagging {
    /// `@tag("name")`: the case name is a field of the case's own payload
    /// record (`{"name": "case", ...fields}`).
    Internal { tag: String },
    /// `@tag("name") @content("data")`: `{"name": "case", "data": {...}}`.
    Adjacent { tag: String, content: String },
}

/// A `variant <name> { case-a, case-b { field: type }, ... }` definition.
/// Variants are tagged unions; cases may carry payload fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantDef {
    pub docs: Docs,
    pub stability: Stability,
    pub name: String,
    /// `@strict`: payload fields refuse unknown fields, as a strict record.
    pub strict: bool,
    /// `None` is the default external tagging (`{"case": {...}}`).
    pub tagging: Option<VariantTagging>,
    pub cases: Vec<VariantCase>,
    pub span: Span,
}

/// A single case in a variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantCase {
    pub docs: Docs,
    pub name: String,
    /// Empty for unit cases (`focused`) and value cases, non-empty for
    /// struct-like cases (`exited { code: i32 }`).
    pub payload: Vec<Field>,
    /// The single value a value case carries (`failed(error-detail)`, Rust
    /// `Failed(ErrorDetail)`); `None` for unit and struct-like cases.
    pub value: Option<TypeRef>,
    /// Marked `@default`. Only legal for unit cases.
    pub is_default: bool,
    pub span: Span,
}

impl VariantCase {
    /// Whether the case carries nothing (neither fields nor a value).
    #[must_use]
    pub fn is_unit(&self) -> bool {
        self.payload.is_empty() && self.value.is_none()
    }
}

/// An `enum <name> { case-a, case-b }` definition. Enums are unit-only
/// tagged sets with no payload; use `variant` if payload is needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDef {
    pub docs: Docs,
    pub stability: Stability,
    pub name: String,
    pub cases: Vec<EnumCase>,
    pub span: Span,
}

/// A single case in an enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumCase {
    pub docs: Docs,
    pub name: String,
    /// Marked `@default`. At most one per enum.
    pub is_default: bool,
    pub span: Span,
}

/// A `query`, `command`, or request-scoped streaming `command ... emits ...`
/// declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    pub docs: Docs,
    pub stability: Stability,
    pub name: String,
    pub params: Vec<Field>,
    pub returns: TypeRef,
    /// Event frame type emitted by a request-scoped streaming operation.
    ///
    /// This is distinct from [`InterfaceItem::Events`], which models ambient
    /// interface event streams. `emits` belongs to the invocation that started
    /// the operation and must produce zero or more typed event frames followed
    /// by exactly one final response frame.
    pub emits: Option<TypeRef>,
    /// `@reentrant` contract opt-in: the provider promises this query may be
    /// entered while another callback entry of the same plugin instance is
    /// still active on the same call chain (stateless/read-only, takes no
    /// instance-exclusive locks, never blocks on outbound calls). Only legal on
    /// non-streaming `query` operations. It changes concurrency semantics, so
    /// it is part of the canonical contract identity when set.
    pub reentrant: bool,
    /// `@access(class)` override of the interface's access class.
    pub access: Option<Access>,
    pub span: Span,
}

/// A type reference. Either a primitive, a user-defined name, a container,
/// an option, or a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeRef {
    /// Built-in primitive types.
    Primitive(Primitive),
    /// Reference to a record/variant/enum defined in the same interface.
    Named(String),
    /// Qualified reference to a type in an imported schema:
    /// `<alias>.<type-name>`.
    Qualified { alias: String, name: String },
    /// `T?` — nullable.
    Option(Box<TypeRef>),
    /// `list<T>` — variable-length sequence.
    List(Box<TypeRef>),
    /// `map<K, V>` — keyed collection. Lowered to `BTreeMap<K, V>` in
    /// Rust codegen to guarantee deterministic iteration order.
    Map(Box<TypeRef>, Box<TypeRef>),
    /// `result<T, E>` — typed success/error.
    Result(Box<TypeRef>, Box<TypeRef>),
    /// `unit` — empty payload / void.
    Unit,
    /// `tuple<A, B, ...>` — positional product type.
    Tuple(Vec<TypeRef>),
    /// `stream<T>` — zero or more values delivered asynchronously.
    Stream(Box<TypeRef>),
    /// `future<T>` — exactly one value delivered asynchronously.
    Future(Box<TypeRef>),
    /// `own<R>` — an owned handle to resource `R`. A bare reference to a
    /// resource type means the same thing.
    Own(Box<TypeRef>),
    /// `borrow<R>` — a handle to resource `R` borrowed for one call.
    Borrow(Box<TypeRef>),
}

/// Primitive scalar types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Primitive {
    Bool,
    U8,
    U16,
    U32,
    U64,
    /// A `u128`, carried as its decimal string on every wire (Rust:
    /// `bmux_plugin_sdk::U128`).
    U128,
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
    String,
    Bytes,
    Uuid,
    Char,
    /// Any JSON value (`null`, booleans, numbers, strings, arrays and
    /// objects): tool arguments, schemas and other payloads the contract
    /// does not model. Rust: `bmux_plugin_sdk::JsonValue`.
    Json,
}

impl Primitive {
    #[must_use]
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::U8 => "u8",
            Self::U16 => "u16",
            Self::U32 => "u32",
            Self::U64 => "u64",
            Self::U128 => "u128",
            Self::I8 => "i8",
            Self::I16 => "i16",
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::F32 => "f32",
            Self::F64 => "f64",
            Self::String => "string",
            Self::Bytes => "bytes",
            Self::Uuid => "uuid",
            Self::Char => "char",
            Self::Json => "json",
        }
    }

    #[must_use]
    pub fn from_keyword(keyword: &str) -> Option<Self> {
        Some(match keyword {
            "bool" => Self::Bool,
            "u8" => Self::U8,
            "u16" => Self::U16,
            "u32" => Self::U32,
            "u64" => Self::U64,
            "u128" => Self::U128,
            "i8" => Self::I8,
            "i16" => Self::I16,
            "i32" => Self::I32,
            "i64" => Self::I64,
            "f32" => Self::F32,
            "f64" => Self::F64,
            "string" => Self::String,
            "bytes" => Self::Bytes,
            "uuid" => Self::Uuid,
            "char" => Self::Char,
            "json" => Self::Json,
            _ => return None,
        })
    }

    /// Is this primitive a legal `map<K, _>` key type?
    ///
    /// Allowed: string, uuid, all integer primitives. Disallowed:
    /// `bool` (tiny domain, usually a mistake), floats (not `Ord`),
    /// `bytes` (large keys in RPC payloads is almost always wrong).
    #[must_use]
    pub const fn is_valid_map_key(self) -> bool {
        matches!(
            self,
            Self::U8
                | Self::U16
                | Self::U32
                | Self::U64
                | Self::U128
                | Self::I8
                | Self::I16
                | Self::I32
                | Self::I64
                | Self::String
                | Self::Uuid
        )
    }
}

/// A `newtype <name> = <type>;` definition: a distinct named type whose
/// wire form is exactly its inner type's (Rust: a `#[serde(transparent)]`
/// tuple struct). Validation admits only primitive inner types other than
/// `bytes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewtypeDef {
    pub docs: Docs,
    pub stability: Stability,
    pub name: String,
    pub inner: TypeRef,
    pub span: Span,
}

/// A `flags <name> { a, b, c }` definition: a set of independent booleans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagsDef {
    pub docs: Docs,
    pub stability: Stability,
    pub name: String,
    pub flags: Vec<FlagDef>,
    pub span: Span,
}

/// One named flag in a [`FlagsDef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagDef {
    pub docs: Docs,
    pub name: String,
    pub span: Span,
}

/// A `resource <name> { ... }` definition. Values of a resource type are
/// handles (`own<R>` / `borrow<R>`), never copied state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceDef {
    pub docs: Docs,
    pub stability: Stability,
    pub name: String,
    pub methods: Vec<ResourceMethod>,
    pub span: Span,
}

/// How a resource method is invoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceMethodKind {
    /// `constructor(params);` — returns a new owned handle.
    Constructor,
    /// `query name(params) -> T;` — read-only method on a borrowed handle.
    Query,
    /// `command name(params) -> T;` — mutating method on a borrowed handle.
    Command,
    /// `static query name(params) -> T;` — no receiver, read-only.
    StaticQuery,
    /// `static command name(params) -> T;` — no receiver, mutating.
    StaticCommand,
}

/// One method of a [`ResourceDef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceMethod {
    pub docs: Docs,
    pub stability: Stability,
    pub kind: ResourceMethodKind,
    /// `constructor` for constructors.
    pub name: String,
    pub params: Vec<Field>,
    /// `None` for constructors.
    pub returns: Option<TypeRef>,
    pub span: Span,
}

/// A `world <name> { ... }` block. Worlds list what the plugin provides
/// (exports) and what it requires from the host or other plugins (imports).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct World {
    pub docs: Docs,
    pub stability: Stability,
    pub name: String,
    pub items: Vec<WorldItem>,
    pub span: Span,
}

/// Reference to an interface from a world: `name` or `alias.name`, with an
/// optional `@N` wire version selecting one member of a versioned family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceRef {
    /// Import alias, or `None` for an interface of this schema.
    pub alias: Option<String>,
    pub name: String,
    pub version: Option<u32>,
    pub span: Span,
}

/// Service kind of an opaque (not yet BPDL-modeled) provided service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKindDecl {
    Query,
    Command,
    Events,
}

/// One entry in a [`World`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorldItem {
    /// `provide <iface> [capability <id>];` — the plugin serves this
    /// interface. A capability may only be given for interfaces that do
    /// not declare one (event interfaces), and is then required.
    Provide {
        docs: Docs,
        interface: InterfaceRef,
        capability: Option<String>,
        span: Span,
    },
    /// `provide opaque <name>[@N]: <kind> capability <id>;` — a routed
    /// service whose operations are not modeled in BPDL yet. It carries no
    /// contract identity and has no WIT lowering.
    ProvideOpaque {
        docs: Docs,
        name: String,
        version: Option<u32>,
        kind: ServiceKindDecl,
        capability: String,
        span: Span,
    },
    /// `provide capability <id>;` — a capability granted by this plugin
    /// that is not tied to a service interface.
    ProvideCapability {
        docs: Docs,
        capability: String,
        span: Span,
    },
    /// `require [optional] <iface>;` — the plugin calls this interface.
    Require {
        docs: Docs,
        optional: bool,
        interface: InterfaceRef,
        span: Span,
    },
    /// `require [optional] capability <id>;` — a host capability.
    RequireCapability {
        docs: Docs,
        optional: bool,
        capability: String,
        span: Span,
    },
    /// `provide feature <id>;` — a feature id other plugins may depend on.
    ProvideFeature {
        docs: Docs,
        feature: String,
        span: Span,
    },
    /// `provide signal <name> ["description"];` — a named readiness signal
    /// the plugin marks ready during activation.
    ProvideSignal {
        docs: Docs,
        name: String,
        description: Option<String>,
        span: Span,
    },
    /// `publish "<kind>" [state] [forward];` — an event kind the plugin
    /// publishes: retained state or broadcast, optionally forwarded to
    /// every streaming client.
    Publish {
        docs: Docs,
        kind: String,
        state: bool,
        /// An ordered stream of opaque frames rather than broadcast delivery.
        stream: bool,
        forward: bool,
        span: Span,
    },
    /// `subscribe "<kind>", ...;` — event kinds delivered to the plugin.
    Subscribe {
        docs: Docs,
        kinds: Vec<String>,
        span: Span,
    },
    /// `require [optional] plugin <id> ["<version-req>"];` — a plugin that
    /// must be activated first (or, when optional, if present).
    RequirePlugin {
        docs: Docs,
        optional: bool,
        plugin: String,
        version_req: Option<String>,
        span: Span,
    },
}

/// A plugin-level `command <name>(params) [title "..."];` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCommand {
    pub docs: Docs,
    pub stability: Stability,
    pub name: String,
    pub params: Vec<Field>,
    pub title: Option<String>,
    pub span: Span,
}

/// A literal value in declarative contribution data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    String(String),
    Int(u64),
    Bool(bool),
    List(Vec<Literal>),
    /// A bare name: a case of the field's `enum` type.
    Case(String),
}

/// Reference to an extension point: `[alias.]name@version`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionPointRef {
    pub alias: Option<String>,
    pub name: String,
    pub version: u32,
    pub span: Span,
}

/// `contribute <extension-point>@N { field: literal, ... };` — declarative
/// data visible before activation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contribution {
    pub docs: Docs,
    pub extension_point: ExtensionPointRef,
    pub values: Vec<(String, Literal)>,
    pub span: Span,
}

/// `extension-point <name> version <n> { data { ... } interface { ... } }`.
/// Every contribution supplies the data record; contributing plugins
/// implement the interface operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionPoint {
    pub docs: Docs,
    pub stability: Stability,
    pub name: String,
    pub version: u32,
    pub data: Vec<Field>,
    pub operations: Vec<ExtensionOperation>,
    pub span: Span,
}

/// An operation in an extension point's `interface { ... }` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionOperation {
    Query(Operation),
    Command(Operation),
}
