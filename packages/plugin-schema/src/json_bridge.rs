//! Contract-driven JSON bridge for generated service operations.
//!
//! Generated providers take typed-stable `bmux_codec` frames, so a generic
//! caller holding JSON (a CLI, a script) cannot reach them by guessing an
//! encoding. A [`ServiceSchema`] carries one interface's lowered contract
//! (the IR of its package and every package it imports) and converts:
//!
//! - a JSON request into exactly the typed-stable payload the generated
//!   request type would encode after `serde_json` decoded that JSON, and
//! - a typed-stable response (or streamed event) into the JSON the generated
//!   type would serialize to.
//!
//! The conversion follows the generated serde attributes, never a guess:
//! `@strict` records and variants refuse fields they do not declare and
//! require every field without a `@default`; lenient records ignore unknown
//! fields and let primitive and container fields be absent; `@default`
//! fields take their declared default; unset optional fields are left out
//! (and read absent or `null`); `@tag`/`@content` variants use their
//! internal or adjacent representation; `json` values cross as themselves;
//! `@boxed` fields cross as their value (a `Box` is transparent to serde),
//! so a schema never carries the flag; a `newtype` crosses exactly as the
//! primitive it wraps (the generated struct is `#[serde(transparent)]`). Whatever the generated type refuses,
//! the bridge refuses.
//!
//! A schema is only trusted for an interface whose contract identity it
//! reproduces: [`ServiceSchema::identity`] recomputes the SHA-256 the
//! generated `SERVICE_CONTRACT` pins, and callers compare it before use.
//!
//! JSON spellings are the generated types' `serde_json` spellings: field
//! keys in `snake_case`, enum and variant cases in `snake_case`, `result`
//! as `{"Ok": ..}`/`{"Err": ..}`, `bytes` as an array of numbers, `uuid` as
//! a string, `u128` as a decimal string (a non-negative JSON integer is read
//! too), map keys as strings, `unit` as `null`, and an operation without
//! parameters takes `null`.
//!
//! Decoding requires a tagged variant's tag before its payload fields, which
//! is how every serde writer (and so every generated provider) orders them.

use std::collections::BTreeSet;
use std::fmt::{self, Write as _};
// simulation-safe: locked for a lookup, with no switch point inside
use std::sync::{Mutex, OnceLock};

use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, Serializer};
use serde::{Deserialize as _, Deserializer};
use serde_json::{Map, Number, Value};

use crate::ir::{
    Case, Field, FieldDefault, Function, Interface, Item, Literal, Package, PackageSet, Primitive,
    Tagging, Type, TypeDef, TypeDefKind,
};

/// A request or response the contract refuses, or a schema that cannot
/// describe the operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeError {
    message: String,
}

impl BridgeError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    fn at(self, path: &str) -> Self {
        if path.is_empty() {
            self
        } else {
            Self::new(format!("{path}: {}", self.message))
        }
    }
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BridgeError {}

type Result<T> = std::result::Result<T, BridgeError>;

/// One provided interface's contract, self-contained: its package and every
/// package that package imports, lowered to IR without documentation or
/// non-wire declarations.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServiceSchema {
    /// Id of the package declaring the interface.
    pub package: String,
    /// The interface's routed wire id (`name` or `name/vN`).
    pub interface_id: String,
    /// The declaring package first, then its imports (transitively).
    pub packages: Vec<Package>,
}

impl ServiceSchema {
    /// The schema of `iface` of `package`, with `set` supplying imports.
    #[must_use]
    pub fn new(set: &PackageSet, package: &Package, iface: &Interface) -> Self {
        Self {
            package: package.id.clone(),
            interface_id: iface.wire_id(),
            packages: contract_closure(set, &[(package, iface)]),
        }
    }

    /// Parse a schema from its JSON form ([`Self::to_json`]).
    ///
    /// # Errors
    /// The text is not a serialized schema.
    pub fn from_json(text: &str) -> Result<Self> {
        serde_json::from_str(text).map_err(|error| BridgeError::new(error.to_string()))
    }

    /// The compact JSON form embedded in generated manifests.
    ///
    /// # Panics
    /// Never: the IR always serializes.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("contract IR serializes")
    }

    fn resolve(&self) -> Result<(PackageSet, usize)> {
        let mut set = PackageSet::new();
        for package in &self.packages {
            set.insert(package.clone());
        }
        let package = self
            .packages
            .iter()
            .position(|candidate| candidate.id == self.package)
            .ok_or_else(|| BridgeError::new("schema does not hold its own package"))?;
        Ok((set, package))
    }

    fn interface(&self, package: usize) -> Result<&Interface> {
        self.packages[package]
            .interfaces
            .iter()
            .find(|iface| iface.wire_id() == self.interface_id)
            .ok_or_else(|| {
                BridgeError::new(format!(
                    "schema does not declare interface `{}`",
                    self.interface_id
                ))
            })
    }

    /// The SHA-256 contract identity this schema describes (empty when its
    /// references do not resolve): equal to the generated
    /// `SERVICE_CONTRACT` exactly when the schema is the provider's.
    #[must_use]
    pub fn identity(&self) -> Vec<u8> {
        let Ok((set, package)) = self.resolve() else {
            return Vec::new();
        };
        let Ok(iface) = self.interface(package) else {
            return Vec::new();
        };
        crate::canonical::interface_identity(&set, &self.packages[package], iface)
    }

    /// The interface's operations, in declaration order.
    pub fn operations(&self) -> impl Iterator<Item = &Function> {
        self.packages
            .iter()
            .find(|package| package.id == self.package)
            .and_then(|package| {
                package
                    .interfaces
                    .iter()
                    .find(|iface| iface.wire_id() == self.interface_id)
            })
            .into_iter()
            .flat_map(|iface| iface.items.iter())
            .filter_map(|item| match item {
                Item::Function(function) => Some(function),
                _ => None,
            })
    }

    fn with_operation<T>(
        &self,
        operation: &str,
        run: impl FnOnce(&Bridge<'_>, &Function) -> Result<T>,
    ) -> Result<T> {
        let (set, package) = self.resolve()?;
        let iface = self.interface(package)?;
        let function = iface
            .items
            .iter()
            .find_map(|item| match item {
                Item::Function(function) if function.name == operation => Some(function),
                _ => None,
            })
            .ok_or_else(|| {
                BridgeError::new(format!(
                    "interface `{}` has no operation `{operation}`",
                    self.interface_id
                ))
            })?;
        let bridge = Bridge {
            set: &set,
            scope: Scope {
                package: &self.packages[package],
                iface,
            },
        };
        run(&bridge, function)
    }

    /// Encode a JSON request for `operation` as the typed-stable payload its
    /// generated request type encodes (before checked-frame wrapping).
    ///
    /// # Errors
    /// The operation is unknown, or the generated request type refuses the
    /// JSON.
    pub fn encode_request(&self, operation: &str, request: &Value) -> Result<Vec<u8>> {
        self.with_operation(operation, |bridge, function| {
            let wire = if function.params.is_empty() {
                bridge.encode(bridge.scope, &Type::Unit, false, request, "")?
            } else {
                bridge.envelope(&function.params, request)?
            };
            bmux_codec::to_typed_vec(&wire).map_err(|error| BridgeError::new(error.to_string()))
        })
    }

    /// Decode `operation`'s typed-stable response payload (acceptance marker
    /// already removed) into the JSON its generated response type writes.
    ///
    /// # Errors
    /// The operation is unknown, or the payload is not its response type.
    pub fn decode_response(&self, operation: &str, payload: &[u8]) -> Result<Value> {
        self.with_operation(operation, |bridge, function| {
            bridge.decode_payload(&function.result, payload)
        })
    }

    /// Decode one request-scoped event frame `operation` streams (`emits`).
    ///
    /// # Errors
    /// The operation streams nothing, or the frame is not its event type.
    pub fn decode_event(&self, operation: &str, payload: &[u8]) -> Result<Value> {
        self.with_operation(operation, |bridge, function| {
            let emits = function.emits.as_ref().ok_or_else(|| {
                BridgeError::new(format!("operation `{operation}` streams no events"))
            })?;
            bridge.decode_payload(emits, payload)
        })
    }
}

/// The wire definitions `roots` reach, as packages: each root interface's
/// operations and events, and every type they reach through local,
/// interface-qualified or imported references, without documentation or
/// anything else that never reaches the wire. Root packages come first.
/// A schema built from it reproduces each root's contract identity (callers
/// check [`ServiceSchema::identity`]); references that do not resolve are
/// left out, which leaves that identity empty rather than guessed.
#[must_use]
pub fn contract_closure<'a>(
    set: &'a PackageSet,
    roots: &[(&'a Package, &'a Interface)],
) -> Vec<Package> {
    // Reached type definitions, by package, interface and type name.
    let mut reached: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut root_ids: BTreeSet<(String, String)> = BTreeSet::new();
    let mut order: Vec<&'a Package> = Vec::new();
    let mut pending: Vec<(&'a Package, &'a Interface, &'a Type)> = Vec::new();
    let note = |package: &'a Package, order: &mut Vec<&'a Package>| {
        if !order.iter().any(|known| known.id == package.id) {
            order.push(package);
        }
    };
    for &(package, iface) in roots {
        note(package, &mut order);
        root_ids.insert((package.id.clone(), iface.wire_id()));
        for item in &iface.items {
            match item {
                Item::Function(function) => {
                    pending.extend(
                        function
                            .params
                            .iter()
                            .map(|field| (package, iface, &field.ty)),
                    );
                    pending.push((package, iface, &function.result));
                    if let Some(emits) = &function.emits {
                        pending.push((package, iface, emits));
                    }
                }
                Item::Events(events) => pending.push((package, iface, &events.ty)),
                Item::Type(_) => {}
            }
        }
    }
    while let Some((package, iface, ty)) = pending.pop() {
        match ty {
            Type::Option(inner) | Type::List(inner) | Type::Stream(inner) | Type::Future(inner) => {
                pending.push((package, iface, inner));
            }
            Type::Map(key, value) | Type::Result(key, value) => {
                pending.push((package, iface, key));
                pending.push((package, iface, value));
            }
            Type::Tuple(items) => pending.extend(items.iter().map(|item| (package, iface, item))),
            Type::Ref(reference) | Type::Own(reference) | Type::Borrow(reference) => {
                let Some((owner, target, def)) = set.resolve(package, iface, reference) else {
                    continue;
                };
                if !reached.insert((owner.id.clone(), target.wire_id(), def.name.clone())) {
                    continue;
                }
                note(owner, &mut order);
                let fields: Vec<&Field> = match &def.kind {
                    TypeDefKind::Record { fields, .. } => fields.iter().collect(),
                    TypeDefKind::Variant { cases, .. } => {
                        for value in cases.iter().filter_map(|case| case.value.as_ref()) {
                            pending.push((owner, target, value));
                        }
                        cases.iter().flat_map(|case| case.fields.iter()).collect()
                    }
                    TypeDefKind::Resource { methods } => {
                        for method in methods {
                            if let Some(result) = &method.result {
                                pending.push((owner, target, result));
                            }
                        }
                        methods
                            .iter()
                            .flat_map(|method| method.params.iter())
                            .collect()
                    }
                    TypeDefKind::Enum { .. } | TypeDefKind::Flags { .. } => Vec::new(),
                    TypeDefKind::Newtype { inner } => {
                        pending.push((owner, target, inner));
                        Vec::new()
                    }
                };
                pending.extend(fields.into_iter().map(|field| (owner, target, &field.ty)));
            }
            Type::Primitive(_) | Type::Unit => {}
        }
    }
    order
        .into_iter()
        .map(|package| {
            let mut pruned = wire_only(package);
            pruned.interfaces.retain_mut(|iface| {
                let wire_id = iface.wire_id();
                let root = root_ids.contains(&(package.id.clone(), wire_id.clone()));
                iface.items.retain(|item| match item {
                    Item::Type(def) => {
                        reached.contains(&(package.id.clone(), wire_id.clone(), def.name.clone()))
                    }
                    Item::Function(_) | Item::Events(_) => root,
                });
                root || !iface.items.is_empty()
            });
            pruned
        })
        .collect()
}

/// A type definition's kind without documentation.
fn wire_kind(kind: &TypeDefKind) -> TypeDefKind {
    fn fields(values: &[Field]) -> Vec<Field> {
        values
            .iter()
            .map(|field| Field {
                docs: Vec::new(),
                // Rust representation, never on the wire.
                boxed: false,
                ..field.clone()
            })
            .collect()
    }
    match kind {
        TypeDefKind::Record { fields: f, strict } => TypeDefKind::Record {
            fields: fields(f),
            strict: *strict,
        },
        TypeDefKind::Variant {
            cases,
            strict,
            tagging,
        } => TypeDefKind::Variant {
            cases: cases
                .iter()
                .map(|case| Case {
                    name: case.name.clone(),
                    fields: fields(&case.fields),
                    value: case.value.clone(),
                    default: case.default,
                    docs: Vec::new(),
                })
                .collect(),
            strict: *strict,
            tagging: tagging.clone(),
        },
        TypeDefKind::Enum { cases } => TypeDefKind::Enum {
            cases: cases
                .iter()
                .map(|case| crate::ir::EnumCase {
                    docs: Vec::new(),
                    ..case.clone()
                })
                .collect(),
        },
        TypeDefKind::Flags { flags } => TypeDefKind::Flags {
            flags: flags
                .iter()
                .map(|flag| crate::ir::Flag {
                    docs: Vec::new(),
                    ..flag.clone()
                })
                .collect(),
        },
        TypeDefKind::Newtype { inner } => TypeDefKind::Newtype {
            inner: inner.clone(),
        },
        TypeDefKind::Resource { methods } => TypeDefKind::Resource {
            methods: methods
                .iter()
                .map(|method| crate::ir::Method {
                    params: fields(&method.params),
                    docs: Vec::new(),
                    stability: crate::ir::Stability::default(),
                    ..method.clone()
                })
                .collect(),
        },
    }
}

/// `package` without documentation, worlds, commands, contributions,
/// extension points or manifest surface: none of them reaches the wire.
fn wire_only(package: &Package) -> Package {
    fn fields(values: &[Field]) -> Vec<Field> {
        values
            .iter()
            .map(|field| Field {
                docs: Vec::new(),
                // Rust representation, never on the wire.
                boxed: false,
                ..field.clone()
            })
            .collect()
    }
    let interfaces = package
        .interfaces
        .iter()
        .map(|iface| Interface {
            docs: Vec::new(),
            stability: crate::ir::Stability::default(),
            items: iface
                .items
                .iter()
                .map(|item| match item {
                    Item::Type(def) => Item::Type(TypeDef {
                        name: def.name.clone(),
                        docs: Vec::new(),
                        stability: crate::ir::Stability::default(),
                        kind: wire_kind(&def.kind),
                    }),
                    Item::Function(function) => Item::Function(Function {
                        params: fields(&function.params),
                        docs: Vec::new(),
                        stability: crate::ir::Stability::default(),
                        ..function.clone()
                    }),
                    Item::Events(events) => Item::Events(crate::ir::Events {
                        docs: Vec::new(),
                        stability: crate::ir::Stability::default(),
                        ..events.clone()
                    }),
                })
                .collect(),
            ..iface.clone()
        })
        .collect();
    Package {
        id: package.id.clone(),
        version: package.version,
        docs: Vec::new(),
        imports: package.imports.clone(),
        capabilities: package
            .capabilities
            .iter()
            .map(|capability| crate::ir::Capability {
                docs: Vec::new(),
                ..capability.clone()
            })
            .collect(),
        interfaces,
        worlds: Vec::new(),
        commands: Vec::new(),
        contributions: Vec::new(),
        extension_points: Vec::new(),
        surface: crate::component::PluginSurface::default(),
    }
}

// ── Names ────────────────────────────────────────────────────────────────

/// Serde needs `'static` field and variant names. Every name comes from a
/// contract (never from a request), so interning leaks a bounded set.
fn intern(name: &str) -> &'static str {
    // simulation-safe: interned names, equal whichever run interned them
    static NAMES: OnceLock<Mutex<BTreeSet<&'static str>>> = OnceLock::new();
    let mut names = NAMES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = names.get(name) {
        return existing;
    }
    let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
    names.insert(leaked);
    leaked
}

/// A field's wire key: the generated Rust field name without `r#`.
fn field_key(name: &str) -> String {
    crate::codegen_rust::snake_case(name)
}

/// A case's wire name: serde's `snake_case` of the generated `PascalCase`
/// variant.
pub(crate) fn case_name(name: &str) -> String {
    let mut out = String::new();
    for (position, ch) in crate::codegen_rust::pascal_case(name).chars().enumerate() {
        if ch.is_uppercase() && position > 0 {
            out.push('_');
        }
        out.extend(ch.to_lowercase());
    }
    out
}

/// Whether a field of this type is generated with
/// `bmux_codec::serde_bytes_vec` (bytes as one byte buffer).
pub(crate) fn bytes_adapter(ty: &Type) -> bool {
    match ty {
        Type::Primitive(Primitive::Bytes) => true,
        Type::List(inner) => matches!(inner.as_ref(), Type::Primitive(Primitive::U8)),
        Type::Option(inner) => bytes_adapter(inner),
        _ => false,
    }
}

fn join(path: &str, segment: &str) -> String {
    if path.is_empty() {
        segment.to_owned()
    } else {
        format!("{path}.{segment}")
    }
}

// ── Wire values ──────────────────────────────────────────────────────────

/// A value shaped exactly as the generated type serializes it.
#[derive(Debug, Clone)]
enum Wire {
    Unit,
    Bool(bool),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    F32(f32),
    F64(f64),
    Char(char),
    String(String),
    Bytes(Vec<u8>),
    None,
    Some(Box<Self>),
    Seq(Vec<Self>),
    /// A tuple: its length is the type's, not a prefix.
    Tuple(Vec<Self>),
    Map(Vec<(Self, Self)>),
    Struct(Vec<(&'static str, Self)>),
    UnitVariant(&'static str),
    NewtypeVariant(&'static str, Box<Self>),
    StructVariant(&'static str, Vec<(&'static str, Self)>),
    Json(Value),
}

struct Fields<'a>(&'a [(&'static str, Wire)]);

impl Serialize for Fields<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_struct("", self.0.len())?;
        for (key, value) in self.0 {
            out.serialize_field(key, value)?;
        }
        out.end()
    }
}

impl Serialize for Wire {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Unit => serializer.serialize_unit(),
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::I8(value) => serializer.serialize_i8(*value),
            Self::I16(value) => serializer.serialize_i16(*value),
            Self::I32(value) => serializer.serialize_i32(*value),
            Self::I64(value) => serializer.serialize_i64(*value),
            Self::U8(value) => serializer.serialize_u8(*value),
            Self::U16(value) => serializer.serialize_u16(*value),
            Self::U32(value) => serializer.serialize_u32(*value),
            Self::U64(value) => serializer.serialize_u64(*value),
            Self::F32(value) => serializer.serialize_f32(*value),
            Self::F64(value) => serializer.serialize_f64(*value),
            Self::Char(value) => serializer.serialize_char(*value),
            Self::String(value) => serializer.serialize_str(value),
            Self::Bytes(value) => serializer.serialize_bytes(value),
            Self::None => serializer.serialize_none(),
            Self::Some(value) => serializer.serialize_some(value.as_ref()),
            Self::Seq(values) => {
                let mut out = serializer.serialize_seq(Some(values.len()))?;
                for value in values {
                    out.serialize_element(value)?;
                }
                out.end()
            }
            Self::Tuple(values) => {
                use ser::SerializeTuple as _;
                let mut out = serializer.serialize_tuple(values.len())?;
                for value in values {
                    out.serialize_element(value)?;
                }
                out.end()
            }
            Self::Map(entries) => {
                let mut out = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    out.serialize_entry(key, value)?;
                }
                out.end()
            }
            Self::Struct(fields) => Fields(fields).serialize(serializer),
            Self::UnitVariant(name) => serializer.serialize_unit_variant("", 0, name),
            Self::NewtypeVariant(name, value) => {
                serializer.serialize_newtype_variant("", 0, name, value.as_ref())
            }
            Self::StructVariant(name, fields) => {
                use ser::SerializeStructVariant as _;
                let mut out = serializer.serialize_struct_variant("", 0, name, fields.len())?;
                for (key, value) in fields {
                    out.serialize_field(key, value)?;
                }
                out.end()
            }
            Self::Json(value) => value.serialize(serializer),
        }
    }
}

// ── Contract resolution ──────────────────────────────────────────────────

/// The package and interface a type reference is resolved from.
#[derive(Clone, Copy)]
struct Scope<'a> {
    package: &'a Package,
    iface: &'a Interface,
}

struct Bridge<'a> {
    set: &'a PackageSet,
    scope: Scope<'a>,
}

impl<'a> Bridge<'a> {
    fn named(
        &self,
        scope: Scope<'a>,
        reference: &crate::ir::TypeRef,
    ) -> Result<(Scope<'a>, &'a TypeDef)> {
        let (package, iface, def) = self
            .set
            .resolve(scope.package, scope.iface, reference)
            .ok_or_else(|| {
                BridgeError::new(format!("type `{}` does not resolve", reference.name))
            })?;
        Ok((Scope { package, iface }, def))
    }

    /// `ty`, or the type it wraps when it names a newtype: a newtype crosses
    /// every wire exactly as its inner type.
    fn through_newtype<'t>(&self, scope: Scope<'a>, ty: &'t Type) -> Result<&'t Type>
    where
        'a: 't,
    {
        if let Type::Ref(reference) = ty {
            let (_, def) = self.named(scope, reference)?;
            if let TypeDefKind::Newtype { inner } = &def.kind {
                return Ok(inner);
            }
        }
        Ok(ty)
    }

    /// Whether `field` may be absent from a struct of `shape`: a lenient
    /// record also fills a newtype field, as it does the primitive inside.
    fn defaulted(&self, scope: Scope<'a>, shape: StructShape, field: &Field) -> bool {
        shape.defaulted(field)
            || (shape.fill == Fill::Lenient && self.names_newtype(scope, &field.ty))
    }

    fn names_newtype(&self, scope: Scope<'a>, ty: &Type) -> bool {
        matches!(ty, Type::Ref(reference) if self
            .named(scope, reference)
            .is_ok_and(|(_, def)| matches!(def.kind, TypeDefKind::Newtype { .. })))
    }

    // ── Defaults ──

    /// The value an absent field takes: the type's default.
    fn type_default(&self, scope: Scope<'a>, ty: &Type, adapter: bool) -> Result<Wire> {
        Ok(match ty {
            Type::Primitive(primitive) => match primitive {
                Primitive::Bool => Wire::Bool(false),
                Primitive::U8 => Wire::U8(0),
                Primitive::U16 => Wire::U16(0),
                Primitive::U32 => Wire::U32(0),
                Primitive::U64 => Wire::U64(0),
                Primitive::U128 => Wire::String("0".to_owned()),
                Primitive::I8 => Wire::I8(0),
                Primitive::I16 => Wire::I16(0),
                Primitive::I32 => Wire::I32(0),
                Primitive::I64 => Wire::I64(0),
                Primitive::F32 => Wire::F32(0.0),
                Primitive::F64 => Wire::F64(0.0),
                Primitive::Char => Wire::Char('\0'),
                Primitive::String => Wire::String(String::new()),
                Primitive::Bytes if adapter => Wire::Bytes(Vec::new()),
                Primitive::Bytes => Wire::Seq(Vec::new()),
                Primitive::Uuid => Wire::Bytes(vec![0; 16]),
                Primitive::Json => Wire::Json(Value::Null),
            },
            Type::Unit => Wire::Unit,
            Type::Option(_) => Wire::None,
            Type::List(_) if adapter => Wire::Bytes(Vec::new()),
            Type::List(_) => Wire::Seq(Vec::new()),
            Type::Map(_, _) => Wire::Map(Vec::new()),
            Type::Tuple(items) => Wire::Tuple(
                items
                    .iter()
                    .map(|item| self.type_default(scope, item, false))
                    .collect::<Result<_>>()?,
            ),
            Type::Ref(reference) => {
                let (inner, def) = self.named(scope, reference)?;
                match &def.kind {
                    TypeDefKind::Enum { cases } => {
                        let case = cases.iter().find(|case| case.default).ok_or_else(|| {
                            BridgeError::new(format!("enum `{}` has no default", def.name))
                        })?;
                        Wire::UnitVariant(intern(&case_name(&case.name)))
                    }
                    TypeDefKind::Variant { cases, tagging, .. } => {
                        let case = cases.iter().find(|case| case.default).ok_or_else(|| {
                            BridgeError::new(format!("variant `{}` has no default", def.name))
                        })?;
                        unit_case(tagging.as_ref(), &case.name)
                    }
                    TypeDefKind::Record { fields, .. } => Wire::Struct(omit_absent(
                        fields,
                        fields
                            .iter()
                            .map(|field| {
                                let value = match &field.default {
                                    Some(FieldDefault::Value(literal)) => self.literal(
                                        inner,
                                        &field.ty,
                                        literal,
                                        bytes_adapter(&field.ty),
                                    )?,
                                    _ => self.type_default(
                                        inner,
                                        &field.ty,
                                        bytes_adapter(&field.ty),
                                    )?,
                                };
                                Ok((intern(&field_key(&field.name)), value))
                            })
                            .collect::<Result<_>>()?,
                    )),
                    TypeDefKind::Flags { .. } => Wire::U64(0),
                    TypeDefKind::Newtype { inner: wrapped } => {
                        self.type_default(inner, wrapped, false)?
                    }
                    TypeDefKind::Resource { .. } => {
                        return Err(BridgeError::new("resources have no default"));
                    }
                }
            }
            Type::Result(_, _)
            | Type::Stream(_)
            | Type::Future(_)
            | Type::Own(_)
            | Type::Borrow(_) => return Err(BridgeError::new("type has no default")),
        })
    }

    /// The value of a `@default(literal)`.
    fn literal(
        &self,
        scope: Scope<'a>,
        ty: &Type,
        literal: &Literal,
        adapter: bool,
    ) -> Result<Wire> {
        fn int<T: TryFrom<u64>>(value: u64) -> Result<T> {
            T::try_from(value).map_err(|_| BridgeError::new(format!("{value} is out of range")))
        }
        Ok(match (ty, literal) {
            (Type::Option(inner), _) => {
                Wire::Some(Box::new(self.literal(scope, inner, literal, adapter)?))
            }
            (Type::Primitive(primitive), Literal::Int(value)) => match primitive {
                Primitive::U8 => Wire::U8(int(*value)?),
                Primitive::U16 => Wire::U16(int(*value)?),
                Primitive::U32 => Wire::U32(int(*value)?),
                Primitive::U64 => Wire::U64(*value),
                Primitive::U128 => Wire::String(value.to_string()),
                Primitive::I8 => Wire::I8(int(*value)?),
                Primitive::I16 => Wire::I16(int(*value)?),
                Primitive::I32 => Wire::I32(int(*value)?),
                Primitive::I64 => Wire::I64(int(*value)?),
                #[allow(clippy::cast_precision_loss)] // the generated `{N}.0` literal
                Primitive::F32 => Wire::F32(*value as f32),
                #[allow(clippy::cast_precision_loss)] // the generated `{N}.0` literal
                Primitive::F64 => Wire::F64(*value as f64),
                _ => return Err(BridgeError::new("integer default on a non-numeric field")),
            },
            (Type::Primitive(Primitive::Char), Literal::String(text)) => {
                Wire::Char(text.chars().next().unwrap_or_default())
            }
            (Type::Primitive(Primitive::String), Literal::String(text)) => {
                Wire::String(text.clone())
            }
            (Type::Primitive(Primitive::Bool), Literal::Bool(value)) => Wire::Bool(*value),
            (Type::Ref(reference), _) => {
                let (inner, def) = self.named(scope, reference)?;
                match (&def.kind, literal) {
                    (TypeDefKind::Newtype { inner: wrapped }, _) => {
                        self.literal(inner, wrapped, literal, false)?
                    }
                    (TypeDefKind::Enum { .. }, Literal::Case(case)) => {
                        Wire::UnitVariant(intern(&case_name(case)))
                    }
                    (TypeDefKind::Variant { tagging, .. }, Literal::Case(case)) => {
                        unit_case(tagging.as_ref(), case)
                    }
                    _ => return Err(BridgeError::new("case default on a non-enum field")),
                }
            }
            (Type::List(inner), Literal::List(items)) => {
                let items = items
                    .iter()
                    .map(|item| self.literal(scope, inner, item, false))
                    .collect::<Result<Vec<_>>>()?;
                if adapter {
                    Wire::Bytes(
                        items
                            .into_iter()
                            .map(|item| match item {
                                Wire::U8(byte) => Ok(byte),
                                _ => Err(BridgeError::new("byte default is not a byte")),
                            })
                            .collect::<Result<_>>()?,
                    )
                } else {
                    Wire::Seq(items)
                }
            }
            (Type::List(_), _) => Wire::Seq(Vec::new()),
            _ => return Err(BridgeError::new("default literal does not fit its field")),
        })
    }

    fn field_default(&self, scope: Scope<'a>, field: &Field) -> Result<Wire> {
        let adapter = bytes_adapter(&field.ty);
        match &field.default {
            Some(FieldDefault::Value(literal)) => self.literal(scope, &field.ty, literal, adapter),
            _ => self.type_default(scope, &field.ty, adapter),
        }
    }

    // ── JSON → wire ──

    /// The operation's parameter envelope: a lenient struct without
    /// defaults, whose plain `T?` parameters may be absent.
    fn envelope(&self, params: &[Field], request: &Value) -> Result<Wire> {
        let shape = StructShape {
            strict: false,
            sequence: true,
            fill: Fill::Nothing,
        };
        self.structure(self.scope, params, shape, request, "")
            .map(Wire::Struct)
    }

    /// Fields of a record or struct case from a JSON object (or, as serde
    /// accepts, an array of fields in declaration order).
    fn structure(
        &self,
        scope: Scope<'a>,
        fields: &[Field],
        shape: StructShape,
        value: &Value,
        path: &str,
    ) -> Result<Vec<(&'static str, Wire)>> {
        match value {
            Value::Object(object) => self.object_fields(scope, fields, shape, object, None, path),
            Value::Array(items) if shape.sequence => {
                if items.len() > fields.len() {
                    return Err(BridgeError::new(format!(
                        "expected at most {} fields, found {}",
                        fields.len(),
                        items.len()
                    ))
                    .at(path));
                }
                let values = fields
                    .iter()
                    .enumerate()
                    .map(|(index, field)| {
                        let key = intern(&field_key(&field.name));
                        let value = match items.get(index) {
                            Some(item) => self.encode(
                                scope,
                                &field.ty,
                                bytes_adapter(&field.ty),
                                item,
                                &join(path, key),
                            )?,
                            None if self.defaulted(scope, shape, field) || field.omits_absent() => {
                                self.field_default(scope, field)?
                            }
                            None => {
                                return Err(BridgeError::new(format!(
                                    "expected {} fields, found {}",
                                    fields.len(),
                                    items.len()
                                ))
                                .at(path));
                            }
                        };
                        Ok((key, value))
                    })
                    .collect::<Result<_>>()?;
                Ok(omit_absent(fields, values))
            }
            other => {
                Err(BridgeError::new(format!("expected an object, found {}", kind(other))).at(path))
            }
        }
    }

    /// Fields from a JSON object; `tag` is an internal tag key to skip.
    fn object_fields(
        &self,
        scope: Scope<'a>,
        fields: &[Field],
        shape: StructShape,
        object: &Map<String, Value>,
        tag: Option<&str>,
        path: &str,
    ) -> Result<Vec<(&'static str, Wire)>> {
        if shape.strict {
            for key in object.keys() {
                if Some(key.as_str()) != tag
                    && !fields.iter().any(|field| field_key(&field.name) == *key)
                {
                    return Err(BridgeError::new(format!("unknown field `{key}`")).at(path));
                }
            }
        }
        let values = fields
            .iter()
            .map(|field| {
                let key = intern(&field_key(&field.name));
                let field_path = join(path, key);
                let value = match object.get(key) {
                    Some(value) => self.encode(
                        scope,
                        &field.ty,
                        bytes_adapter(&field.ty),
                        value,
                        &field_path,
                    )?,
                    None if self.defaulted(scope, shape, field) || field.omits_absent() => {
                        self.field_default(scope, field)?
                    }
                    None => {
                        return Err(BridgeError::new(format!("missing field `{key}`")).at(path));
                    }
                };
                Ok((key, value))
            })
            .collect::<Result<_>>()?;
        Ok(omit_absent(fields, values))
    }

    #[allow(clippy::too_many_lines)] // one arm per contract type
    fn encode(
        &self,
        scope: Scope<'a>,
        ty: &Type,
        adapter: bool,
        value: &Value,
        path: &str,
    ) -> Result<Wire> {
        let mismatch = |expected: &str| {
            BridgeError::new(format!("expected {expected}, found {}", kind(value))).at(path)
        };
        Ok(match ty {
            Type::Primitive(primitive) => match primitive {
                Primitive::Bool => {
                    Wire::Bool(value.as_bool().ok_or_else(|| mismatch("a boolean"))?)
                }
                Primitive::U8 => Wire::U8(unsigned(value, path)?),
                Primitive::U16 => Wire::U16(unsigned(value, path)?),
                Primitive::U32 => Wire::U32(unsigned(value, path)?),
                Primitive::U64 => Wire::U64(unsigned(value, path)?),
                Primitive::U128 => Wire::String(decimal_u128(value, path)?.to_string()),
                Primitive::I8 => Wire::I8(signed(value, path)?),
                Primitive::I16 => Wire::I16(signed(value, path)?),
                Primitive::I32 => Wire::I32(signed(value, path)?),
                Primitive::I64 => Wire::I64(signed(value, path)?),
                #[allow(clippy::cast_possible_truncation)] // serde_json reads f32 as `f64 as f32`
                Primitive::F32 => {
                    Wire::F32(value.as_f64().ok_or_else(|| mismatch("a number"))? as f32)
                }
                Primitive::F64 => Wire::F64(value.as_f64().ok_or_else(|| mismatch("a number"))?),
                Primitive::Char => {
                    let text = value.as_str().ok_or_else(|| mismatch("a character"))?;
                    let mut chars = text.chars();
                    match (chars.next(), chars.next()) {
                        (Some(ch), None) => Wire::Char(ch),
                        _ => return Err(mismatch("a single character")),
                    }
                }
                Primitive::String => Wire::String(
                    value
                        .as_str()
                        .ok_or_else(|| mismatch("a string"))?
                        .to_owned(),
                ),
                Primitive::Bytes => Self::bytes(value, adapter, path)?,
                Primitive::Uuid => {
                    let text = value.as_str().ok_or_else(|| mismatch("a UUID string"))?;
                    Wire::Bytes(parse_uuid(text).ok_or_else(|| mismatch("a UUID"))?.to_vec())
                }
                Primitive::Json => Wire::Json(value.clone()),
            },
            Type::Unit => {
                if !value.is_null() {
                    return Err(mismatch("null"));
                }
                Wire::Unit
            }
            Type::Option(inner) => {
                if value.is_null() {
                    Wire::None
                } else {
                    Wire::Some(Box::new(self.encode(scope, inner, adapter, value, path)?))
                }
            }
            Type::List(inner) => {
                if adapter {
                    return Self::bytes(value, true, path);
                }
                let items = value.as_array().ok_or_else(|| mismatch("an array"))?;
                Wire::Seq(
                    items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| {
                            self.encode(scope, inner, false, item, &join(path, &index.to_string()))
                        })
                        .collect::<Result<_>>()?,
                )
            }
            Type::Map(key, inner) => {
                let object = value.as_object().ok_or_else(|| mismatch("an object"))?;
                Wire::Map(
                    object
                        .iter()
                        .map(|(name, item)| {
                            let item_path = join(path, name);
                            Ok((
                                map_key(self.through_newtype(scope, key)?, name)
                                    .map_err(|error| error.at(&item_path))?,
                                self.encode(scope, inner, false, item, &item_path)?,
                            ))
                        })
                        .collect::<Result<_>>()?,
                )
            }
            Type::Tuple(items) => {
                let values = value.as_array().ok_or_else(|| mismatch("an array"))?;
                if values.len() != items.len() {
                    return Err(BridgeError::new(format!(
                        "expected a tuple of {}, found {} values",
                        items.len(),
                        values.len()
                    ))
                    .at(path));
                }
                Wire::Tuple(
                    items
                        .iter()
                        .zip(values)
                        .enumerate()
                        .map(|(index, (item, value))| {
                            self.encode(scope, item, false, value, &join(path, &index.to_string()))
                        })
                        .collect::<Result<_>>()?,
                )
            }
            Type::Result(ok, error) => {
                let (name, inner) = single_entry(value)
                    .ok_or_else(|| mismatch("`{\"Ok\": ..}` or `{\"Err\": ..}`"))?;
                let (wire_name, ty) = match name.as_str() {
                    "Ok" => ("Ok", ok.as_ref()),
                    "Err" => ("Err", error.as_ref()),
                    other => {
                        return Err(BridgeError::new(format!(
                            "unknown variant `{other}`, expected `Ok` or `Err`"
                        ))
                        .at(path));
                    }
                };
                Wire::NewtypeVariant(
                    wire_name,
                    Box::new(self.encode(scope, ty, false, inner, &join(path, wire_name))?),
                )
            }
            Type::Ref(reference) => {
                let (inner, def) = self.named(scope, reference)?;
                self.encode_named(inner, def, value, path)?
            }
            Type::Stream(_) | Type::Future(_) | Type::Own(_) | Type::Borrow(_) => {
                return Err(
                    BridgeError::new("streams, futures and handles have no JSON form").at(path),
                );
            }
        })
    }

    fn bytes(value: &Value, adapter: bool, path: &str) -> Result<Wire> {
        let items = value.as_array().ok_or_else(|| {
            BridgeError::new(format!("expected an array of bytes, found {}", kind(value))).at(path)
        })?;
        let bytes = items
            .iter()
            .enumerate()
            .map(|(index, item)| unsigned::<u8>(item, &join(path, &index.to_string())))
            .collect::<Result<Vec<_>>>()?;
        Ok(if adapter {
            Wire::Bytes(bytes)
        } else {
            Wire::Seq(bytes.into_iter().map(Wire::U8).collect())
        })
    }

    fn encode_named(
        &self,
        scope: Scope<'a>,
        def: &TypeDef,
        value: &Value,
        path: &str,
    ) -> Result<Wire> {
        match &def.kind {
            TypeDefKind::Record { fields, strict } => Ok(Wire::Struct(self.structure(
                scope,
                fields,
                record_shape(*strict),
                value,
                path,
            )?)),
            TypeDefKind::Enum { cases } => {
                let name = enum_case_from(value).ok_or_else(|| {
                    BridgeError::new(format!(
                        "expected a case of `{}`, found {}",
                        def.name,
                        kind(value)
                    ))
                    .at(path)
                })?;
                if !cases.iter().any(|case| case_name(&case.name) == name) {
                    return Err(unknown_case(&name, def, path));
                }
                Ok(Wire::UnitVariant(intern(&name)))
            }
            TypeDefKind::Flags { flags } => {
                let _ = flags;
                Ok(Wire::U64(unsigned(value, path)?))
            }
            TypeDefKind::Newtype { inner } => self.encode(scope, inner, false, value, path),
            TypeDefKind::Variant {
                cases,
                strict,
                tagging,
            } => self.encode_variant(scope, def, cases, *strict, tagging.as_ref(), value, path),
            TypeDefKind::Resource { .. } => {
                Err(BridgeError::new("resources have no JSON form").at(path))
            }
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)] // one arm per tagging
    fn encode_variant(
        &self,
        scope: Scope<'a>,
        def: &TypeDef,
        cases: &[Case],
        strict: bool,
        tagging: Option<&Tagging>,
        value: &Value,
        path: &str,
    ) -> Result<Wire> {
        let find = |name: &str| {
            cases
                .iter()
                .find(|case| case_name(&case.name) == name)
                .ok_or_else(|| unknown_case(name, def, path))
        };
        // Serde reads a case's fields from an object only.
        let shape = StructShape {
            strict,
            sequence: false,
            fill: Fill::Declared,
        };
        match tagging {
            None => {
                if let Some(name) = value.as_str() {
                    let case = find(name)?;
                    if !case.is_unit() {
                        return Err(BridgeError::new(format!(
                            "case `{name}` carries a payload; write `{{\"{name}\": ..}}`"
                        ))
                        .at(path));
                    }
                    return Ok(Wire::UnitVariant(intern(name)));
                }
                let (name, payload) = single_entry(value).ok_or_else(|| {
                    BridgeError::new(format!(
                        "expected a case of `{}` (a string or a one-key object), found {}",
                        def.name,
                        kind(value)
                    ))
                    .at(path)
                })?;
                let case = find(name)?;
                let wire = intern(name);
                if let Some(ty) = &case.value {
                    let value =
                        self.encode(scope, ty, bytes_adapter(ty), payload, &join(path, name))?;
                    return Ok(Wire::NewtypeVariant(wire, Box::new(value)));
                }
                if case.fields.is_empty() {
                    if !payload.is_null() {
                        return Err(
                            BridgeError::new(format!("unit case `{name}` takes null")).at(path)
                        );
                    }
                    return Ok(Wire::UnitVariant(wire));
                }
                let fields =
                    self.structure(scope, &case.fields, shape, payload, &join(path, name))?;
                Ok(Wire::StructVariant(wire, fields))
            }
            Some(Tagging::Internal { tag }) => {
                let object = value.as_object().ok_or_else(|| {
                    BridgeError::new(format!(
                        "expected an object tagged by `{tag}`, found {}",
                        kind(value)
                    ))
                    .at(path)
                })?;
                let name = tag_value(object.get(tag), tag, path)?;
                let case = find(&name)?;
                let mut fields = vec![(intern(tag), Wire::String(name.clone()))];
                // A value case's record fields sit beside the tag.
                let (scope, case_fields, shape) = match &case.value {
                    Some(ty) => self.tagged_record(scope, ty)?,
                    None => (scope, case.fields.as_slice(), shape),
                };
                fields.extend(self.object_fields(
                    scope,
                    case_fields,
                    shape,
                    object,
                    Some(tag),
                    path,
                )?);
                Ok(Wire::Struct(fields))
            }
            Some(Tagging::Adjacent { tag, content }) => {
                let object = value.as_object().ok_or_else(|| {
                    BridgeError::new(format!(
                        "expected an object tagged by `{tag}`, found {}",
                        kind(value)
                    ))
                    .at(path)
                })?;
                if strict
                    && let Some(key) = object.keys().find(|key| *key != tag && *key != content)
                {
                    return Err(BridgeError::new(format!("unknown field `{key}`")).at(path));
                }
                let name = tag_value(object.get(tag), tag, path)?;
                let case = find(&name)?;
                let tag_wire = Wire::UnitVariant(intern(&name));
                if let Some(ty) = &case.value {
                    let value = match object.get(content) {
                        Some(payload) => self.encode(
                            scope,
                            ty,
                            bytes_adapter(ty),
                            payload,
                            &join(path, content),
                        )?,
                        // serde reads a missing value as an absent field:
                        // `None` for an option, refused otherwise.
                        None if matches!(ty, Type::Option(_)) => Wire::None,
                        None => {
                            return Err(
                                BridgeError::new(format!("missing field `{content}`")).at(path)
                            );
                        }
                    };
                    return Ok(Wire::Struct(vec![
                        (intern(tag), tag_wire),
                        (intern(content), value),
                    ]));
                }
                if case.fields.is_empty() {
                    if object
                        .get(content)
                        .is_some_and(|payload| !payload.is_null())
                    {
                        return Err(BridgeError::new(format!(
                            "unit case `{name}` takes no `{content}`"
                        ))
                        .at(path));
                    }
                    return Ok(Wire::Struct(vec![(intern(tag), tag_wire)]));
                }
                let payload = object.get(content).ok_or_else(|| {
                    BridgeError::new(format!("missing field `{content}`")).at(path)
                })?;
                let fields =
                    self.structure(scope, &case.fields, shape, payload, &join(path, content))?;
                Ok(Wire::Struct(vec![
                    (intern(tag), tag_wire),
                    (intern(content), Wire::Struct(fields)),
                ]))
            }
        }
    }

    /// The record an internally tagged value case carries (validation
    /// admits nothing else): its scope, fields and how they decode.
    fn tagged_record(
        &self,
        scope: Scope<'a>,
        ty: &Type,
    ) -> Result<(Scope<'a>, &'a [Field], StructShape)> {
        let Type::Ref(reference) = ty else {
            return Err(BridgeError::new(
                "an internally tagged case's value is not a record",
            ));
        };
        let (scope, def) = self.named(scope, reference)?;
        match &def.kind {
            TypeDefKind::Record { fields, strict } => {
                Ok((scope, fields.as_slice(), record_shape(*strict)))
            }
            _ => Err(BridgeError::new(format!(
                "an internally tagged case's value `{}` is not a record",
                def.name
            ))),
        }
    }

    // ── wire → JSON ──

    fn decode_payload(&self, ty: &Type, payload: &[u8]) -> Result<Value> {
        bmux_codec::from_typed_bytes_seed(
            payload,
            Decode {
                bridge: self,
                scope: self.scope,
                ty,
                adapter: false,
            },
        )
        .map_err(|error| BridgeError::new(error.to_string()))
    }

    fn default_json(
        &self,
        scope: Scope<'a>,
        field: &Field,
    ) -> std::result::Result<Value, BridgeError> {
        let wire = self.field_default(scope, field)?;
        let bytes =
            bmux_codec::to_typed_vec(&wire).map_err(|error| BridgeError::new(error.to_string()))?;
        bmux_codec::from_typed_bytes_seed(
            &bytes,
            Decode {
                bridge: self,
                scope,
                ty: &field.ty,
                adapter: bytes_adapter(&field.ty),
            },
        )
        .map_err(|error| BridgeError::new(error.to_string()))
    }
}

/// How a record's fields decode: strict records refuse unknown fields and
/// fill only `@default`s; lenient ones fill primitive and container fields.
const fn record_shape(strict: bool) -> StructShape {
    StructShape {
        strict,
        sequence: true,
        fill: if strict {
            Fill::Declared
        } else {
            Fill::Lenient
        },
    }
}

/// Which absent fields a struct fills in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fill {
    /// None (an operation's parameter envelope).
    Nothing,
    /// `@default` fields (a strict record or a variant case).
    Declared,
    /// `@default` fields, and primitive and container fields (a lenient
    /// record).
    Lenient,
}

/// How a struct's fields decode.
#[derive(Clone, Copy)]
struct StructShape {
    strict: bool,
    /// Accepts the fields as an array in declaration order (serde's struct
    /// visitor does for records, not for an externally tagged case).
    sequence: bool,
    fill: Fill,
}

impl StructShape {
    fn defaulted(self, field: &Field) -> bool {
        match self.fill {
            Fill::Nothing => false,
            Fill::Declared => field.default.is_some(),
            Fill::Lenient => {
                field.default.is_some()
                    || matches!(
                        field.ty,
                        Type::Primitive(_) | Type::List(_) | Type::Map(_, _) | Type::Option(_)
                    )
            }
        }
    }
}

/// `values` (one per field of `fields`, in order) without the optional
/// fields that are `None`: the generated type leaves them off the wire
/// (`ir::Field::omits_absent`).
fn omit_absent(fields: &[Field], values: Vec<(&'static str, Wire)>) -> Vec<(&'static str, Wire)> {
    fields
        .iter()
        .zip(values)
        .filter(|(field, (_, value))| !(field.omits_absent() && matches!(value, Wire::None)))
        .map(|(_, value)| value)
        .collect()
}

/// A unit case of a variant, in its tagging.
fn unit_case(tagging: Option<&Tagging>, case: &str) -> Wire {
    let name = intern(&case_name(case));
    match tagging {
        None => Wire::UnitVariant(name),
        Some(Tagging::Internal { tag }) => {
            Wire::Struct(vec![(intern(tag), Wire::String(name.to_owned()))])
        }
        Some(Tagging::Adjacent { tag, .. }) => {
            Wire::Struct(vec![(intern(tag), Wire::UnitVariant(name))])
        }
    }
}

/// A tag's case name, which serde reads only as a string.
fn tag_value(value: Option<&Value>, tag: &str, path: &str) -> Result<String> {
    match value {
        Some(Value::String(name)) => Ok(name.clone()),
        Some(other) => Err(BridgeError::new(format!(
            "expected the case name in `{tag}`, found {}",
            kind(other)
        ))
        .at(path)),
        None => Err(BridgeError::new(format!("missing field `{tag}`")).at(path)),
    }
}

fn enum_case_from(value: &Value) -> Option<String> {
    match value {
        Value::String(name) => Some(name.clone()),
        Value::Object(_) => match single_entry(value)? {
            (name, Value::Null) => Some(name.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn single_entry(value: &Value) -> Option<(&String, &Value)> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    object.iter().next()
}

fn unknown_case(name: &str, def: &TypeDef, path: &str) -> BridgeError {
    BridgeError::new(format!("unknown case `{name}` of `{}`", def.name)).at(path)
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(number) if number.is_f64() => "a floating point number",
        Value::Number(_) => "an integer",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn unsigned<T: TryFrom<u64>>(value: &Value, path: &str) -> Result<T> {
    let number = value.as_u64().ok_or_else(|| {
        BridgeError::new(format!(
            "expected an unsigned integer, found {}",
            kind(value)
        ))
        .at(path)
    })?;
    T::try_from(number).map_err(|_| BridgeError::new(format!("{number} is out of range")).at(path))
}

fn signed<T: TryFrom<i64>>(value: &Value, path: &str) -> Result<T> {
    let number = value.as_i64().ok_or_else(|| {
        BridgeError::new(format!("expected an integer, found {}", kind(value))).at(path)
    })?;
    T::try_from(number).map_err(|_| BridgeError::new(format!("{number} is out of range")).at(path))
}

/// A `u128` as `bmux_plugin_sdk::U128` reads JSON: its decimal string, or a
/// non-negative integer.
fn decimal_u128(value: &Value, path: &str) -> Result<u128> {
    let parsed = match value {
        Value::String(text) => parse_decimal_u128(text),
        Value::Number(number) => number.as_u64().map(u128::from),
        _ => None,
    };
    parsed.ok_or_else(|| {
        BridgeError::new(format!(
            "expected a u128 (a decimal string), found {}",
            kind(value)
        ))
        .at(path)
    })
}

/// Digits only, as `bmux_plugin_sdk::U128` reads its string.
fn parse_decimal_u128(text: &str) -> Option<u128> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// A map key from its JSON object key, as `serde_json` reads keys.
fn map_key(ty: &Type, name: &str) -> Result<Wire> {
    let number = || -> Result<i128> {
        name.parse::<i128>()
            .map_err(|_| BridgeError::new(format!("map key `{name}` is not an integer")))
    };
    let fit = |value: i128| BridgeError::new(format!("map key {value} is out of range"));
    Ok(match ty {
        Type::Primitive(Primitive::String) => Wire::String(name.to_owned()),
        Type::Primitive(Primitive::U128) => Wire::String(
            parse_decimal_u128(name)
                .ok_or_else(|| BridgeError::new(format!("map key `{name}` is not a u128")))?
                .to_string(),
        ),
        Type::Primitive(Primitive::Uuid) => Wire::Bytes(
            parse_uuid(name)
                .ok_or_else(|| BridgeError::new(format!("map key `{name}` is not a UUID")))?
                .to_vec(),
        ),
        Type::Primitive(primitive) => {
            let value = number()?;
            match primitive {
                Primitive::U8 => Wire::U8(u8::try_from(value).map_err(|_| fit(value))?),
                Primitive::U16 => Wire::U16(u16::try_from(value).map_err(|_| fit(value))?),
                Primitive::U32 => Wire::U32(u32::try_from(value).map_err(|_| fit(value))?),
                Primitive::U64 => Wire::U64(u64::try_from(value).map_err(|_| fit(value))?),
                Primitive::I8 => Wire::I8(i8::try_from(value).map_err(|_| fit(value))?),
                Primitive::I16 => Wire::I16(i16::try_from(value).map_err(|_| fit(value))?),
                Primitive::I32 => Wire::I32(i32::try_from(value).map_err(|_| fit(value))?),
                Primitive::I64 => Wire::I64(i64::try_from(value).map_err(|_| fit(value))?),
                _ => return Err(BridgeError::new("unsupported map key type")),
            }
        }
        _ => return Err(BridgeError::new("unsupported map key type")),
    })
}

/// A UUID in any form `Uuid::parse_str` reads: hyphenated, simple, braced
/// or URN.
fn parse_uuid(text: &str) -> Option<[u8; 16]> {
    let text = text
        .strip_prefix("urn:uuid:")
        .or_else(|| {
            text.strip_prefix('{')
                .and_then(|rest| rest.strip_suffix('}'))
        })
        .unwrap_or(text);
    let hex: String = match text.len() {
        32 => text.to_owned(),
        36 => {
            let bytes = text.as_bytes();
            if [8, 13, 18, 23].iter().any(|&index| bytes[index] != b'-') {
                return None;
            }
            text.chars().filter(|ch| *ch != '-').collect()
        }
        _ => return None,
    };
    if hex.len() != 32 || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0_u8; 16];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn format_uuid(bytes: &[u8]) -> Option<String> {
    if bytes.len() != 16 {
        return None;
    }
    let mut out = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{byte:02x}");
    }
    Some(out)
}

// ── Decoding ─────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct Decode<'b, 'a> {
    bridge: &'b Bridge<'a>,
    scope: Scope<'a>,
    ty: &'b Type,
    adapter: bool,
}

impl<'b, 'a> Decode<'b, 'a> {
    const fn with(self, scope: Scope<'a>, ty: &'b Type, adapter: bool) -> Self {
        Self {
            bridge: self.bridge,
            scope,
            ty,
            adapter,
        }
    }
}

fn custom<E: de::Error>(error: impl fmt::Display) -> E {
    E::custom(error)
}

fn float(value: f64) -> Value {
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

/// Visits one primitive the codec read with the type's own method.
struct PrimitiveVisitor(Primitive);

impl Visitor<'_> for PrimitiveVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}", self.0)
    }
    fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<Value, E> {
        Ok(Value::Bool(value))
    }
    fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<Value, E> {
        Ok(Value::from(value))
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<Value, E> {
        Ok(Value::from(value))
    }
    fn visit_f32<E: de::Error>(self, value: f32) -> std::result::Result<Value, E> {
        Ok(float(f64::from(value)))
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> std::result::Result<Value, E> {
        Ok(float(value))
    }
    fn visit_char<E: de::Error>(self, value: char) -> std::result::Result<Value, E> {
        Ok(Value::String(value.to_string()))
    }
    fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Value, E> {
        if self.0 == Primitive::U128 {
            // The generated type refuses anything else.
            return parse_decimal_u128(value)
                .map(|number| Value::String(number.to_string()))
                .ok_or_else(|| E::invalid_value(de::Unexpected::Str(value), &"a u128"));
        }
        Ok(Value::String(value.to_owned()))
    }
    fn visit_bytes<E: de::Error>(self, value: &[u8]) -> std::result::Result<Value, E> {
        if self.0 == Primitive::Uuid {
            return format_uuid(value)
                .map(Value::String)
                .ok_or_else(|| E::invalid_length(value.len(), &"16 bytes"));
        }
        Ok(Value::Array(
            value.iter().map(|byte| Value::from(*byte)).collect(),
        ))
    }
}

impl<'de> DeserializeSeed<'de> for Decode<'_, '_> {
    type Value = Value;

    #[allow(clippy::too_many_lines)] // one arm per contract type
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Value, D::Error> {
        match self.ty {
            Type::Primitive(primitive) => {
                let visitor = PrimitiveVisitor(*primitive);
                match primitive {
                    Primitive::Bool => deserializer.deserialize_bool(visitor),
                    Primitive::U8 => deserializer.deserialize_u8(visitor),
                    Primitive::U16 => deserializer.deserialize_u16(visitor),
                    Primitive::U32 => deserializer.deserialize_u32(visitor),
                    Primitive::U64 => deserializer.deserialize_u64(visitor),
                    Primitive::I8 => deserializer.deserialize_i8(visitor),
                    Primitive::I16 => deserializer.deserialize_i16(visitor),
                    Primitive::I32 => deserializer.deserialize_i32(visitor),
                    Primitive::I64 => deserializer.deserialize_i64(visitor),
                    Primitive::F32 => deserializer.deserialize_f32(visitor),
                    Primitive::F64 => deserializer.deserialize_f64(visitor),
                    Primitive::Char => deserializer.deserialize_char(visitor),
                    Primitive::String | Primitive::U128 => deserializer.deserialize_string(visitor),
                    Primitive::Uuid => deserializer.deserialize_bytes(visitor),
                    Primitive::Bytes if self.adapter => deserializer.deserialize_byte_buf(visitor),
                    Primitive::Bytes => {
                        let element = Type::Primitive(Primitive::U8);
                        deserializer
                            .deserialize_seq(SeqVisitor(self.with(self.scope, &element, false)))
                    }
                    Primitive::Json => Value::deserialize(deserializer),
                }
            }
            Type::Unit => {
                struct UnitVisitor;
                impl Visitor<'_> for UnitVisitor {
                    type Value = Value;
                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str("unit")
                    }
                    fn visit_unit<E: de::Error>(self) -> std::result::Result<Value, E> {
                        Ok(Value::Null)
                    }
                }
                deserializer.deserialize_unit(UnitVisitor)
            }
            Type::Option(inner) => {
                struct OptionVisitor<'b, 'a>(Decode<'b, 'a>);
                impl<'de> Visitor<'de> for OptionVisitor<'_, '_> {
                    type Value = Value;
                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str("an option")
                    }
                    fn visit_none<E: de::Error>(self) -> std::result::Result<Value, E> {
                        Ok(Value::Null)
                    }
                    fn visit_some<D: Deserializer<'de>>(
                        self,
                        deserializer: D,
                    ) -> std::result::Result<Value, D::Error> {
                        self.0.deserialize(deserializer)
                    }
                }
                deserializer.deserialize_option(OptionVisitor(self.with(
                    self.scope,
                    inner,
                    self.adapter,
                )))
            }
            Type::List(inner) => {
                if self.adapter {
                    deserializer.deserialize_byte_buf(PrimitiveVisitor(Primitive::Bytes))
                } else {
                    deserializer.deserialize_seq(SeqVisitor(self.with(self.scope, inner, false)))
                }
            }
            Type::Tuple(items) => deserializer.deserialize_tuple(
                items.len(),
                TupleVisitor {
                    decode: self,
                    items,
                },
            ),
            Type::Map(key, value) => deserializer.deserialize_map(MapVisitor {
                key: self.with(self.scope, key, false),
                value: self.with(self.scope, value, false),
            }),
            Type::Result(ok, error) => deserializer.deserialize_enum(
                "Result",
                &["Ok", "Err"],
                ResultVisitor {
                    ok: self.with(self.scope, ok, false),
                    error: self.with(self.scope, error, false),
                },
            ),
            Type::Ref(reference) => {
                let (scope, def) = self.bridge.named(self.scope, reference).map_err(custom)?;
                let named = Named {
                    decode: self,
                    scope,
                    def,
                };
                named.deserialize(deserializer)
            }
            Type::Stream(_) | Type::Future(_) | Type::Own(_) | Type::Borrow(_) => {
                Err(custom("streams, futures and handles have no JSON form"))
            }
        }
    }
}

struct SeqVisitor<'b, 'a>(Decode<'b, 'a>);

impl<'de> Visitor<'de> for SeqVisitor<'_, '_> {
    type Value = Value;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a sequence")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> std::result::Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(item) = access.next_element_seed(self.0)? {
            out.push(item);
        }
        Ok(Value::Array(out))
    }
}

struct TupleVisitor<'b, 'a> {
    decode: Decode<'b, 'a>,
    items: &'b [Type],
}

impl<'de> Visitor<'de> for TupleVisitor<'_, '_> {
    type Value = Value;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "a tuple of {}", self.items.len())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> std::result::Result<Value, A::Error> {
        let mut out = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            let value = access
                .next_element_seed(self.decode.with(self.decode.scope, item, false))?
                .ok_or_else(|| de::Error::invalid_length(index, &self))?;
            out.push(value);
        }
        if access.next_element::<IgnoredAny>()?.is_some() {
            return Err(de::Error::invalid_length(self.items.len() + 1, &self));
        }
        Ok(Value::Array(out))
    }
}

struct MapVisitor<'b, 'a> {
    key: Decode<'b, 'a>,
    value: Decode<'b, 'a>,
}

impl<'de> Visitor<'de> for MapVisitor<'_, '_> {
    type Value = Value;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a map")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> std::result::Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(key) = access.next_key_seed(self.key)? {
            let key = match key {
                Value::String(text) => text,
                other => other.to_string(),
            };
            out.insert(key, access.next_value_seed(self.value)?);
        }
        Ok(Value::Object(out))
    }
}

struct ResultVisitor<'b, 'a> {
    ok: Decode<'b, 'a>,
    error: Decode<'b, 'a>,
}

impl<'de> Visitor<'de> for ResultVisitor<'_, '_> {
    type Value = Value;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a result")
    }
    fn visit_enum<A: de::EnumAccess<'de>>(self, access: A) -> std::result::Result<Value, A::Error> {
        use de::VariantAccess as _;
        let (name, variant) = access.variant_seed(KeySeed)?;
        let (label, seed) = match name.as_str() {
            "Ok" => ("Ok", self.ok),
            "Err" => ("Err", self.error),
            other => return Err(de::Error::unknown_variant(other, &["Ok", "Err"])),
        };
        let value = variant.newtype_variant_seed(seed)?;
        let mut out = Map::new();
        out.insert(label.to_owned(), value);
        Ok(Value::Object(out))
    }
}

/// A named type: record, enum, flags or variant.
struct Named<'b, 'a> {
    decode: Decode<'b, 'a>,
    scope: Scope<'a>,
    def: &'a TypeDef,
}

impl<'de> DeserializeSeed<'de> for Named<'_, '_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Value, D::Error> {
        match &self.def.kind {
            TypeDefKind::Record { fields, strict } => deserializer.deserialize_struct(
                "",
                &[],
                StructVisitor {
                    decode: self.decode,
                    scope: self.scope,
                    fields,
                    shape: record_shape(*strict),
                    first: None,
                },
            ),
            TypeDefKind::Enum { cases } => deserializer.deserialize_enum(
                "",
                &[],
                EnumVisitor {
                    def: self.def,
                    cases,
                },
            ),
            TypeDefKind::Flags { .. } => {
                deserializer.deserialize_u64(PrimitiveVisitor(Primitive::U64))
            }
            TypeDefKind::Newtype { inner } => self
                .decode
                .with(self.scope, inner, false)
                .deserialize(deserializer),
            TypeDefKind::Variant {
                cases,
                strict,
                tagging,
            } => {
                let visitor = VariantVisitor {
                    decode: self.decode,
                    scope: self.scope,
                    def: self.def,
                    cases,
                    strict: *strict,
                    tagging: tagging.as_ref(),
                };
                match tagging {
                    None => deserializer.deserialize_enum("", &[], visitor),
                    Some(_) => deserializer.deserialize_any(visitor),
                }
            }
            TypeDefKind::Resource { .. } => Err(custom("resources have no JSON form")),
        }
    }
}

/// Reads one field key (raw or tagged) as a string.
struct KeySeed;

impl<'de> DeserializeSeed<'de> for KeySeed {
    type Value = String;
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<String, D::Error> {
        struct KeyVisitor;
        impl Visitor<'_> for KeyVisitor {
            type Value = String;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a field name")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<String, E> {
                Ok(value.to_owned())
            }
        }
        deserializer.deserialize_identifier(KeyVisitor)
    }
}

/// Fields of a record or struct case.
struct StructVisitor<'b, 'a> {
    decode: Decode<'b, 'a>,
    scope: Scope<'a>,
    fields: &'a [Field],
    shape: StructShape,
    /// An internal tag already read from the same map, to put first.
    first: Option<(String, Value)>,
}

impl StructVisitor<'_, '_> {
    fn read<'de, A: MapAccess<'de>>(
        self,
        mut access: A,
        skip: Option<&str>,
    ) -> std::result::Result<Value, A::Error> {
        let mut out = Map::new();
        if let Some((key, value)) = self.first {
            out.insert(key, value);
        }
        let mut seen = BTreeSet::new();
        while let Some(key) = access.next_key_seed(KeySeed)? {
            if Some(key.as_str()) == skip {
                return Err(de::Error::duplicate_field("tag"));
            }
            match self
                .fields
                .iter()
                .find(|field| field_key(&field.name) == key)
            {
                Some(field) => {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    let adapter = bytes_adapter(&field.ty);
                    match &field.ty {
                        // The generated type writes no `None` back.
                        Type::Option(inner) if field.omits_absent() => {
                            let present = Present(self.decode.with(self.scope, inner, adapter));
                            if let Some(value) = access.next_value_seed(present)? {
                                out.insert(key, value);
                            }
                        }
                        ty => {
                            let decode = self.decode.with(self.scope, ty, adapter);
                            out.insert(key, access.next_value_seed(decode)?);
                        }
                    }
                }
                None if self.shape.strict => {
                    return Err(de::Error::custom(format!("unknown field `{key}`")));
                }
                None => {
                    access.next_value::<IgnoredAny>()?;
                }
            }
        }
        for field in self.fields {
            let key = field_key(&field.name);
            // An absent optional field is `None`, which stays absent.
            if seen.contains(&key) || field.omits_absent() {
                continue;
            }
            let value = if self.decode.bridge.defaulted(self.scope, self.shape, field) {
                self.decode
                    .bridge
                    .default_json(self.scope, field)
                    .map_err(custom)?
            } else {
                return Err(de::Error::custom(format!("missing field `{key}`")));
            };
            out.insert(key, value);
        }
        Ok(Value::Object(out))
    }
}

impl<'de> Visitor<'de> for StructVisitor<'_, '_> {
    type Value = Value;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a struct")
    }
    fn visit_map<A: MapAccess<'de>>(self, access: A) -> std::result::Result<Value, A::Error> {
        self.read(access, None)
    }
}

/// An optional field's value, or `None` for a `None` (decoded through the
/// option's inner type).
struct Present<'b, 'a>(Decode<'b, 'a>);

impl<'de> DeserializeSeed<'de> for Present<'_, '_> {
    type Value = Option<Value>;
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Option<Value>, D::Error> {
        struct PresentVisitor<'b, 'a>(Decode<'b, 'a>);
        impl<'de> Visitor<'de> for PresentVisitor<'_, '_> {
            type Value = Option<Value>;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an option")
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Option<Value>, E> {
                Ok(None)
            }
            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> std::result::Result<Option<Value>, D::Error> {
                self.0.deserialize(deserializer).map(Some)
            }
        }
        deserializer.deserialize_option(PresentVisitor(self.0))
    }
}

struct EnumVisitor<'a> {
    def: &'a TypeDef,
    cases: &'a [crate::ir::EnumCase],
}

impl<'de> Visitor<'de> for EnumVisitor<'_> {
    type Value = Value;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "a case of `{}`", self.def.name)
    }
    fn visit_enum<A: de::EnumAccess<'de>>(self, access: A) -> std::result::Result<Value, A::Error> {
        use de::VariantAccess as _;
        let (name, variant) = access.variant_seed(KeySeed)?;
        if !self.cases.iter().any(|case| case_name(&case.name) == name) {
            return Err(de::Error::custom(format!(
                "unknown case `{name}` of `{}`",
                self.def.name
            )));
        }
        variant.unit_variant()?;
        Ok(Value::String(name))
    }
}

struct VariantVisitor<'b, 'a> {
    decode: Decode<'b, 'a>,
    scope: Scope<'a>,
    def: &'a TypeDef,
    cases: &'a [Case],
    strict: bool,
    tagging: Option<&'a Tagging>,
}

impl<'a> VariantVisitor<'_, 'a> {
    fn case<E: de::Error>(&self, name: &str) -> std::result::Result<&'a Case, E> {
        self.cases
            .iter()
            .find(|case| case_name(&case.name) == name)
            .ok_or_else(|| E::custom(format!("unknown case `{name}` of `{}`", self.def.name)))
    }

    fn payload_shape(&self) -> StructShape {
        StructShape {
            strict: self.strict,
            sequence: true,
            fill: Fill::Declared,
        }
    }
}

/// Reads a tag's case name: a string, or a unit variant (an adjacent tag).
struct CaseNameSeed;

impl<'de> DeserializeSeed<'de> for CaseNameSeed {
    type Value = String;
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<String, D::Error> {
        struct CaseVisitor;
        impl<'de> Visitor<'de> for CaseVisitor {
            type Value = String;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a case name")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<String, E> {
                Ok(value.to_owned())
            }
            fn visit_enum<A: de::EnumAccess<'de>>(
                self,
                access: A,
            ) -> std::result::Result<String, A::Error> {
                use de::VariantAccess as _;
                let (name, variant) = access.variant_seed(KeySeed)?;
                variant.unit_variant()?;
                Ok(name)
            }
        }
        deserializer.deserialize_any(CaseVisitor)
    }
}

impl<'de> Visitor<'de> for VariantVisitor<'_, '_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "a case of `{}`", self.def.name)
    }

    /// An externally tagged case.
    fn visit_enum<A: de::EnumAccess<'de>>(self, access: A) -> std::result::Result<Value, A::Error> {
        use de::VariantAccess as _;
        let (name, variant) = access.variant_seed(KeySeed)?;
        let case = self.case(&name)?;
        if let Some(ty) = &case.value {
            let value = variant.newtype_variant_seed(self.decode.with(
                self.scope,
                ty,
                bytes_adapter(ty),
            ))?;
            let mut out = Map::new();
            out.insert(name, value);
            return Ok(Value::Object(out));
        }
        if case.fields.is_empty() {
            variant.unit_variant()?;
            return Ok(Value::String(name));
        }
        let payload = variant.struct_variant(
            &[],
            StructVisitor {
                decode: self.decode,
                scope: self.scope,
                fields: &case.fields,
                shape: self.payload_shape(),
                first: None,
            },
        )?;
        let mut out = Map::new();
        out.insert(name, payload);
        Ok(Value::Object(out))
    }

    /// An internally or adjacently tagged case: the tag comes first.
    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> std::result::Result<Value, A::Error> {
        let Some(tagging) = self.tagging else {
            return Err(de::Error::custom("an externally tagged case is not a map"));
        };
        let (tag, content) = match tagging {
            Tagging::Internal { tag } => (tag.as_str(), None),
            Tagging::Adjacent { tag, content } => (tag.as_str(), Some(content.as_str())),
        };
        let Some(first) = access.next_key_seed(KeySeed)? else {
            return Err(de::Error::custom(format!("missing field `{tag}`")));
        };
        if first != tag {
            return Err(de::Error::custom(format!(
                "the `{tag}` tag must come before field `{first}`"
            )));
        }
        let name = access.next_value_seed(CaseNameSeed)?;
        let case = self.case(&name)?;
        let Some(content) = content else {
            // A value case's record fields sit beside the tag.
            let (scope, fields, shape) = match &case.value {
                Some(ty) => self
                    .decode
                    .bridge
                    .tagged_record(self.scope, ty)
                    .map_err(custom)?,
                None => (self.scope, case.fields.as_slice(), self.payload_shape()),
            };
            return StructVisitor {
                decode: self.decode,
                scope,
                fields,
                shape,
                first: Some((tag.to_owned(), Value::String(name))),
            }
            .read(access, Some(tag));
        };
        let mut out = Map::new();
        out.insert(tag.to_owned(), Value::String(name.clone()));
        let mut found = false;
        while let Some(key) = access.next_key_seed(KeySeed)? {
            if key == content && !found {
                found = true;
                if let Some(ty) = &case.value {
                    let value = access.next_value_seed(self.decode.with(
                        self.scope,
                        ty,
                        bytes_adapter(ty),
                    ))?;
                    out.insert(content.to_owned(), value);
                } else if case.fields.is_empty() {
                    access.next_value::<()>()?;
                } else {
                    let payload = access.next_value_seed(PayloadSeed {
                        decode: self.decode,
                        scope: self.scope,
                        fields: &case.fields,
                        shape: self.payload_shape(),
                    })?;
                    out.insert(content.to_owned(), payload);
                }
            } else if self.strict || key == tag || key == content {
                return Err(de::Error::custom(format!("unexpected field `{key}`")));
            } else {
                access.next_value::<IgnoredAny>()?;
            }
        }
        if !found {
            match &case.value {
                // serde reads a missing value as an absent field.
                Some(Type::Option(_)) => {
                    out.insert(content.to_owned(), Value::Null);
                }
                Some(_) => return Err(de::Error::custom(format!("missing field `{content}`"))),
                None if !case.fields.is_empty() => {
                    return Err(de::Error::custom(format!("missing field `{content}`")));
                }
                None => {}
            }
        }
        Ok(Value::Object(out))
    }
}

struct PayloadSeed<'b, 'a> {
    decode: Decode<'b, 'a>,
    scope: Scope<'a>,
    fields: &'a [Field],
    shape: StructShape,
}

impl<'de> DeserializeSeed<'de> for PayloadSeed<'_, '_> {
    type Value = Value;
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Value, D::Error> {
        deserializer.deserialize_struct(
            "",
            &[],
            StructVisitor {
                decode: self.decode,
                scope: self.scope,
                fields: self.fields,
                shape: self.shape,
                first: None,
            },
        )
    }
}

// ── Manifests ────────────────────────────────────────────────────────────

/// One provided service of a plugin manifest, ready for JSON calls: where
/// it routes and the contract its frames are checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestService {
    /// Capability guarding the service.
    pub capability: String,
    /// Routed kind: `query` or `command`.
    pub kind: crate::ir::ServiceKind,
    /// The interface's contract.
    pub schema: ServiceSchema,
    /// Its SHA-256 identity, the checked frame's evidence.
    pub contract: Vec<u8>,
}

/// A manifest's `service_schemas`: the wire definitions every provided
/// operation interface reaches, shared, and which package declares each.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContractSet {
    /// `(interface wire id, declaring package id)` per provided interface.
    pub interfaces: Vec<(String, String)>,
    /// Their [`contract_closure`].
    pub packages: Vec<Package>,
}

impl ContractSet {
    /// The packages as the compact JSON the manifest embeds.
    ///
    /// # Panics
    /// Never: the IR always serializes.
    #[must_use]
    pub fn packages_json(&self) -> String {
        serde_json::to_string(&self.packages).expect("contract IR serializes")
    }

    /// The schema of one interface of the set.
    #[must_use]
    pub fn schema(&self, interface_id: &str) -> Option<ServiceSchema> {
        let (_, package) = self.interfaces.iter().find(|(id, _)| id == interface_id)?;
        Some(ServiceSchema {
            package: package.clone(),
            interface_id: interface_id.to_owned(),
            packages: self.packages.clone(),
        })
    }
}

#[derive(serde::Deserialize)]
struct ManifestView {
    #[serde(default)]
    services: Vec<ManifestServiceView>,
    #[serde(default)]
    service_schemas: Option<ManifestSchemasView>,
    #[serde(default)]
    modeled_service_contracts: Vec<ManifestContractView>,
}

#[derive(serde::Deserialize)]
struct ManifestServiceView {
    capability: String,
    kind: crate::ir::ServiceKind,
    interface_id: String,
}

#[derive(serde::Deserialize)]
struct ManifestSchemasView {
    interfaces: Vec<(String, String)>,
    packages: String,
}

#[derive(serde::Deserialize)]
struct ManifestContractView {
    interface_id: String,
    contract: Vec<u8>,
}

/// The service `interface_id` a plugin manifest (generated from BPDL, as
/// bundled definitions and packaged dylibs both carry it) provides.
///
/// The embedded schema must reproduce the identity the manifest's modeled
/// contract evidence names, when the manifest carries one; the provider
/// checks it again on every frame.
///
/// # Errors
/// The manifest is not TOML, does not provide the interface as a query or
/// command service, carries no schema for it, or its schema disagrees with
/// its contract evidence.
pub fn manifest_service(manifest_toml: &str, interface_id: &str) -> Result<ManifestService> {
    let manifest: ManifestView = bmux_toml::from_str(manifest_toml)
        .map_err(|error| BridgeError::new(format!("invalid plugin manifest: {error}")))?;
    let service = manifest
        .services
        .iter()
        .find(|service| {
            service.interface_id == interface_id
                && matches!(
                    service.kind,
                    crate::ir::ServiceKind::Query | crate::ir::ServiceKind::Command
                )
        })
        .ok_or_else(|| {
            let known = manifest
                .services
                .iter()
                .filter(|service| service.kind != crate::ir::ServiceKind::Event)
                .map(|service| service.interface_id.as_str())
                .collect::<Vec<_>>();
            BridgeError::new(format!(
                "the plugin provides no service `{interface_id}` (it provides: {})",
                if known.is_empty() {
                    "none".to_owned()
                } else {
                    known.join(", ")
                }
            ))
        })?;
    let missing = || {
        BridgeError::new(format!(
            "the plugin's manifest carries no BPDL schema for `{interface_id}`"
        ))
    };
    let schemas = manifest.service_schemas.as_ref().ok_or_else(missing)?;
    let (_, package) = schemas
        .interfaces
        .iter()
        .find(|(id, _)| id == interface_id)
        .ok_or_else(missing)?;
    let packages: Vec<Package> = serde_json::from_str(&schemas.packages)
        .map_err(|error| BridgeError::new(format!("invalid embedded schema: {error}")))?;
    let schema = ServiceSchema {
        package: package.clone(),
        interface_id: interface_id.to_owned(),
        packages,
    };
    let contract = schema.identity();
    if contract.is_empty() {
        return Err(BridgeError::new(format!(
            "the embedded schema of `{interface_id}` does not resolve"
        )));
    }
    if let Some(evidence) = manifest
        .modeled_service_contracts
        .iter()
        .find(|evidence| evidence.interface_id == interface_id)
        && evidence.contract != contract
    {
        return Err(BridgeError::new(format!(
            "the embedded schema of `{interface_id}` does not match the plugin's contract"
        )));
    }
    Ok(ManifestService {
        capability: service.capability.clone(),
        kind: service.kind,
        schema,
        contract,
    })
}
