//! Rust codegen for a BPDL schema.
//!
//! Given a validated [`crate::ast::Schema`], produces a string of Rust
//! source that defines:
//!
//! - Structs for each `record` (with `Clone`, `Debug`, `PartialEq`,
//!   and serde derives).
//! - Enums for each `variant` (tagged union) and `enum` (pure tag).
//! - A `#[serde(transparent)]` tuple struct for each `newtype`, with the
//!   derives, conversions, accessors and `Display` its inner type supports.
//! - `impl Default` for any `enum`/`variant` with a `@default` case, and
//!   for any record whose every field declares a `@default`.
//! - `#[serde(deny_unknown_fields)]` for `@strict` records and variants,
//!   `#[serde(tag = ..)]` (and `content = ..`) for `@tag`ged variants, and
//!   `#[serde(default ..)]` for `@default` fields.
//! - A `<Iface>Service` async trait bundling every `query` and
//!   `command`.
//! - `CapabilityId`, `InterfaceId`, `OperationId`, and event-kind
//!   constants for schema-declared surfaces.
//!
//! Qualified type references (`<alias>.<type>`) are resolved against a
//! caller-provided [`ImportMap`], which maps each alias to the Rust
//! crate path where the imported bindings live.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

#[path = "codegen_author.rs"]
mod author;

use crate::ast::{
    CapabilityDecl, DeliveryMode, EnumDef, Field, FieldDefault, Interface, InterfaceItem, Literal,
    Operation, Primitive, RecordDef, Schema, TypeRef, VariantCase, VariantDef, VariantTagging,
};

/// Resolution table used by codegen to turn qualified BPDL type
/// references (`windows.pane-state`) into Rust paths
/// (`::bmux_tabs_plugin_api::tabs_state::PaneState`).
///
/// Keys are the import aliases declared in the schema's `import`
/// directives; values are the [`ImportInfo`] describing the target crate.
pub type ImportMap = BTreeMap<String, ImportInfo>;

type OwnTypeMap = BTreeMap<String, BTreeSet<String>>;
/// Interface and name of each type that cannot derive `Eq`: two interfaces may give the same name
/// to different types.
type NonEqTypeSet = BTreeSet<(String, String)>;

/// The primitive each visible `newtype` wraps: this schema's by interface
/// name, and each import's by alias (an imported type name resolves to the
/// first interface defining it, as [`resolve_qualified`] does).
struct Newtypes {
    own: BTreeMap<String, BTreeMap<String, Primitive>>,
    imported: BTreeMap<String, BTreeMap<String, Primitive>>,
}

fn schema_newtypes(schema: &Schema) -> BTreeMap<String, BTreeMap<String, Primitive>> {
    schema
        .interfaces
        .iter()
        .map(|iface| {
            let newtypes = iface
                .items
                .iter()
                .filter_map(|item| match item {
                    InterfaceItem::Newtype(newtype) => match newtype.inner {
                        TypeRef::Primitive(inner) => Some((newtype.name.clone(), inner)),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            (iface.name.clone(), newtypes)
        })
        .collect()
}

impl Newtypes {
    fn new(schema: &Schema, imports: &ImportMap) -> Self {
        let imported = imports
            .iter()
            .map(|(alias, info)| {
                let mut merged = BTreeMap::new();
                for newtypes in schema_newtypes(&info.schema).into_values() {
                    for (name, inner) in newtypes {
                        merged.entry(name).or_insert(inner);
                    }
                }
                (alias.clone(), merged)
            })
            .collect();
        Self {
            own: schema_newtypes(schema),
            imported,
        }
    }
}

/// [`Newtypes`] seen from one interface, whose unqualified names are local.
#[derive(Clone, Copy)]
struct NewtypeScope<'a> {
    newtypes: &'a Newtypes,
    iface: &'a str,
}

impl NewtypeScope<'_> {
    /// The primitive `ty` wraps when it names a newtype.
    fn inner(self, ty: &TypeRef) -> Option<Primitive> {
        let (table, name) = match ty {
            TypeRef::Named(name) => (self.newtypes.own.get(self.iface), name),
            TypeRef::Qualified { alias, name } => (
                self.newtypes
                    .imported
                    .get(alias)
                    .or_else(|| self.newtypes.own.get(alias)),
                name,
            ),
            _ => return None,
        };
        table?.get(name).copied()
    }
}

/// The crate path the full emission names the identifier newtypes through.
const SDK: &str = "::bmux_plugin_sdk";
/// The crate that owns the identifier newtypes (the SDK re-exports them), as
/// the data-types-only emission names them.
const IDENT: &str = "::bmux_plugin_ident";

/// Resolution target for a single import alias.
#[derive(Debug, Clone)]
pub struct ImportInfo {
    /// Rust crate path the generated code should prefix onto imported
    /// type references, e.g. `::bmux_tabs_plugin_api`.
    pub crate_path: String,
    /// The imported plugin's parsed schema. Used to find which
    /// interface a qualified type belongs to (so the emitted path
    /// includes the right submodule).
    pub schema: Schema,
}

fn interface_module_counts(schema: &Schema) -> BTreeMap<&str, usize> {
    let mut counts = BTreeMap::new();
    for iface in &schema.interfaces {
        *counts.entry(iface.name.as_str()).or_default() += 1;
    }
    counts
}

fn interface_module_name(iface: &Interface, duplicate_name: bool) -> String {
    if duplicate_name {
        format!(
            "{}_v{}",
            snake_case(&iface.name),
            iface
                .interface_version
                .expect("validated duplicate interface names require explicit versions")
        )
    } else {
        rust_member(&iface.name)
    }
}

/// Rust module path segment generated for an IR interface: the snake-case
/// name, suffixed `_vN` when the package declares a versioned family under
/// that name. Matches the modules [`emit_with_imports`] produces.
#[must_use]
pub fn interface_module(package: &crate::ir::Package, iface: &crate::ir::Interface) -> String {
    let duplicate = package
        .interfaces
        .iter()
        .filter(|candidate| candidate.name == iface.name)
        .count()
        > 1;
    match (duplicate, iface.version) {
        (true, Some(version)) => format!("{}_v{version}", snake_case(&iface.name)),
        _ => rust_member(&iface.name),
    }
}

/// Emit a Rust module for the entire schema with no imports resolved.
///
/// Suitable for schemas that do not use qualified type references.
#[must_use]
pub fn emit(schema: &Schema) -> String {
    emit_with_imports(schema, &ImportMap::new())
}

/// Emit the command handler trait (`Commands`) of a plugin's complete
/// manifest: one `async fn` per manifest command, typed for the commands
/// `package` declares in BPDL. `root` is the Rust path of the module that
/// holds `package`'s generated `commands` module. Empty without commands.
///
/// # Errors
/// The manifest is not TOML, a command has no name, or two commands map to
/// the same Rust method name.
pub fn emit_command_handlers(
    package: &crate::ir::Package,
    manifest: &str,
    root: &str,
) -> Result<String, String> {
    author::command_handlers(package, manifest, root)
}

/// Emit a Rust module for the entire schema, resolving qualified type
/// references through `imports`.
#[must_use]
pub fn emit_with_imports(schema: &Schema, imports: &ImportMap) -> String {
    let mut out = String::new();
    let own_types = own_type_map(schema);
    let non_eq_types = non_eq_type_set(schema, imports);
    let module_counts = interface_module_counts(schema);
    // Author bindings (provider traits, clients, commands, extension points)
    // are generated from the canonical IR.
    let package = crate::ir::lower(schema);
    let author = author::Author::new(&package, imports, &own_types);
    out.push_str("// AUTO-GENERATED FROM BPDL. DO NOT EDIT BY HAND.\n\n");
    emit_capabilities(&schema.capabilities, SDK, &mut out);
    for (iface, ir_iface) in schema.interfaces.iter().zip(&package.interfaces) {
        let mut bindings = String::new();
        author.interface(ir_iface, &mut bindings);
        emit_interface(
            schema,
            iface,
            module_counts.get(iface.name.as_str()).copied().unwrap_or(0) > 1,
            imports,
            &own_types,
            &non_eq_types,
            &mut out,
        );
        out.push_str(&bindings);
        out.push_str("}\n\n");
    }
    author.commands(&mut out);
    author.extension_points(&mut out);
    emit_versioned_interface_aliases(schema, &module_counts, &mut out);
    emit_schema_service_declarations(schema, imports, &mut out);
    out
}

/// Emit only the data types of `schema` (records, variants, enums, flags and newtypes,
/// with their serde, `Default` and redacted `Debug` code) and its interface
/// identity, one module per interface as [`emit_with_imports`] lays them out,
/// resolving qualified type references through `imports`.
///
/// The identity is every plain constant the full emission declares: the
/// `capabilities` module, and in each interface module `SERVICE_CONTRACT`,
/// `INTERFACE_ID`, the `OP_*` operation identifiers and, for an `events`
/// interface, `EVENT_KIND`/`STATE_KIND` with the payload alias. They keep the
/// full emission's paths, values and types (the identifier newtypes come
/// from `bmux_plugin_ident`, which the SDK re-exports), so code naming them
/// compiles against either emission.
///
/// For consumers that read and write contract values but never host or call
/// the plugin's services, such as a browser frontend: the output references
/// no plugin SDK or IPC crate (BPDL `json` is `::serde_json::Value` and
/// `u128` is `::bmux_codec::U128`), so it builds wherever `serde`,
/// `serde_json`, `bmux_codec` and `bmux_plugin_ident` do.
#[must_use]
pub fn emit_types(schema: &Schema, imports: &ImportMap) -> String {
    let mut out = String::new();
    let own_types = own_type_map(schema);
    let non_eq_types = non_eq_type_set(schema, imports);
    let module_counts = interface_module_counts(schema);
    let newtypes = Newtypes::new(schema, imports);
    out.push_str(
        "// AUTO-GENERATED FROM BPDL (data types and identity only). DO NOT EDIT BY HAND.\n\n",
    );
    emit_capabilities(&schema.capabilities, IDENT, &mut out);
    for iface in &schema.interfaces {
        let duplicate = module_counts.get(iface.name.as_str()).copied().unwrap_or(0) > 1;
        let _ = writeln!(
            out,
            "pub mod {} {{",
            interface_module_name(iface, duplicate)
        );
        let mut types = String::new();
        let contract = crate::canonical::interface_contract(schema, iface, imports);
        let _ = writeln!(
            types,
            "    /// SHA-256 of canonical interface wire contract v2.\n    pub const SERVICE_CONTRACT: &[u8] = &{contract:?};\n"
        );
        emit_interface_types(
            iface,
            imports,
            &own_types,
            &non_eq_types,
            &newtypes,
            &mut types,
        );
        emit_interface_id(iface, IDENT, &mut types);
        emit_operation_constants(iface, IDENT, &mut types);
        emit_event_bindings(
            &schema.plugin.plugin_id,
            iface,
            imports,
            &own_types,
            IDENT,
            &mut types,
        );
        // `json` resolves to the SDK's re-export of `serde_json::Value`; name
        // the same type without the SDK.
        // `u128` resolves to the SDK's re-export of `bmux_codec::U128`.
        out.push_str(
            &types
                .replace("::bmux_plugin_sdk::JsonValue", "::serde_json::Value")
                .replace("::bmux_plugin_sdk::U128", "::bmux_codec::U128"),
        );
        out.push_str("}\n\n");
    }
    emit_versioned_interface_aliases(schema, &module_counts, &mut out);
    out
}

fn emit_interface_types(
    iface: &Interface,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    non_eq_types: &NonEqTypeSet,
    newtypes: &Newtypes,
    out: &mut String,
) {
    let newtypes = NewtypeScope {
        newtypes,
        iface: &iface.name,
    };
    let types = TypeScope {
        imports,
        own_types,
        newtypes,
    };
    let is_non_eq = |name: &String| non_eq_types.contains(&(iface.name.clone(), name.clone()));
    for item in &iface.items {
        match item {
            InterfaceItem::Record(r) => emit_record(r, types, is_non_eq(&r.name), out),
            InterfaceItem::Variant(v) => emit_variant(v, types, is_non_eq(&v.name), out),
            InterfaceItem::Enum(e) => emit_enum(e, out),
            InterfaceItem::Flags(f) => emit_flags(f, out),
            InterfaceItem::Newtype(n) => emit_newtype(n, types, out),
            InterfaceItem::Resource(r) => {
                let message = format!(
                    "BPDL resource `{}` has no Rust binding yet: resource handles need the host handle table",
                    r.name
                );
                let _ = writeln!(out, "    ::core::compile_error!({message:?});");
            }
            InterfaceItem::Query(_) | InterfaceItem::Command(_) | InterfaceItem::Events(_) => {}
        }
    }
}

fn emit_versioned_interface_aliases(
    schema: &Schema,
    module_counts: &BTreeMap<&str, usize>,
    out: &mut String,
) {
    for iface in &schema.interfaces {
        if module_counts.get(iface.name.as_str()).copied().unwrap_or(0) > 1
            && iface.interface_version == Some(1)
        {
            let base = rust_member(&iface.name);
            let versioned = interface_module_name(iface, true);
            let _ = writeln!(
                out,
                "/// Source-compatible alias for the immutable v1 interface.\npub use {versioned} as {base};\n"
            );
        }
    }
}

/// The records, variants and newtypes of `schema` that cannot derive `Eq`:
/// those a float or handle reaches through their fields, including through a
/// type of another interface of `schema` or of an import. An import's types are
/// judged by its own schema; the imports of an import are not resolved here, so
/// their types count as `Eq`.
fn non_eq_type_set(schema: &Schema, imports: &ImportMap) -> NonEqTypeSet {
    let imported: BTreeMap<&str, NonEqTypeSet> = imports
        .iter()
        .map(|(alias, import)| {
            (
                alias.as_str(),
                non_eq_type_set(&import.schema, &ImportMap::new()),
            )
        })
        .collect();
    let mut non_eq = BTreeSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for iface in &schema.interfaces {
            for item in &iface.items {
                let reaches =
                    |ty: &TypeRef| type_contains_non_eq(ty, &iface.name, &non_eq, &imported);
                let (name, has_non_eq) = match item {
                    InterfaceItem::Record(record) => (
                        &record.name,
                        record.fields.iter().any(|field| reaches(&field.ty)),
                    ),
                    InterfaceItem::Variant(variant) => (
                        &variant.name,
                        variant.cases.iter().any(|case| {
                            case.payload
                                .iter()
                                .map(|field| &field.ty)
                                .chain(&case.value)
                                .any(reaches)
                        }),
                    ),
                    InterfaceItem::Newtype(newtype) => (&newtype.name, reaches(&newtype.inner)),
                    InterfaceItem::Enum(_)
                    | InterfaceItem::Flags(_)
                    | InterfaceItem::Resource(_)
                    | InterfaceItem::Query(_)
                    | InterfaceItem::Command(_)
                    | InterfaceItem::Events(_) => continue,
                };
                if has_non_eq && non_eq.insert((iface.name.clone(), name.clone())) {
                    changed = true;
                }
            }
        }
    }
    non_eq
}

/// Whether a float or handle reaches `ty`, used in `iface`. `non_eq_types` holds this schema's
/// non-`Eq` types found so far; `imported` holds each import alias's. A
/// qualified name whose alias is not an import names another interface of this
/// schema.
fn type_contains_non_eq(
    ty: &TypeRef,
    iface: &str,
    non_eq_types: &NonEqTypeSet,
    imported: &BTreeMap<&str, NonEqTypeSet>,
) -> bool {
    match ty {
        // Handles and async values have no Rust binding yet; see
        // [`unsupported_type`].
        TypeRef::Primitive(Primitive::F32 | Primitive::F64)
        | TypeRef::Stream(_)
        | TypeRef::Future(_)
        | TypeRef::Own(_)
        | TypeRef::Borrow(_) => true,
        TypeRef::Primitive(_) | TypeRef::Unit => false,
        TypeRef::Named(name) => non_eq_types.contains(&(iface.to_owned(), name.clone())),
        // An imported type is named without its interface.
        TypeRef::Qualified { alias, name } => imported.get(alias.as_str()).map_or_else(
            || non_eq_types.contains(&(alias.clone(), name.clone())),
            |types| types.iter().any(|(_, imported)| imported == name),
        ),
        TypeRef::Option(inner) | TypeRef::List(inner) => {
            type_contains_non_eq(inner, iface, non_eq_types, imported)
        }
        TypeRef::Map(key, value) | TypeRef::Result(key, value) => {
            type_contains_non_eq(key, iface, non_eq_types, imported)
                || type_contains_non_eq(value, iface, non_eq_types, imported)
        }
        TypeRef::Tuple(items) => items
            .iter()
            .any(|item| type_contains_non_eq(item, iface, non_eq_types, imported)),
    }
}

fn own_type_map(schema: &Schema) -> OwnTypeMap {
    schema
        .interfaces
        .iter()
        .map(|iface| {
            let types = iface
                .items
                .iter()
                .filter_map(crate::validator::defined_type_name)
                .cloned()
                .collect::<BTreeSet<_>>();
            (iface.name.clone(), types)
        })
        .collect()
}

fn emit_capabilities(capabilities: &[CapabilityDecl], ids: &str, out: &mut String) {
    if capabilities.is_empty() {
        return;
    }

    out.push_str("/// Capability identifiers declared by this plugin schema.\n");
    out.push_str("pub mod capabilities {\n");
    for capability in capabilities {
        let _ = writeln!(
            out,
            "    /// Capability id `{}`.\n    pub const {}: {ids}::CapabilityId = {ids}::CapabilityId::from_static(\"{}\");\n",
            capability.id, capability.name, capability.id,
        );
    }
    out.push_str("}\n\n");
}

fn emit_interface(
    schema: &Schema,
    iface: &Interface,
    duplicate_name: bool,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    non_eq_types: &NonEqTypeSet,
    out: &mut String,
) {
    let plugin_id = &schema.plugin.plugin_id;
    let module_name = interface_module_name(iface, duplicate_name);
    let _ = writeln!(out, "pub mod {module_name} {{");
    let contract = crate::canonical::interface_contract(schema, iface, imports);
    let _ = writeln!(
        out,
        "    /// SHA-256 of canonical interface wire contract v2.\n    pub const SERVICE_CONTRACT: &[u8] = &{contract:?};\n"
    );

    let newtypes = Newtypes::new(schema, imports);
    emit_interface_types(iface, imports, own_types, non_eq_types, &newtypes, out);
    // Every declared type can travel on the host event bus; its schema
    // identity lets a serialized boundary check it exactly.
    for (name, payload_schema) in
        crate::canonical::interface_payload_schemas(schema, iface, imports)
    {
        let _ = writeln!(
            out,
            "    impl ::bmux_plugin_sdk::EventPayload for {} {{\n        const SCHEMA: &'static str = {payload_schema:?};\n    }}\n",
            rust_type_name(&name)
        );
    }

    // Service trait contains queries + commands. Events are exposed
    // separately as a typed `EVENT_KIND` constant + payload type
    // alias below.
    emit_interface_service_descriptor(iface, out);
    emit_service_trait(iface, imports, own_types, out);
    emit_transport_client(iface, imports, own_types, out);

    // If this interface declares `events <type>`, emit a canonical
    // `PluginEventKind` constant plus a `EventPayload` type alias so
    // both producers and subscribers import from the same place.
    emit_event_bindings(plugin_id, iface, imports, own_types, SDK, out);
    // The caller appends the interface's author bindings and closes the module.
}

/// Never inspect secret values while formatting diagnostics.
fn emit_redacted_debug(name: &str, fields: &[Field], out: &mut String) {
    let _ = writeln!(out, "impl ::core::fmt::Debug for {name} {{");
    out.push_str("fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {\n");
    let _ = writeln!(out, "let mut debug = f.debug_struct({name:?});");
    for field in fields {
        let label = snake_case(&field.name);
        if field.secret {
            let _ = writeln!(out, "debug.field({label:?}, &\"[REDACTED]\");");
        } else {
            let member = rust_member(&field.name);
            let _ = writeln!(out, "debug.field({label:?}, &self.{member});");
        }
    }
    out.push_str("debug.finish()\n}\n}\n");
}

/// The derived `Debug` layout of a variant, with `@secret` case fields
/// printed as `[REDACTED]` and never bound.
fn emit_redacted_variant_debug(name: &str, cases: &[VariantCase], out: &mut String) {
    let _ = writeln!(out, "impl ::core::fmt::Debug for {name} {{");
    out.push_str("fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {\n");
    out.push_str("match self {\n");
    for case in cases {
        let case_name = rust_type_name(&case.name);
        if case.value.is_some() {
            // A value has no fields, so nothing in it is secret.
            let _ = writeln!(
                out,
                "Self::{case_name}(value) => f.debug_tuple({case_name:?}).field(value).finish(),"
            );
            continue;
        }
        if case.payload.is_empty() {
            let _ = writeln!(out, "Self::{case_name} => f.write_str({case_name:?}),");
            continue;
        }
        // Bind public fields to positional names, so no field name can
        // shadow the formatter.
        let bindings = case
            .payload
            .iter()
            .enumerate()
            .filter(|(_, field)| !field.secret)
            .map(|(index, field)| format!("{}: field_{index}", rust_member(&field.name)))
            .chain(std::iter::once("..".to_owned()))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "Self::{case_name} {{ {bindings} }} => {{");
        let _ = writeln!(out, "let mut debug = f.debug_struct({case_name:?});");
        for (index, field) in case.payload.iter().enumerate() {
            let label = snake_case(&field.name);
            if field.secret {
                let _ = writeln!(out, "debug.field({label:?}, &\"[REDACTED]\");");
            } else {
                let _ = writeln!(out, "debug.field({label:?}, field_{index});");
            }
        }
        out.push_str("debug.finish()\n}\n");
    }
    out.push_str("}\n}\n}\n");
}

/// What type rendering needs: imports, this schema's types and the
/// newtypes visible from the interface being emitted.
#[derive(Clone, Copy)]
struct TypeScope<'a> {
    imports: &'a ImportMap,
    own_types: &'a OwnTypeMap,
    newtypes: NewtypeScope<'a>,
}

fn emit_record(r: &RecordDef, types: TypeScope<'_>, non_eq: bool, out: &mut String) {
    let TypeScope {
        imports, own_types, ..
    } = types;
    let name = rust_type_name(&r.name);
    let secret = r.fields.iter().any(|field| field.secret);
    let debug = if secret { "" } else { "Debug, " };
    emit_docs(&r.docs, "    ", out);
    if non_eq {
        let _ = writeln!(
            out,
            "    #[derive({debug}Clone, PartialEq, ::serde::Serialize, ::serde::Deserialize)]"
        );
    } else {
        let _ = writeln!(
            out,
            "    #[derive({debug}Clone, PartialEq, Eq, ::serde::Serialize, ::serde::Deserialize)]"
        );
    }
    if r.strict {
        out.push_str("    #[serde(deny_unknown_fields)]\n");
    }
    let _ = writeln!(out, "    pub struct {name} {{");
    for f in &r.fields {
        let field_name = rust_member(&f.name);
        let ty = field_rust_type(f, imports, own_types);
        if omits_absent(f) {
            let _ = writeln!(out, "        {OMIT_ABSENT}");
        } else if let Some(attribute) = default_attribute(&[&r.name], f) {
            let _ = writeln!(out, "        {attribute}");
        } else if !r.strict && (type_has_default(&f.ty) || types.newtypes.inner(&f.ty).is_some()) {
            // Lenient records let a field whose Rust type carries a
            // sensible Default be absent, so additively-added fields
            // round-trip old payloads: a missing key parses as the type's
            // default instead of rejecting the whole record. Strict
            // records require every field without an explicit `@default`
            // (an absent `T?` is still `None`, see [`omits_absent`]). A
            // newtype decodes exactly as the primitive it wraps, absent
            // included.
            out.push_str("        #[serde(default)]\n");
        }
        if let Some(adapter) = serde_bytes_adapter(&f.ty) {
            let _ = writeln!(out, "        #[serde(with = \"{adapter}\")]");
        }
        if let Some(rename) = member_rename(&f.name) {
            let _ = writeln!(out, "        {rename}");
        }
        emit_docs(&f.docs, "        ", out);
        let _ = writeln!(out, "        pub {field_name}: {ty},");
    }
    out.push_str("    }\n\n");
    if secret {
        emit_redacted_debug(&name, &r.fields, out);
    }
    emit_default_functions(&[&r.name], &r.fields, types, "    ", out);
    if record_has_default(r) {
        let _ = writeln!(
            out,
            "    impl ::core::default::Default for {name} {{\n        fn default() -> Self {{\n            Self {{"
        );
        for f in &r.fields {
            let value = match &f.default {
                Some(FieldDefault::Value(_)) => {
                    format!("{}()", default_function_name(&[&r.name], &f.name))
                }
                _ => "::core::default::Default::default()".to_owned(),
            };
            let _ = writeln!(out, "                {}: {value},", rust_member(&f.name));
        }
        out.push_str("            }\n        }\n    }\n\n");
    }
}

/// A record has a generated `Default` exactly when it declares fields and
/// every one of them has an explicit `@default`.
#[must_use]
pub fn record_has_default(record: &RecordDef) -> bool {
    !record.fields.is_empty() && record.fields.iter().all(|field| field.default.is_some())
}

/// The private function a `@default(literal)` field decodes through.
fn default_function_name(owner: &[&str], field: &str) -> String {
    let mut name = String::from("__bpdl_default");
    for part in owner {
        name.push('_');
        name.push_str(&snake_case(part));
    }
    name.push('_');
    name.push_str(&snake_case(field));
    name
}

/// The serde attributes of an optional field that [`omits_absent`]: `None`
/// is left off the wire, and an absent field (or `null`) decodes as `None`.
pub(crate) const OMIT_ABSENT: &str =
    "#[serde(default, skip_serializing_if = \"::core::option::Option::is_none\")]";

/// Whether a field is optional (`T?`) and so written only when set: every
/// optional record field, variant case field, operation parameter and
/// extension point data field, except one whose `@default(literal)` would
/// turn an omitted `None` back into `Some(literal)` (that one keeps writing
/// `null`).
#[must_use]
pub fn omits_absent(field: &Field) -> bool {
    matches!(field.ty, TypeRef::Option(_)) && !matches!(field.default, Some(FieldDefault::Value(_)))
}

/// `#[serde(default ..)]` for a field that declares `@default`.
fn default_attribute(owner: &[&str], field: &Field) -> Option<String> {
    match field.default.as_ref()? {
        FieldDefault::Type => Some("#[serde(default)]".to_owned()),
        FieldDefault::Value(_) => Some(format!(
            "#[serde(default = \"{}\")]",
            default_function_name(owner, &field.name)
        )),
    }
}

/// One private function per `@default(literal)` field, returning the value.
fn emit_default_functions(
    owner: &[&str],
    fields: &[Field],
    types: TypeScope<'_>,
    indent: &str,
    out: &mut String,
) {
    let TypeScope {
        imports, own_types, ..
    } = types;
    for field in fields {
        if let Some(FieldDefault::Value(value)) = &field.default {
            let _ = writeln!(
                out,
                "{indent}#[doc(hidden)]\n{indent}fn {}() -> {} {{\n{indent}    {}\n{indent}}}\n",
                default_function_name(owner, &field.name),
                field_rust_type(field, imports, own_types),
                field_literal_expression(value, field, types)
            );
        }
    }
}

/// The Rust type of a record or variant case field: its type, behind a
/// `Box` when `@boxed` (an optional field as `Option<Box<T>>`, so `None`
/// allocates nothing). serde reads and writes a `Box` as its contents, so
/// the wire form is the unboxed one.
fn field_rust_type(field: &Field, imports: &ImportMap, own_types: &OwnTypeMap) -> String {
    match (&field.ty, field.boxed) {
        (_, false) => rust_type(&field.ty, imports, own_types),
        (TypeRef::Option(inner), true) => {
            format!(
                "Option<::std::boxed::Box<{}>>",
                rust_type(inner, imports, own_types)
            )
        }
        (ty, true) => format!("::std::boxed::Box<{}>", rust_type(ty, imports, own_types)),
    }
}

/// A Rust expression of [`field_rust_type`] for a validated default literal.
fn field_literal_expression(value: &Literal, field: &Field, types: TypeScope<'_>) -> String {
    match (&field.ty, field.boxed) {
        (ty, false) => literal_expression(value, ty, types),
        (TypeRef::Option(inner), true) => format!(
            "::core::option::Option::Some(::std::boxed::Box::new({}))",
            literal_expression(value, inner, types)
        ),
        (ty, true) => format!(
            "::std::boxed::Box::new({})",
            literal_expression(value, ty, types)
        ),
    }
}

/// A Rust expression of type `ty` for a validated default literal.
fn literal_expression(value: &Literal, ty: &TypeRef, types: TypeScope<'_>) -> String {
    let TypeScope {
        imports, own_types, ..
    } = types;
    if let Some(inner) = types.newtypes.inner(ty) {
        return format!(
            "{}({})",
            rust_type(ty, imports, own_types),
            literal_expression(value, &TypeRef::Primitive(inner), types)
        );
    }
    match (value, ty) {
        (_, TypeRef::Option(inner)) => {
            format!(
                "::core::option::Option::Some({})",
                literal_expression(value, inner, types)
            )
        }
        (Literal::String(text), TypeRef::Primitive(Primitive::Char)) => {
            format!("{:?}", text.chars().next().unwrap_or_default())
        }
        (Literal::String(text), _) => format!("::std::string::String::from({text:?})"),
        (Literal::Int(number), TypeRef::Primitive(Primitive::F32 | Primitive::F64)) => {
            format!("{number}.0")
        }
        (Literal::Int(number), TypeRef::Primitive(Primitive::U128)) => {
            format!("::bmux_plugin_sdk::U128::new({number})")
        }
        (Literal::Int(number), _) => number.to_string(),
        (Literal::Bool(flag), _) => flag.to_string(),
        (Literal::Case(case), _) => {
            format!(
                "{}::{}",
                rust_type(ty, imports, own_types),
                rust_type_name(case)
            )
        }
        (Literal::List(items), TypeRef::List(inner)) => format!(
            "::std::vec![{}]",
            items
                .iter()
                .map(|item| literal_expression(item, inner, types))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        (Literal::List(_), _) => "::core::default::Default::default()".to_owned(),
    }
}

/// Best-effort check: does the type we'd emit for `ty` derive
/// [`Default`]? Used by [`emit_record`] to decide whether to add
/// `#[serde(default)]`. Types that definitely have a `Default`:
/// primitives, `Vec`, `Option`, `BTreeMap`. User-defined
/// record/variant references don't necessarily derive `Default`, so we
/// conservatively skip them.
fn type_has_default(ty: &crate::ast::TypeRef) -> bool {
    use crate::ast::TypeRef;
    match ty {
        TypeRef::Primitive(_) | TypeRef::List(_) | TypeRef::Map(_, _) | TypeRef::Option(_) => true,
        TypeRef::Named(_)
        | TypeRef::Qualified { .. }
        | TypeRef::Result(_, _)
        | TypeRef::Unit
        | TypeRef::Tuple(_)
        | TypeRef::Stream(_)
        | TypeRef::Future(_)
        | TypeRef::Own(_)
        | TypeRef::Borrow(_) => false,
    }
}

/// Emit a `flags` type as a transparent `u64` bit set: flag `i` is bit `i`
/// in declaration order, so the wire form is one integer.
fn emit_flags(flags: &crate::ast::FlagsDef, out: &mut String) {
    let name = rust_type_name(&flags.name);
    emit_docs(&flags.docs, "    ", out);
    out.push_str("    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, ::serde::Serialize, ::serde::Deserialize)]
");
    out.push_str(
        "    #[serde(transparent)]
",
    );
    let _ = writeln!(
        out,
        "    pub struct {name}(u64);
"
    );
    let _ = writeln!(out, "    impl {name} {{");
    for (bit, flag) in flags.flags.iter().enumerate() {
        emit_docs(&flag.docs, "        ", out);
        let _ = writeln!(
            out,
            "        pub const {}: Self = Self(1 << {bit});",
            snake_case(&flag.name).to_uppercase()
        );
    }
    let all = flags
        .flags
        .iter()
        .map(|flag| format!("Self::{}.0", snake_case(&flag.name).to_uppercase()))
        .collect::<Vec<_>>()
        .join(" | ");
    out.push_str(
        "        /// No flags set.
        #[must_use] pub const fn empty() -> Self { Self(0) }
",
    );
    let _ = writeln!(
        out,
        "        /// Every declared flag.
        #[must_use] pub const fn all() -> Self {{ Self({all}) }}"
    );
    out.push_str(
        "        /// Raw bits; undeclared bits are never set by these constructors.
        #[must_use] pub const fn bits(self) -> u64 { self.0 }
",
    );
    out.push_str("        /// Keep only declared flags from raw bits.
        #[must_use] pub const fn from_bits_truncate(bits: u64) -> Self { Self(bits & Self::all().0) }
");
    out.push_str(
        "        /// Whether every flag in `other` is set.
        #[must_use] pub const fn contains(self, other: Self) -> bool { self.0 & other.0 == other.0 }
",
    );
    out.push_str(
        "        /// Flags set in either value.
        #[must_use] pub const fn union(self, other: Self) -> Self { Self(self.0 | other.0) }
",
    );
    out.push_str(
        "    }

",
    );
}

/// Emit a `newtype` as a `#[serde(transparent)]` tuple struct: its wire
/// form is exactly its inner type's. It derives what the inner type
/// supports (`Copy` for scalars; `Eq`, `Ord` and `Hash` unless it is a
/// float; no `Ord`/`Hash` for `json`), converts to and from the inner type,
/// and displays as it.
fn emit_newtype(newtype: &crate::ast::NewtypeDef, types: TypeScope<'_>, out: &mut String) {
    let name = rust_type_name(&newtype.name);
    let inner = rust_type(&newtype.inner, types.imports, types.own_types);
    let TypeRef::Primitive(primitive) = newtype.inner else {
        // Validation admits primitives only.
        let _ = writeln!(
            out,
            "    ::core::compile_error!(\"BPDL newtype `{}` must wrap a primitive\");",
            newtype.name
        );
        return;
    };
    let copy = !matches!(
        primitive,
        Primitive::String | Primitive::Json | Primitive::Bytes
    );
    let float = matches!(primitive, Primitive::F32 | Primitive::F64);
    let mut derives = vec!["Debug", "Clone"];
    if copy {
        derives.push("Copy");
    }
    derives.extend(["Default", "PartialEq"]);
    if !float {
        derives.push("Eq");
    }
    if primitive != Primitive::Json {
        derives.push("PartialOrd");
        if !float {
            derives.extend(["Ord", "Hash"]);
        }
    }
    derives.extend(["::serde::Serialize", "::serde::Deserialize"]);
    emit_docs(&newtype.docs, "    ", out);
    let _ = writeln!(
        out,
        "    #[derive({})]\n    #[serde(transparent)]\n    pub struct {name}(pub {inner});\n",
        derives.join(", ")
    );
    let _ = writeln!(out, "    impl {name} {{");
    if primitive == Primitive::String {
        out.push_str(
            "        /// Wrap a value.\n        #[must_use]\n        pub fn new(value: impl ::core::convert::Into<String>) -> Self { Self(value.into()) }\n",
        );
    } else {
        let _ = writeln!(
            out,
            "        /// Wrap a value.\n        #[must_use]\n        pub const fn new(value: {inner}) -> Self {{ Self(value) }}"
        );
    }
    if copy {
        let _ = writeln!(
            out,
            "        /// The wrapped value.\n        #[must_use]\n        pub const fn get(self) -> {inner} {{ self.0 }}"
        );
    } else {
        let _ = writeln!(
            out,
            "        /// The wrapped value.\n        #[must_use]\n        pub const fn get(&self) -> &{inner} {{ &self.0 }}"
        );
        let _ = writeln!(
            out,
            "        /// Unwrap the value.\n        #[must_use]\n        pub fn into_inner(self) -> {inner} {{ self.0 }}"
        );
    }
    if primitive == Primitive::String {
        out.push_str(
            "        /// The wrapped string.\n        #[must_use]\n        pub fn as_str(&self) -> &str { &self.0 }\n",
        );
    }
    out.push_str("    }\n\n");
    let _ = writeln!(
        out,
        "    impl ::core::convert::From<{inner}> for {name} {{\n        fn from(value: {inner}) -> Self {{ Self(value) }}\n    }}\n"
    );
    let _ = writeln!(
        out,
        "    impl ::core::convert::From<{name}> for {inner} {{\n        fn from(value: {name}) -> Self {{ value.0 }}\n    }}\n"
    );
    if primitive == Primitive::String {
        let _ = writeln!(
            out,
            "    impl ::core::convert::From<&str> for {name} {{\n        fn from(value: &str) -> Self {{ Self(::std::string::String::from(value)) }}\n    }}\n"
        );
        let _ = writeln!(
            out,
            "    impl ::core::convert::AsRef<str> for {name} {{\n        fn as_ref(&self) -> &str {{ &self.0 }}\n    }}\n"
        );
        // `Eq`, `Ord` and `Hash` agree with `str`'s, so maps keyed by the
        // newtype can be read with a `&str`.
        let _ = writeln!(
            out,
            "    impl ::core::borrow::Borrow<str> for {name} {{\n        fn borrow(&self) -> &str {{ &self.0 }}\n    }}\n"
        );
    }
    if primitive != Primitive::Bytes {
        let _ = writeln!(
            out,
            "    impl ::core::fmt::Display for {name} {{\n        fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {{ ::core::fmt::Display::fmt(&self.0, f) }}\n    }}\n"
        );
    }
}

/// Emit `///` documentation lines at `indent`.
fn emit_docs(docs: &[String], indent: &str, out: &mut String) {
    for line in docs {
        if line.is_empty() {
            let _ = writeln!(out, "{indent}///");
        } else {
            let _ = writeln!(out, "{indent}/// {line}");
        }
    }
}

fn emit_variant(v: &VariantDef, types: TypeScope<'_>, non_eq: bool, out: &mut String) {
    let TypeScope {
        imports, own_types, ..
    } = types;
    let name = rust_type_name(&v.name);
    let secret = v
        .cases
        .iter()
        .any(|case| case.payload.iter().any(|field| field.secret));
    let debug = if secret { "" } else { "Debug, " };
    emit_docs(&v.docs, "    ", out);
    if non_eq {
        let _ = writeln!(
            out,
            "    #[derive({debug}Clone, PartialEq, ::serde::Serialize, ::serde::Deserialize)]"
        );
    } else {
        let _ = writeln!(
            out,
            "    #[derive({debug}Clone, PartialEq, Eq, ::serde::Serialize, ::serde::Deserialize)]"
        );
    }
    // External tagging unless the variant declares `@tag`. Internal and
    // adjacent tagging decode through serde's buffered `deserialize_any`,
    // which typed-stable `bmux_codec` frames support (they describe their
    // own values); validation keeps internally tagged payloads to types
    // that buffer faithfully.
    match &v.tagging {
        None => {}
        Some(VariantTagging::Internal { tag }) => {
            let _ = writeln!(out, "    #[serde(tag = {tag:?})]");
        }
        Some(VariantTagging::Adjacent { tag, content }) => {
            let _ = writeln!(out, "    #[serde(tag = {tag:?}, content = {content:?})]");
        }
    }
    if v.strict {
        out.push_str("    #[serde(deny_unknown_fields)]\n");
    }
    out.push_str("    #[serde(rename_all = \"snake_case\")]\n");
    let _ = writeln!(out, "    pub enum {name} {{");
    for c in &v.cases {
        emit_variant_case(&v.name, c, imports, own_types, out);
    }
    out.push_str("    }\n\n");
    if secret {
        emit_redacted_variant_debug(&name, &v.cases, out);
    }
    for c in &v.cases {
        emit_default_functions(&[&v.name, &c.name], &c.payload, types, "    ", out);
    }

    if let Some(default_case) = v.cases.iter().find(|c| c.is_default) {
        let case_name = rust_type_name(&default_case.name);
        let _ = writeln!(
            out,
            "    impl Default for {name} {{\n        fn default() -> Self {{ Self::{case_name} }}\n    }}\n",
        );
    }
}

fn emit_variant_case(
    variant: &str,
    case: &VariantCase,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    out: &mut String,
) {
    let case_name = rust_type_name(&case.name);
    emit_docs(&case.docs, "        ", out);
    if let Some(rename) = case_rename(&case.name) {
        let _ = writeln!(out, "        {rename}");
    }
    if let Some(value) = &case.value {
        // A newtype variant: serde writes the value where a struct case
        // writes its fields, in every tagging.
        let adapter = serde_bytes_adapter(value)
            .map_or_default(|adapter| format!("#[serde(with = \"{adapter}\")] "));
        let _ = writeln!(
            out,
            "        {case_name}({adapter}{}),",
            rust_type(value, imports, own_types)
        );
    } else if case.payload.is_empty() {
        let _ = writeln!(out, "        {case_name},");
    } else {
        let _ = writeln!(out, "        {case_name} {{");
        for f in &case.payload {
            let field_name = rust_member(&f.name);
            let ty = field_rust_type(f, imports, own_types);
            if omits_absent(f) {
                let _ = writeln!(out, "            {OMIT_ABSENT}");
            } else if let Some(attribute) = default_attribute(&[variant, &case.name], f) {
                let _ = writeln!(out, "            {attribute}");
            }
            if let Some(adapter) = serde_bytes_adapter(&f.ty) {
                let _ = writeln!(out, "            #[serde(with = \"{adapter}\")]");
            }
            if let Some(rename) = member_rename(&f.name) {
                let _ = writeln!(out, "            {rename}");
            }
            let _ = writeln!(out, "            {field_name}: {ty},");
        }
        out.push_str("        },\n");
    }
}

fn emit_enum(e: &EnumDef, out: &mut String) {
    let name = rust_type_name(&e.name);
    emit_docs(&e.docs, "    ", out);
    out.push_str("    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ::serde::Serialize, ::serde::Deserialize)]\n");
    out.push_str("    #[serde(rename_all = \"snake_case\")]\n");
    let _ = writeln!(out, "    pub enum {name} {{");
    for c in &e.cases {
        if let Some(rename) = case_rename(&c.name) {
            let _ = writeln!(out, "        {rename}");
        }
        let _ = writeln!(out, "        {},", rust_type_name(&c.name));
    }
    out.push_str("    }\n\n");

    if let Some(default_case) = e.cases.iter().find(|c| c.is_default) {
        let case_name = rust_type_name(&default_case.name);
        let _ = writeln!(
            out,
            "    impl Default for {name} {{\n        fn default() -> Self {{ Self::{case_name} }}\n    }}\n",
        );
    }
}

fn emit_schema_service_declarations(schema: &Schema, imports: &ImportMap, out: &mut String) {
    let module_counts = interface_module_counts(schema);
    let modules = schema
        .interfaces
        .iter()
        .filter(|iface| iface.capability.is_some() && interface_service_kind(iface).is_some())
        .map(|iface| {
            interface_module_name(
                iface,
                module_counts.get(iface.name.as_str()).copied().unwrap_or(0) > 1,
            )
        })
        .collect::<Vec<_>>();

    out.push_str("/// Type-level BPDL contract for this plugin API crate.\n");
    out.push_str("pub struct Contract;\n\n");
    out.push_str("impl Contract {\n");
    out.push_str(
        "    /// Exact modeled service evidence for static and negotiated native declarations.\n",
    );
    out.push_str("    #[must_use]\n");
    out.push_str("    pub const fn service_contract_descriptors() -> &'static [::bmux_plugin_sdk::typed_dispatch::ModeledServiceContractDescriptor] {\n");
    out.push_str("        &[\n");
    for iface in &schema.interfaces {
        // Unresolved imported wire types have no compatibility evidence. Keep
        // their legacy routing declarations, but never advertise negotiation.
        if crate::canonical::interface_contract(schema, iface, imports).is_empty() {
            continue;
        }
        let Some(capability_name) = iface.capability.as_deref() else {
            continue;
        };
        let Some(kind) = interface_service_kind(iface) else {
            continue;
        };
        let Some(capability) = schema
            .capabilities
            .iter()
            .find(|capability| capability.name == capability_name)
        else {
            continue;
        };
        let module = interface_module_name(
            iface,
            module_counts.get(iface.name.as_str()).copied().unwrap_or(0) > 1,
        );
        let interface = iface.interface_version.map_or_else(
            || iface.name.clone(),
            |version| format!("{}/v{version}", iface.name),
        );
        let _ = writeln!(
            out,
            "            ::bmux_plugin_sdk::typed_dispatch::ModeledServiceContractDescriptor {{ capability: {:?}, kind: ::bmux_plugin_sdk::ServiceKind::{kind}, interface_id: {interface:?}, contract: {module}::SERVICE_CONTRACT }},",
            capability.id
        );
    }
    out.push_str("        ]\n    }\n}\n\n");
    out.push_str("impl ::bmux_plugin_sdk::PluginContract for Contract {\n");
    out.push_str("    fn service_contract_descriptors() -> &'static [::bmux_plugin_sdk::typed_dispatch::ModeledServiceContractDescriptor] { Self::service_contract_descriptors() }\n");
    // A schema without services never reads the id; name it unused so the
    // generated impl compiles without warnings.
    let interface_id = if modules.is_empty() {
        "_interface_id"
    } else {
        "interface_id"
    };
    let _ = writeln!(
        out,
        "    fn service_contract_for({interface_id}: &str) -> Option<&'static [u8]> {{"
    );
    for module in &modules {
        let _ = writeln!(
            out,
            "        if interface_id == {module}::INTERFACE_ID.as_str() && !{module}::SERVICE_CONTRACT.is_empty() {{ return Some({module}::SERVICE_CONTRACT); }}"
        );
    }
    out.push_str("        None\n    }\n");
    out.push_str("    fn service_declarations() -> ::bmux_plugin_sdk::Result<Vec<::bmux_plugin_sdk::PluginService>> {\n");
    out.push_str("        service_declarations()\n");
    out.push_str("    }\n");
    out.push_str("}\n\n");

    out.push_str("/// Service declarations generated from this BPDL schema.\n");
    out.push_str("///\n");
    out.push_str("/// Every service interface this schema models. Plugin manifests route only\n");
    out.push_str("/// the subset a package world provides; see `bmux_plugin_schema::manifest`.\n");
    out.push_str("///\n");
    out.push_str("/// # Errors\n");
    out.push_str("///\n");
    out.push_str(
        "/// Returns if any generated capability id cannot be represented as a host scope.\n",
    );
    out.push_str("pub fn service_declarations() -> ::bmux_plugin_sdk::Result<Vec<::bmux_plugin_sdk::PluginService>> {\n");
    out.push_str("    Ok(vec![\n");
    for module in modules {
        let _ = writeln!(out, "        {module}::service_declaration()?,");
    }
    out.push_str("    ])\n");
    out.push_str("}\n\n");
}

fn emit_interface_service_descriptor(iface: &Interface, out: &mut String) {
    let capability = match (iface.capability.as_deref(), iface.provider_scoped) {
        (Some(capability), _) => Some(capability),
        (None, true) => None,
        (None, false) => return,
    };
    let Some(kind) = interface_service_kind(iface) else {
        return;
    };
    let reentrant = iface
        .items
        .iter()
        .filter_map(|item| match item {
            InterfaceItem::Query(op) if op.reentrant => Some(format!("{:?}", op.name)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(", ");
    out.push_str(
        "    /// Query operations this interface declares `@reentrant` in BPDL.\n    ///\n    /// The host may admit these while another callback entry of the same\n    /// provider instance is active on the call chain; every other operation\n    /// keeps the default same-instance re-entry rejection.\n",
    );
    let _ = writeln!(
        out,
        "    pub const REENTRANT_OPERATIONS: &[&str] = &[{reentrant}];\n"
    );
    let access = iface.access.map_or_else(
        || "::core::option::Option::None".to_string(),
        |access| {
            format!(
                "::core::option::Option::Some(::bmux_plugin_sdk::RouteAccess::{})",
                access.rust_variant()
            )
        },
    );
    let operation_access = iface
        .items
        .iter()
        .filter_map(|item| match item {
            InterfaceItem::Query(op) | InterfaceItem::Command(op) => op.access.map(|access| {
                format!(
                    "({:?}, ::bmux_plugin_sdk::RouteAccess::{})",
                    op.name,
                    access.rust_variant()
                )
            }),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(", ");
    out.push_str(
        "    /// BPDL `@access` class of this interface; `None` when undeclared, which\n    /// admitted (remote) streams can never reach.\n",
    );
    let _ = writeln!(
        out,
        "    pub const ACCESS: ::core::option::Option<::bmux_plugin_sdk::RouteAccess> = {access};\n"
    );
    out.push_str("    /// Per-operation BPDL `@access` overrides of [`ACCESS`].\n");
    let _ = writeln!(
        out,
        "    pub const OPERATION_ACCESS: &[(&str, ::bmux_plugin_sdk::RouteAccess)] = &[{operation_access}];\n"
    );
    let Some(capability) = capability else {
        // `@provider-scoped`: each providing world names the capability.
        let _ = writeln!(
            out,
            "    /// BPDL-generated service descriptor of this `@provider-scoped` interface\n    /// for the provider guarded by `capability` (its world names it).\n    #[must_use]\n    pub const fn service_descriptor(capability: ::bmux_plugin_sdk::CapabilityId) -> ::bmux_plugin_sdk::ServiceInterfaceDescriptor {{\n        ::bmux_plugin_sdk::ServiceInterfaceDescriptor {{\n            capability,\n            kind: ::bmux_plugin_sdk::ServiceKind::{kind},\n            interface_id: INTERFACE_ID,\n            contract: SERVICE_CONTRACT,\n            reentrant_operations: REENTRANT_OPERATIONS,\n            access: ACCESS,\n            operation_access: OPERATION_ACCESS,\n        }}\n    }}\n"
        );
        return;
    };
    let _ = writeln!(
        out,
        "    /// BPDL-generated service descriptor for this interface.\n    pub const SERVICE_DESCRIPTOR: ::bmux_plugin_sdk::ServiceInterfaceDescriptor = ::bmux_plugin_sdk::ServiceInterfaceDescriptor {{\n        capability: super::capabilities::{capability},\n        kind: ::bmux_plugin_sdk::ServiceKind::{kind},\n        interface_id: INTERFACE_ID,\n        contract: SERVICE_CONTRACT,\n        reentrant_operations: REENTRANT_OPERATIONS,\n        access: ACCESS,\n        operation_access: OPERATION_ACCESS,\n    }};\n"
    );
    out.push_str(
        "    /// Convert this BPDL interface descriptor into a plugin service declaration.\n",
    );
    out.push_str("    ///\n");
    out.push_str("    /// # Errors\n");
    out.push_str("    ///\n");
    out.push_str(
        "    /// Returns if the generated capability id cannot be represented as a host scope.\n",
    );
    out.push_str("    pub fn service_declaration() -> ::bmux_plugin_sdk::Result<::bmux_plugin_sdk::PluginService> {\n");
    out.push_str("        SERVICE_DESCRIPTOR.to_plugin_service()\n");
    out.push_str("    }\n\n");
}

fn interface_service_kind(iface: &Interface) -> Option<&'static str> {
    let mut kind = None;
    for item in &iface.items {
        match item {
            InterfaceItem::Query(_) => kind = Some("Query"),
            InterfaceItem::Command(_) => kind = Some("Command"),
            InterfaceItem::Events(_) => kind = Some("Event"),
            InterfaceItem::Record(_)
            | InterfaceItem::Variant(_)
            | InterfaceItem::Enum(_)
            | InterfaceItem::Flags(_)
            | InterfaceItem::Newtype(_)
            | InterfaceItem::Resource(_) => {}
        }
    }
    kind
}

fn emit_service_trait(
    iface: &Interface,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    out: &mut String,
) {
    let trait_name = format!("{}Service", pascal_case(&iface.name));
    emit_interface_id(iface, SDK, out);
    emit_operation_constants(iface, SDK, out);
    out.push_str("    /// Service trait for this interface.\n");
    out.push_str("    ///\n");
    out.push_str("    /// Consumers call through a `&dyn` reference; providers `impl`\n");
    out.push_str("    /// this trait on their plugin type. Returned futures are\n");
    out.push_str("    /// `Pin<Box<dyn Future + Send>>` to keep the trait object-safe.\n");
    let _ = writeln!(out, "    pub trait {trait_name}: Send + Sync {{");
    for item in &iface.items {
        if let InterfaceItem::Query(op) | InterfaceItem::Command(op) = item {
            emit_operation_signature(op, imports, own_types, out);
        }
    }
    out.push_str("    }\n\n");

    emit_service_client(iface, imports, own_types, out, &trait_name);
    emit_provider_adapter(iface, imports, own_types, out, &trait_name);
}

/// Emit one checked byte adapter over the existing typed service object. No
/// provider-specific transport implementation or duplicate operation model.
fn emit_provider_adapter(
    iface: &Interface,
    _imports: &ImportMap,
    _own_types: &OwnTypeMap,
    out: &mut String,
    trait_name: &str,
) {
    if iface.capability.is_none() || interface_service_kind(iface).is_none() {
        return;
    }
    let adapter = format!("{}ProviderAdapter", pascal_case(&iface.name));
    let _ = writeln!(
        out,
        "    pub struct {adapter} {{ inner: ::std::sync::Arc<dyn {trait_name} + Send + Sync> }}"
    );
    let _ = writeln!(out, "    impl {adapter} {{");
    let _ = writeln!(
        out,
        "        #[must_use] pub fn new(inner: ::std::sync::Arc<dyn {trait_name} + Send + Sync>) -> Self {{ Self {{ inner }} }}"
    );
    out.push_str("    }\n");
    let _ = writeln!(
        out,
        "    impl ::bmux_plugin_sdk::typed_dispatch::PortableServiceProvider for {adapter} {{"
    );
    out.push_str("        fn descriptor(&self) -> ::bmux_plugin_sdk::ServiceInterfaceDescriptor { SERVICE_DESCRIPTOR }\n");
    let streaming = iface
        .items
        .iter()
        .filter_map(|item| match item {
            InterfaceItem::Command(op) | InterfaceItem::Query(op) if op.emits.is_some() => {
                Some(format!("\"{}\"", op.name))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    if !streaming.is_empty() {
        let _ = writeln!(
            out,
            "        fn supports_streaming(&self, operation: &str) -> bool {{ matches!(operation, {}) }}",
            streaming.join(" | ")
        );
    }
    out.push_str("        fn dispatch_checked<'a>(&'a self, operation: &'a str, payload: &'a [u8], stream: Option<::bmux_plugin_sdk::typed_dispatch::ServiceStreamContext>) -> ::std::pin::Pin<Box<dyn ::std::future::Future<Output = ::bmux_plugin_sdk::Result<Vec<u8>>> + Send + 'a>> {\n");
    out.push_str("            Box::pin(async move {\n");
    out.push_str("                let payload = ::bmux_plugin_sdk::service_contract::decode_for(INTERFACE_ID.as_str(), SERVICE_CONTRACT, payload)?;\n");
    out.push_str("                match operation {\n");
    for item in &iface.items {
        let (InterfaceItem::Query(op) | InterfaceItem::Command(op)) = item else {
            continue;
        };
        let name = rust_member(&op.name);
        let request_ty = transport_request_type(op);
        let request_ty = if op.params.is_empty() {
            request_ty
        } else {
            format!("client::{request_ty}")
        };
        let _ = writeln!(out, "                    \"{}\" => {{", op.name);
        if op.emits.is_some() {
            out.push_str("                        let stream = stream.ok_or_else(|| ::bmux_plugin_sdk::PluginError::ServiceProtocol { details: \"streaming operation requires an event sink\".to_string() })?;\n");
            out.push_str("                        let (stream, completion) = stream.scoped();\n");
            out.push_str("                        if stream.cancellation.is_cancelled() { return Err(::bmux_plugin_sdk::PluginError::ServiceProtocol { details: \"service stream cancelled\".to_string() }); }\n");
        } else {
            out.push_str("                        if stream.is_some() { return Err(::bmux_plugin_sdk::PluginError::ServiceProtocol { details: \"unary operation does not accept streaming\".to_string() }); }\n");
        }
        let binding = if op.params.is_empty() {
            "_request"
        } else {
            "request"
        };
        let _ = writeln!(
            out,
            "                        let {binding}: {request_ty} = ::bmux_plugin_sdk::decode_service_message(payload)?;"
        );
        let mut args = op
            .params
            .iter()
            .map(|p| format!("request.{}", rust_member(&p.name)))
            .collect::<Vec<_>>();
        if op.emits.is_some() {
            args.push("stream.typed_sink()".to_string());
            args.push("stream.cancellation.clone()".to_string());
        }
        let _ = writeln!(
            out,
            "                        let response = self.inner.{name}({}).await;",
            args.join(", ")
        );
        if op.emits.is_some() {
            out.push_str("                        completion.finish()?;\n");
            out.push_str("                        if stream.cancellation.is_cancelled() { return Err(::bmux_plugin_sdk::PluginError::ServiceProtocol { details: \"service stream cancelled\".to_string() }); }\n");
        }
        out.push_str("                        Ok(::bmux_plugin_sdk::service_contract::encode_response(&::bmux_plugin_sdk::encode_service_message(&response)?))\n");
        out.push_str("                    }\n");
    }
    out.push_str("                    _ => Err(::bmux_plugin_sdk::PluginError::ServiceProtocol { details: format!(\"unknown service operation: {operation}\") }),\n");
    out.push_str("                }\n            })\n        }\n    }\n\n");
}

/// Emit `INTERFACE_ID`, the canonical identifier used to look up a typed
/// service via the plugin host registry, naming its type through `ids`.
/// `@interface-version(N)` appends `/vN` to the source name. A unique
/// interface keeps the unsuffixed Rust module; duplicate explicitly versioned
/// service families emit `_vN` modules.
fn emit_interface_id(iface: &Interface, ids: &str, out: &mut String) {
    let interface_id = iface.interface_version.map_or_else(
        || iface.name.clone(),
        |version| format!("{}/v{version}", iface.name),
    );
    let _ = writeln!(
        out,
        "    /// Canonical identifier for this interface; used to look up a provider via\n    /// the plugin host registry.\n    pub const INTERFACE_ID: {ids}::InterfaceId = {ids}::InterfaceId::from_static(\"{interface_id}\");\n    /// [`INTERFACE_ID`] as a `&'static str`, for call sites that need a\n    /// borrow outliving the expression (`INTERFACE_ID.as_str()` borrows a\n    /// temporary).\n    pub const INTERFACE_ID_STR: &str = \"{interface_id}\";\n",
    );
}

fn emit_operation_constants(iface: &Interface, ids: &str, out: &mut String) {
    for item in &iface.items {
        if let InterfaceItem::Query(op) | InterfaceItem::Command(op) = item {
            let const_name = operation_const_name(&op.name);
            let _ = writeln!(
                out,
                "    /// Canonical operation identifier for `{}`.\n    pub const {}: {ids}::OperationId = {ids}::OperationId::from_static(\"{}\");\n",
                op.name, const_name, op.name,
            );
        }
    }
}

/// Emit event-stream bindings for an interface that declares
/// `events <type>`. Generates:
///
/// - `pub const EVENT_KIND: PluginEventKind` — the namespaced kind
///   (`<plugin.id>/<interface-name>`) used when publishing and
///   subscribing.
/// - `pub type EventPayload = <type>` — a convenient alias for the
///   event payload type so both producer and subscriber can refer to
///   it without re-stating the BPDL type name.
///
/// Interfaces without an `events` declaration emit nothing here.
fn emit_event_bindings(
    plugin_id: &str,
    iface: &Interface,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    ids: &str,
    out: &mut String,
) {
    let Some(decl) = iface.items.iter().find_map(|item| match item {
        InterfaceItem::Events(decl) => Some(decl),
        _ => None,
    }) else {
        return;
    };
    let kind_literal = format!("{plugin_id}/{}", iface.name);
    let ty = rust_type(&decl.ty, imports, own_types);
    match decl.delivery {
        DeliveryMode::Broadcast => {
            let _ = writeln!(
                out,
                "    /// Canonical `PluginEventKind` for this\n    /// interface's event stream. Publishers and subscribers both\n    /// reference this constant; the underlying wire value is\n    /// `\"{kind_literal}\"`.\n    pub const EVENT_KIND: {ids}::PluginEventKind = {ids}::PluginEventKind::from_static(\"{kind_literal}\");\n"
            );
            let _ = writeln!(
                out,
                "    /// Payload type published on this interface's event stream.\n    pub type EventPayload = {ty};\n"
            );
        }
        DeliveryMode::State => {
            let _ = writeln!(
                out,
                "    /// Canonical `PluginEventKind` for this\n    /// interface's state channel. Publishers call\n    /// `EventBus::publish_state`; subscribers call\n    /// `EventBus::subscribe_state` and receive the current value\n    /// synchronously followed by a live-update receiver. The\n    /// underlying wire value is `\"{kind_literal}\"`.\n    pub const STATE_KIND: {ids}::PluginEventKind = {ids}::PluginEventKind::from_static(\"{kind_literal}\");\n"
            );
            let _ = writeln!(
                out,
                "    /// Payload type published on this interface's state channel.\n    pub type StatePayload = {ty};\n"
            );
        }
    }
}

fn emit_service_client(
    iface: &Interface,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    out: &mut String,
    trait_name: &str,
) {
    let client_name = format!("{}Client", pascal_case(&iface.name));
    out.push_str("    /// Typed client for this interface.\n");
    out.push_str("    ///\n");
    out.push_str("    /// Holds an `Arc<dyn ...Service + Send + Sync>` and forwards every\n");
    out.push_str("    /// method to the underlying provider. Construct via\n");
    out.push_str("    /// [`Client::from_handle`] against a resolved typed service handle.\n");
    out.push_str("    #[derive(Clone)]\n");
    let _ = writeln!(out, "    pub struct {client_name} {{");
    let _ = writeln!(
        out,
        "        inner: ::std::sync::Arc<dyn {trait_name} + Send + Sync>,",
    );
    out.push_str("    }\n\n");

    if iface.capability.is_some() && interface_service_kind(iface).is_some() {
        let _ = writeln!(
            out,
            "    /// Register a provider for this interface using the BPDL-generated service descriptor.\n    ///\n    /// # Errors\n    ///\n    /// Returns if the generated capability id cannot be represented as a host scope.\n    pub fn register_provider(registry: &mut ::bmux_plugin_sdk::TypedServiceRegistry, provider: ::std::sync::Arc<dyn {trait_name} + Send + Sync>) -> ::bmux_plugin_sdk::Result<()> {{\n        registry.insert_typed_provider(SERVICE_DESCRIPTOR, provider.clone(), ::std::sync::Arc::new({}ProviderAdapter::new(provider)))\n    }}\n",
            pascal_case(&iface.name)
        );
    }

    let _ = writeln!(out, "    impl {client_name} {{");
    out.push_str("        /// Construct directly from a concrete `Arc` to a provider.\n");
    out.push_str("        #[must_use]\n");
    let _ = writeln!(
        out,
        "        pub fn new(provider: ::std::sync::Arc<dyn {trait_name} + Send + Sync>) -> Self {{",
    );
    out.push_str("            Self { inner: provider }\n");
    out.push_str("        }\n\n");

    out.push_str("        /// Borrow the inner provider as a trait reference.\n");
    out.push_str("        #[must_use]\n");
    let _ = writeln!(
        out,
        "        pub fn as_service(&self) -> &(dyn {trait_name} + Send + Sync) {{",
    );
    out.push_str("            &*self.inner\n");
    out.push_str("        }\n");

    // Forward every query/command through the trait.
    for item in &iface.items {
        if let InterfaceItem::Query(op) | InterfaceItem::Command(op) = item {
            emit_client_forwarder(op, imports, own_types, out);
        }
    }

    out.push_str("    }\n\n");
}

fn emit_transport_client(
    iface: &Interface,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    out: &mut String,
) {
    // `None`: a `@provider-scoped` interface, called at the provider's capability.
    let capability = match (iface.capability.as_deref(), iface.provider_scoped) {
        (Some(capability), _) => Some(capability),
        (None, true) => None,
        (None, false) => return,
    };
    let operations = iface
        .items
        .iter()
        .filter_map(|item| match item {
            InterfaceItem::Query(op) => Some((op, "Query")),
            InterfaceItem::Command(op) => Some((op, "Command")),
            InterfaceItem::Record(_)
            | InterfaceItem::Variant(_)
            | InterfaceItem::Enum(_)
            | InterfaceItem::Flags(_)
            | InterfaceItem::Newtype(_)
            | InterfaceItem::Resource(_)
            | InterfaceItem::Events(_) => None,
        })
        .collect::<Vec<_>>();
    if operations.is_empty() {
        return;
    }

    out.push_str("    /// Generated transport clients for this interface.\n");
    out.push_str("    pub mod client {\n");
    for (op, kind) in operations {
        emit_transport_endpoint(iface, op, kind, capability, imports, own_types, out);
        if capability.is_some() {
            emit_transport_client_function(op, imports, own_types, out);
            emit_dispatch_client_function(iface, op, out);
        } else {
            emit_scoped_client_function(op, imports, own_types, out);
        }
    }
    out.push_str("    }\n\n");
}

fn emit_dispatch_client_function(iface: &Interface, op: &Operation, out: &mut String) {
    let name = snake_case(&op.name);
    let method = rust_member(&op.name);
    let endpoint = format!("{}Endpoint", pascal_case(&op.name));
    let request = transport_request_type(op);
    let service = format!("{}Service", pascal_case(&iface.name));
    let stream_param = if op.emits.is_some() {
        ", stream: ::bmux_plugin_sdk::typed_dispatch::ServiceStreamContext"
    } else {
        ""
    };
    let stream = if op.emits.is_some() {
        "Some(stream)"
    } else {
        "None"
    };
    out.push_str("        /// Dispatch an admitted operation through native typed or checked portable transport.\n");
    out.push_str("        ///\n        /// The caller must apply the same authorization, provenance and deadlines on either target.\n");
    out.push_str("        ///\n        /// # Errors\n        ///\n        /// Returns contract mismatch, unavailable provider, stream negotiation, cancellation, event delivery or codec failures.\n");
    let _ = writeln!(
        out,
        "        pub async fn {name}_dispatch(target: ::bmux_plugin_sdk::typed_dispatch::ServiceDispatchTarget<'_>, request: {request}{stream_param}) -> ::bmux_plugin_sdk::Result<<{endpoint} as ::bmux_plugin_sdk::TypedServiceEndpoint>::Response> {{"
    );
    let _ = writeln!(
        out,
        "            ::bmux_plugin_sdk::typed_dispatch::dispatch_service::<{endpoint}, dyn super::{service} + Send + Sync, _, _>(target, request, {stream}, |provider, {}, stream| async move {{",
        if op.params.is_empty() {
            "_request"
        } else {
            "request"
        }
    );
    let mut args = op
        .params
        .iter()
        .map(|field| format!("request.{}", rust_member(&field.name)))
        .collect::<Vec<_>>();
    if op.emits.is_some() {
        out.push_str("                let stream = stream.ok_or_else(|| ::bmux_plugin_sdk::PluginError::ServiceProtocol { details: \"streaming operation requires an event sink\".to_string() })?;\n");
        args.push("stream.typed_sink()".to_string());
        args.push("stream.cancellation.clone()".to_string());
    } else {
        out.push_str("                let _ = stream;\n");
    }
    if matches!(op.returns, TypeRef::Unit) {
        let _ = writeln!(
            out,
            "                provider.{method}({}).await;\n                Ok(())",
            args.join(", ")
        );
    } else {
        let _ = writeln!(
            out,
            "                Ok(provider.{method}({}).await)",
            args.join(", ")
        );
    }
    out.push_str("            }).await\n        }\n\n");
}

fn emit_transport_endpoint(
    _iface: &Interface,
    op: &Operation,
    kind: &str,
    capability: Option<&str>,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    out: &mut String,
) {
    let endpoint_name = format!("{}Endpoint", pascal_case(&op.name));
    let request_ty = transport_request_type(op);
    let returns = client_rust_type(&op.returns, imports, own_types);
    if let Some(emits) = &op.emits {
        let event_ty = client_rust_type(emits, imports, own_types);
        let event_sink_name = format!("{}EventSink", pascal_case(&op.name));
        out.push_str("        /// Request-scoped event sink for streaming operation frames.\n");
        let _ = writeln!(
            out,
            "        pub type {event_sink_name} = ::bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<{event_ty}>;"
        );
        let _ = writeln!(
            out,
            "        /// Event payload type emitted by `{}`.",
            op.name
        );
        let _ = writeln!(
            out,
            "        pub type {}Event = {event_ty};",
            pascal_case(&op.name)
        );
    }
    if !op.params.is_empty() {
        let request_name = request_ty.clone();
        let secret = op.params.iter().any(|field| field.secret);
        let debug = if secret { "" } else { "Debug, " };
        let _ = writeln!(
            out,
            "        #[derive({debug}Clone, ::serde::Serialize, ::serde::Deserialize)]"
        );
        let _ = writeln!(out, "        pub struct {request_name} {{");
        for param in &op.params {
            let field_name = rust_member(&param.name);
            let ty = client_rust_type(&param.ty, imports, own_types);
            if omits_absent(param) {
                let _ = writeln!(out, "            {OMIT_ABSENT}");
            }
            if let Some(adapter) = serde_bytes_adapter(&param.ty) {
                let _ = writeln!(out, "            #[serde(with = \"{adapter}\")]");
            }
            if let Some(rename) = member_rename(&param.name) {
                let _ = writeln!(out, "            {rename}");
            }
            let _ = writeln!(out, "            pub {field_name}: {ty},");
        }
        out.push_str("        }\n\n");
        if secret {
            emit_redacted_debug(&request_ty, &op.params, out);
        }
    }

    let _ = writeln!(out, "        /// Typed endpoint marker for `{}`.", op.name);
    let _ = writeln!(out, "        pub struct {endpoint_name};");
    let Some(capability) = capability else {
        // Streaming operations are rejected on `@provider-scoped` interfaces.
        let _ = writeln!(
            out,
            "        impl ::bmux_plugin_sdk::ScopedServiceEndpoint for {endpoint_name} {{\n            type Request = {request_ty};\n            type Response = {returns};\n            const KIND: ::bmux_ipc::InvokeServiceKind = ::bmux_ipc::InvokeServiceKind::{kind};\n            const INTERFACE_ID: ::bmux_plugin_sdk::InterfaceId = super::INTERFACE_ID;\n            const SERVICE_CONTRACT: &'static [u8] = super::SERVICE_CONTRACT;\n            const OPERATION: ::bmux_plugin_sdk::OperationId = super::{};\n        }}\n",
            operation_const_name(&op.name)
        );
        return;
    };
    let _ = writeln!(
        out,
        "        impl ::bmux_plugin_sdk::TypedServiceEndpoint for {endpoint_name} {{"
    );
    let _ = writeln!(out, "            type Request = {request_ty};");
    let _ = writeln!(out, "            type Response = {returns};");
    let _ = writeln!(
        out,
        "            const CAPABILITY: ::bmux_plugin_sdk::CapabilityId = super::super::capabilities::{capability};"
    );
    let _ = writeln!(
        out,
        "            const KIND: ::bmux_ipc::InvokeServiceKind = ::bmux_ipc::InvokeServiceKind::{kind};"
    );
    let _ = writeln!(
        out,
        "            const INTERFACE_ID: ::bmux_plugin_sdk::InterfaceId = super::INTERFACE_ID;"
    );
    out.push_str("            const SERVICE_CONTRACT: &'static [u8] = super::SERVICE_CONTRACT;\n");
    let _ = writeln!(
        out,
        "            const OPERATION: ::bmux_plugin_sdk::OperationId = super::{};",
        operation_const_name(&op.name)
    );
    if op.emits.is_some() {
        out.push_str("            const STREAMING: bool = true;\n");
    }
    out.push_str("        }\n");
    if let Some(emits) = &op.emits {
        let event_ty = client_rust_type(emits, imports, own_types);
        let _ = writeln!(
            out,
            "        impl ::bmux_plugin_sdk::StreamingTypedServiceEndpoint for {endpoint_name} {{"
        );
        let _ = writeln!(out, "            type Event = {event_ty};");
        out.push_str("        }\n");
    }
    out.push('\n');
}

fn emit_transport_client_function(
    op: &Operation,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    out: &mut String,
) {
    let name = rust_member(&op.name);
    let endpoint_name = format!("{}Endpoint", pascal_case(&op.name));
    let params = op
        .params
        .iter()
        .map(|f| {
            format!(
                "{}: {}",
                rust_member(&f.name),
                client_rust_type(&f.ty, imports, own_types)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let sep = if params.is_empty() { "" } else { ", " };
    let returns = client_rust_type(&op.returns, imports, own_types);
    if op.emits.is_some() {
        let _ = writeln!(
            out,
            "        /// Invoke `{}` as a request-scoped streaming operation.",
            op.name
        );
        out.push_str("        ///\n        /// The provider may emit zero or more typed event frames before the final response; cancellation and bounded backpressure are carried by the invocation transport.\n        ///\n");
    }
    let request_expr = if op.params.is_empty() {
        "()".to_string()
    } else {
        let fields = op
            .params
            .iter()
            .map(|f| rust_member(&f.name))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{}Request {{ {fields} }}", pascal_case(&op.name))
    };
    let _ = writeln!(
        out,
        "        /// Invoke `{}` through a typed dispatch client.",
        op.name
    );
    out.push_str("        ///\n        /// # Errors\n        ///\n        /// Returns encoding, transport, compatibility, or response-decoding failures.\n");
    if op.params.len() >= 7 {
        out.push_str("        #[allow(clippy::too_many_arguments)]\n");
    }
    let stream_params = op.emits.as_ref().map_or_else(String::new, |emits| format!(
        ", events: ::bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<{}>, cancellation: ::bmux_plugin_sdk::ServiceCancellation",
        client_rust_type(emits, imports, own_types)
    ));
    let _ = writeln!(
        out,
        "        pub async fn {name}<C: ::bmux_plugin_sdk::TypedDispatchClient>(client: &mut C{sep}{params}{stream_params}) -> ::bmux_plugin_sdk::TypedServiceClientResult<{returns}> {{"
    );
    let _ = writeln!(out, "            let request = {request_expr};");
    let invoke_fn = if op.emits.is_some() {
        "invoke_typed_streaming_service"
    } else {
        "invoke_typed_service"
    };
    let stream_args = if op.emits.is_some() {
        ", events, cancellation"
    } else {
        ""
    };
    let _ = writeln!(
        out,
        "            ::bmux_plugin_sdk::{invoke_fn}::<C, {endpoint_name}>(client, &request{stream_args}).await"
    );
    out.push_str("        }\n\n");
}

/// The client function of a `@provider-scoped` operation: the caller names
/// the capability guarding the provider it calls.
fn emit_scoped_client_function(
    op: &Operation,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    out: &mut String,
) {
    let name = rust_member(&op.name);
    let endpoint_name = format!("{}Endpoint", pascal_case(&op.name));
    let params = op.params.iter().fold(String::new(), |mut params, f| {
        let _ = write!(
            params,
            ", {}: {}",
            rust_member(&f.name),
            client_rust_type(&f.ty, imports, own_types)
        );
        params
    });
    let returns = client_rust_type(&op.returns, imports, own_types);
    let request_expr = if op.params.is_empty() {
        "()".to_string()
    } else {
        let fields = op
            .params
            .iter()
            .map(|f| rust_member(&f.name))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{}Request {{ {fields} }}", pascal_case(&op.name))
    };
    let _ = writeln!(
        out,
        "        /// Invoke `{}` on the provider guarded by `capability`.",
        op.name
    );
    out.push_str("        ///\n        /// # Errors\n        ///\n        /// Returns encoding, transport, compatibility, or response-decoding failures.\n");
    if op.params.len() >= 6 {
        out.push_str("        #[allow(clippy::too_many_arguments)]\n");
    }
    let _ = writeln!(
        out,
        "        pub async fn {name}<C: ::bmux_plugin_sdk::TypedDispatchClient>(client: &mut C, capability: &::bmux_plugin_sdk::CapabilityId{params}) -> ::bmux_plugin_sdk::TypedServiceClientResult<{returns}> {{\n            let request = {request_expr};\n            ::bmux_plugin_sdk::invoke_scoped_service::<C, {endpoint_name}>(client, capability, &request).await\n        }}\n"
    );
}

fn transport_request_type(op: &Operation) -> String {
    if op.params.is_empty() {
        "()".to_string()
    } else {
        format!("{}Request", pascal_case(&op.name))
    }
}

fn emit_client_forwarder(
    op: &Operation,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    out: &mut String,
) {
    let name = rust_member(&op.name);
    let params = op
        .params
        .iter()
        .map(|f: &Field| {
            format!(
                "{}: {}",
                rust_member(&f.name),
                rust_type(&f.ty, imports, own_types)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let returns = rust_type(&op.returns, imports, own_types);
    let sep = if op.params.is_empty() { "" } else { ", " };
    let arg_names = op
        .params
        .iter()
        .map(|f| rust_member(&f.name))
        .collect::<Vec<_>>()
        .join(", ");
    out.push_str("\n        /// Forward to the provider's trait method.\n");
    out.push_str("        #[must_use = \"futures do nothing unless awaited or polled\"]\n");
    if op.params.len() >= 7 {
        out.push_str("        #[allow(clippy::too_many_arguments)]\n");
    }
    let stream_params = op.emits.as_ref().map_or_else(String::new, |emits| format!(
        ", events: ::bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<{}>, cancellation: ::bmux_plugin_sdk::ServiceCancellation",
        rust_type(emits, imports, own_types)
    ));
    let stream_args = if op.emits.is_some() {
        if arg_names.is_empty() {
            "events, cancellation"
        } else {
            ", events, cancellation"
        }
    } else {
        ""
    };
    let _ = writeln!(
        out,
        "        pub fn {name}<'a>(&'a self{sep}{params}{stream_params}) -> ::std::pin::Pin<Box<dyn ::std::future::Future<Output = {returns}> + Send + 'a>> {{",
    );
    let _ = writeln!(
        out,
        "            self.inner.{name}({arg_names}{stream_args})"
    );
    out.push_str("        }\n");
}

fn emit_operation_signature(
    op: &Operation,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
    out: &mut String,
) {
    let name = rust_member(&op.name);
    let params = op
        .params
        .iter()
        .map(|f: &Field| {
            format!(
                "{}: {}",
                rust_member(&f.name),
                rust_type(&f.ty, imports, own_types)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let returns = rust_type(&op.returns, imports, own_types);
    let sep = if op.params.is_empty() { "" } else { ", " };
    if op.params.len() >= 7 {
        out.push_str("        #[allow(clippy::too_many_arguments)]\n");
    }
    let stream_params = op.emits.as_ref().map_or_else(String::new, |emits| format!(
        ", events: ::bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<{}>, cancellation: ::bmux_plugin_sdk::ServiceCancellation",
        rust_type(emits, imports, own_types)
    ));
    let _ = writeln!(
        out,
        "        fn {name}<'a>(&'a self{sep}{params}{stream_params}) -> ::std::pin::Pin<Box<dyn ::std::future::Future<Output = {returns}> + Send + 'a>>;"
    );
}

fn rust_type(ty: &TypeRef, imports: &ImportMap, own_types: &OwnTypeMap) -> String {
    match ty {
        TypeRef::Primitive(p) => match p {
            Primitive::Bool => "bool".to_string(),
            Primitive::U8 => "u8".to_string(),
            Primitive::U16 => "u16".to_string(),
            Primitive::U32 => "u32".to_string(),
            Primitive::U64 => "u64".to_string(),
            Primitive::U128 => "::bmux_plugin_sdk::U128".to_string(),
            Primitive::I8 => "i8".to_string(),
            Primitive::I16 => "i16".to_string(),
            Primitive::I32 => "i32".to_string(),
            Primitive::I64 => "i64".to_string(),
            Primitive::F32 => "f32".to_string(),
            Primitive::F64 => "f64".to_string(),
            Primitive::String => "String".to_string(),
            Primitive::Bytes => "Vec<u8>".to_string(),
            Primitive::Uuid => "::switchy_uuid::Uuid".to_string(),
            Primitive::Char => "char".to_string(),
            Primitive::Json => "::bmux_plugin_sdk::JsonValue".to_string(),
        },
        TypeRef::Named(name) => rust_type_name(name),
        TypeRef::Qualified { alias, name } => resolve_qualified(alias, name, imports, own_types),
        TypeRef::Option(inner) => format!("Option<{}>", rust_type(inner, imports, own_types)),
        TypeRef::List(inner) => format!("Vec<{}>", rust_type(inner, imports, own_types)),
        TypeRef::Map(key, value) => {
            format!(
                "::std::collections::BTreeMap<{}, {}>",
                rust_type(key, imports, own_types),
                rust_type(value, imports, own_types)
            )
        }
        TypeRef::Result(ok, err) => {
            format!(
                "::std::result::Result<{}, {}>",
                rust_type(ok, imports, own_types),
                rust_type(err, imports, own_types)
            )
        }
        TypeRef::Unit => "()".to_string(),
        TypeRef::Tuple(items) => tuple_type(items, |item| rust_type(item, imports, own_types)),
        TypeRef::Stream(_) | TypeRef::Future(_) | TypeRef::Own(_) | TypeRef::Borrow(_) => {
            unsupported_type(ty)
        }
    }
}

fn tuple_type(items: &[TypeRef], render: impl Fn(&TypeRef) -> String) -> String {
    let rendered = items.iter().map(render).collect::<Vec<_>>();
    if rendered.len() == 1 {
        format!("({},)", rendered[0])
    } else {
        format!("({})", rendered.join(", "))
    }
}

/// Handles and asynchronous values need the host handle table and stream
/// transport, which the Rust tier does not provide yet. A `compile_error!`
/// in type position fails the consuming build with an explicit reason
/// instead of silently degrading the contract.
fn unsupported_type(ty: &TypeRef) -> String {
    let construct = match ty {
        TypeRef::Stream(_) => "stream<T>",
        TypeRef::Future(_) => "future<T>",
        TypeRef::Own(_) => "own<R>",
        _ => "borrow<R>",
    };
    format!(
        "::core::compile_error!({:?})",
        format!("BPDL `{construct}` has no Rust binding yet; it lowers to WIT only")
    )
}

// Transport functions are nested one module below their interface types.
fn client_rust_type(ty: &TypeRef, imports: &ImportMap, own_types: &OwnTypeMap) -> String {
    match ty {
        TypeRef::Named(name) => format!("super::{}", rust_type_name(name)),
        TypeRef::Qualified { .. } => {
            let path = rust_type(ty, imports, own_types);
            path.strip_prefix("super::").map_or_else(
                || path.clone(),
                |relative| format!("super::super::{relative}"),
            )
        }
        TypeRef::List(inner) => format!("Vec<{}>", client_rust_type(inner, imports, own_types)),
        TypeRef::Map(key, value) => format!(
            "::std::collections::BTreeMap<{}, {}>",
            client_rust_type(key, imports, own_types),
            client_rust_type(value, imports, own_types)
        ),
        TypeRef::Option(inner) => {
            format!("Option<{}>", client_rust_type(inner, imports, own_types))
        }
        TypeRef::Result(ok, error) => format!(
            "::std::result::Result<{}, {}>",
            client_rust_type(ok, imports, own_types),
            client_rust_type(error, imports, own_types)
        ),
        TypeRef::Tuple(items) => {
            tuple_type(items, |item| client_rust_type(item, imports, own_types))
        }
        TypeRef::Primitive(_)
        | TypeRef::Unit
        | TypeRef::Stream(_)
        | TypeRef::Future(_)
        | TypeRef::Own(_)
        | TypeRef::Borrow(_) => rust_type(ty, imports, own_types),
    }
}

fn serde_bytes_adapter(ty: &TypeRef) -> Option<&'static str> {
    match ty {
        TypeRef::Primitive(Primitive::Bytes) => Some("bmux_codec::serde_bytes_vec"),
        TypeRef::List(inner) if matches!(inner.as_ref(), TypeRef::Primitive(Primitive::U8)) => {
            Some("bmux_codec::serde_bytes_vec")
        }
        TypeRef::Option(inner) if serde_bytes_adapter(inner).is_some() => {
            Some("bmux_codec::serde_bytes_vec::option")
        }
        _ => None,
    }
}

/// Resolve `alias.type-name` to a concrete Rust path by consulting the
/// imports table first, then same-schema interface names. If the alias
/// is unknown at codegen time we emit a
/// `::bmux_plugin_schema_unresolved::<alias>::<type>` path that will
/// trigger an obvious compile error; normal validated schemas never hit
/// this branch because the validator requires declared aliases or
/// same-schema interfaces.
fn resolve_qualified(
    alias: &str,
    name: &str,
    imports: &ImportMap,
    own_types: &OwnTypeMap,
) -> String {
    let Some(info) = imports.get(alias) else {
        if own_types
            .get(alias)
            .is_some_and(|types| types.contains(name))
        {
            return format!("super::{}::{}", rust_member(alias), rust_type_name(name));
        }
        return format!(
            "::bmux_plugin_schema_unresolved::{}::{}",
            snake_case(alias),
            rust_type_name(name)
        );
    };
    // Locate the interface in the imported schema that defines `name`.
    for iface in &info.schema.interfaces {
        for item in &iface.items {
            let Some(defined) = crate::validator::defined_type_name(item) else {
                continue;
            };
            if defined == name {
                return format!(
                    "{}::{}::{}",
                    info.crate_path.trim_end_matches("::"),
                    rust_member(&iface.name),
                    rust_type_name(name)
                );
            }
        }
    }
    // Validated-but-unresolvable: fallback to same shape so compile
    // errors surface in the emitted code.
    format!(
        "{}::unresolved::{}",
        info.crate_path.trim_end_matches("::"),
        rust_type_name(name)
    )
}

pub(crate) fn snake_case(s: &str) -> String {
    // BPDL identifiers use `kebab-case` or `snake_case`. Normalize to
    // snake_case for Rust field/module names.
    s.replace(['-', '.'], "_")
}

/// Keywords a raw identifier cannot spell (`r#self` is invalid); generated
/// identifiers append `_` to them instead.
fn is_unraw_keyword(identifier: &str) -> bool {
    matches!(identifier, "self" | "super" | "crate" | "Self")
}

/// Whether `identifier` is a Rust keyword (strict, reserved or edition 2024
/// `gen`) other than those [`is_unraw_keyword`] covers.
fn is_raw_keyword(identifier: &str) -> bool {
    matches!(
        identifier,
        "as" | "async"
            | "await"
            | "abstract"
            | "become"
            | "box"
            | "break"
            | "const"
            | "continue"
            | "do"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "final"
            | "fn"
            | "for"
            | "gen"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "macro"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "override"
            | "priv"
            | "pub"
            | "ref"
            | "return"
            | "static"
            | "struct"
            | "trait"
            | "true"
            | "try"
            | "type"
            | "typeof"
            | "unsafe"
            | "unsized"
            | "use"
            | "virtual"
            | "where"
            | "while"
            | "yield"
    )
}

/// The Rust identifier of a BPDL name in value position (a field, parameter,
/// operation method or interface module): its `snake_case` spelling, raw
/// (`r#type`) when that is a Rust keyword, or suffixed with `_` (`self_`)
/// when it is a keyword no raw identifier can spell. Serde writes raw
/// identifiers without the `r#`, so a raw field's wire name stays the BPDL
/// name; a suffixed field carries [`member_rename`].
pub(crate) fn rust_member(name: &str) -> String {
    let member = snake_case(name);
    if is_unraw_keyword(&member) {
        format!("{member}_")
    } else if is_raw_keyword(&member) {
        format!("r#{member}")
    } else {
        member
    }
}

/// The serde attribute that keeps a field's wire name its BPDL name when its
/// Rust identifier is suffixed (see [`rust_member`]); none otherwise.
pub(crate) fn member_rename(name: &str) -> Option<String> {
    let member = snake_case(name);
    is_unraw_keyword(&member).then(|| format!("#[serde(rename = {member:?})]"))
}

/// The Rust identifier of a BPDL name in type position (a type or a variant
/// or enum case): its `PascalCase` spelling, suffixed with `_` when that is
/// `Self`, the one keyword `PascalCase` can produce.
pub(crate) fn rust_type_name(name: &str) -> String {
    let pascal = pascal_case(name);
    if is_unraw_keyword(&pascal) {
        format!("{pascal}_")
    } else {
        pascal
    }
}

/// The serde attribute that keeps a variant or enum case's wire name (serde's
/// `snake_case` of its `PascalCase` spelling) when its Rust identifier is
/// suffixed (see [`rust_type_name`]); none otherwise.
pub(crate) fn case_rename(name: &str) -> Option<String> {
    let pascal = pascal_case(name);
    is_unraw_keyword(&pascal).then(|| format!("#[serde(rename = {:?})]", pascal.to_lowercase()))
}

fn operation_const_name(s: &str) -> String {
    format!("OP_{}", snake_case(s).to_ascii_uppercase())
}

pub(crate) fn pascal_case(s: &str) -> String {
    // Convert `kebab-case` or `snake_case` to `PascalCase` for Rust
    // type/trait names.
    let mut out = String::new();
    let mut capitalize = true;
    for c in s.chars() {
        if c == '-' || c == '_' || c == '.' {
            capitalize = true;
            continue;
        }
        if capitalize {
            for up in c.to_uppercase() {
                out.push(up);
            }
            capitalize = false;
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        ImportInfo, ImportMap, emit, emit_command_handlers, emit_types, emit_with_imports,
    };
    use crate::{compile, compile_with_imports};
    use std::collections::BTreeMap;

    #[test]
    fn schemas_without_services_never_name_an_unread_contract_parameter() {
        // Build scripts `include!` generated code, where rustc reports unused
        // variables (a proc-macro expansion hides them).
        let types_only = emit(
            &compile("plugin example version 1; interface types { record item { id: u32 } }")
                .unwrap(),
        );
        assert!(types_only.contains(
            "fn service_contract_for(_interface_id: &str) -> Option<&'static [u8]> {\n        None\n"
        ));
        let with_service = emit(
            &compile(
                "plugin example version 1; capability READ = example.read; @capability(READ) interface state { query get() -> u32; }",
            )
            .unwrap(),
        );
        assert!(
            with_service
                .contains("fn service_contract_for(interface_id: &str) -> Option<&'static [u8]> {")
        );
        assert!(with_service.contains("if interface_id == state::INTERFACE_ID.as_str()"));
    }

    #[test]
    fn access_classes_travel_in_the_generated_service_descriptor() {
        let source = "plugin example version 1; capability READ = example.read; capability WRITE = example.write;\n\
            @capability(READ) @access(observe) interface state { query get() -> u32; @access(owner-local) query secret() -> u32; }\n\
            @capability(WRITE) interface edit { @access(input) command set(n: u32) -> unit; command other() -> unit; }";
        let rust = emit(&compile(source).unwrap());
        assert!(rust.contains(
            "pub const ACCESS: ::core::option::Option<::bmux_plugin_sdk::RouteAccess> = ::core::option::Option::Some(::bmux_plugin_sdk::RouteAccess::Observe);"
        ));
        assert!(rust.contains(
            "pub const OPERATION_ACCESS: &[(&str, ::bmux_plugin_sdk::RouteAccess)] = &[(\"secret\", ::bmux_plugin_sdk::RouteAccess::OwnerLocal)];"
        ));
        assert!(rust.contains(
            "pub const ACCESS: ::core::option::Option<::bmux_plugin_sdk::RouteAccess> = ::core::option::Option::None;"
        ));
        assert!(rust.contains(
            "pub const OPERATION_ACCESS: &[(&str, ::bmux_plugin_sdk::RouteAccess)] = &[(\"set\", ::bmux_plugin_sdk::RouteAccess::Input)];"
        ));
        assert!(rust.contains("access: ACCESS,"));
        assert!(rust.contains("operation_access: OPERATION_ACCESS,"));
    }

    #[test]
    fn secret_fields_redact_records_and_requests_without_changing_contract() {
        let source = "plugin example version 1; capability SEND = example.send; @capability(SEND) interface send { record payload { public: string, @secret credential: bytes } command send(@secret credential: bytes, payload: payload) -> payload; }";
        let schema = compile(source).unwrap();
        let plain = compile(&source.replace("@secret ", "")).unwrap();
        let generated = emit(&schema);
        assert!(generated.contains("impl ::core::fmt::Debug for Payload"));
        assert!(generated.contains("impl ::core::fmt::Debug for SendRequest"));
        assert!(generated.contains("debug.field(\"credential\", &\"[REDACTED]\")"));
        assert!(generated.contains("debug.field(\"public\", &self.public)"));
        assert!(!generated.contains("&self.credential"));
        assert_ne!(
            crate::canonical::interface_contract(&schema, &schema.interfaces[0], &ImportMap::new()),
            [] as [u8; 0]
        );
        assert_eq!(
            crate::canonical::interface_contract(&schema, &schema.interfaces[0], &ImportMap::new()),
            crate::canonical::interface_contract(&plain, &plain.interfaces[0], &ImportMap::new())
        );
    }

    #[test]
    fn secret_variant_case_fields_redact_without_changing_contract() {
        let source = "plugin example version 1; capability SEND = example.send; @capability(SEND) interface send { variant auth { @default none, token { label: string, @secret value: string }, only { @secret key: bytes } } command send(auth: auth) -> unit; }";
        let schema = compile(source).unwrap();
        let plain = compile(&source.replace("@secret ", "")).unwrap();
        let generated = emit(&schema);
        assert!(generated.contains("impl ::core::fmt::Debug for Auth"));
        assert!(!generated.contains("#[derive(Debug, Clone, PartialEq, Eq, ::serde::Serialize, ::serde::Deserialize)]\n    #[serde(rename_all = \"snake_case\")]\n    pub enum Auth"));
        assert!(generated.contains("Self::None => f.write_str(\"None\"),"));
        assert!(generated.contains("Self::Token { label: field_0, .. } => {"));
        assert!(generated.contains("debug.field(\"value\", &\"[REDACTED]\");"));
        assert!(generated.contains("Self::Only { .. } => {"));
        assert_eq!(
            crate::canonical::interface_contract(&schema, &schema.interfaces[0], &ImportMap::new()),
            crate::canonical::interface_contract(&plain, &plain.interfaces[0], &ImportMap::new())
        );
    }

    #[test]
    fn secret_annotations_reject_unsupported_or_ambiguous_positions() {
        for source in [
            "plugin example version 1; interface types { record payload { @unknown value: string } }",
            "plugin example version 1; interface types { record payload { @secret @secret value: string } }",
            "plugin example version 1; interface types { variant payload { value { @secret @secret value: string } } }",
            "plugin example version 1; interface types { @secret record payload { value: string } }",
            "plugin example version 1; interface types { enum payload { @secret value } }",
            "plugin example version 1; capability SEND = example.send; @capability(SEND) interface send { @secret command send(value: string) -> string; }",
            "plugin example version 1; capability SEND = example.send; @capability(SEND) interface send { command send(@unknown value: string) -> string; }",
        ] {
            assert!(compile(source).is_err(), "accepted {source}");
        }
    }

    #[test]
    fn generated_clients_are_explicit_and_document_fallibility() {
        let schema = compile("plugin p version 1; capability READ = p.read; interface shared { record row { n: u32 } } @capability(READ) interface read { record local { n: u32 } query get(value: local, other: shared.row) -> result<local, string>; }").unwrap();
        let rust = emit(&schema);
        assert!(!rust.contains("use super::*"));
        assert!(!rust.contains("use serde::"));
        assert!(rust.contains("::serde::Serialize, ::serde::Deserialize"));
        assert!(rust.contains("pub value: super::Local"));
        assert!(rust.contains("pub other: super::super::shared::Row"));
        assert!(rust.contains("type Response = ::std::result::Result<super::Local, String>"));
        assert!(rust.contains("/// # Errors\n        ///\n        /// Returns encoding, transport, compatibility, or response-decoding failures."));
        assert!(rust.contains("#[must_use]\n        pub fn new("));
        assert!(rust.contains("#[must_use]\n        pub fn as_service("));
        assert!(rust.contains(
            "#[must_use = \"futures do nothing unless awaited or polled\"]\n        pub fn get<'a>("
        ));
    }

    #[test]
    fn generated_endpoints_and_provider_lookup_use_interface_identity() {
        let schema = compile("plugin p version 1; capability READ = p.read; @capability(READ) interface first { query get() -> u32; } @capability(READ) interface second { query get() -> string; }").unwrap();
        let rust = emit(&schema);
        assert_eq!(rust.matches("pub const SERVICE_CONTRACT: &[u8]").count(), 2);
        assert!(rust.contains("const SERVICE_CONTRACT: &'static [u8] = super::SERVICE_CONTRACT;"));
        assert!(rust.contains("interface_id == first::INTERFACE_ID.as_str()"));
        assert!(rust.contains("return Some(first::SERVICE_CONTRACT)"));
        assert!(rust.contains("interface_id == second::INTERFACE_ID.as_str()"));
        assert!(!rust.contains("super::super::SERVICE_CONTRACT"));
        assert!(!rust.contains("fn service_contract()"));
    }

    #[test]
    fn type_emission_carries_the_types_without_the_plugin_sdk() {
        let schema = compile(
            "plugin example version 1;\n\
             capability READ = example.read;\n\
             @capability(READ)\n\
             interface tools {\n\
               @strict record tool { name: string, schema: json, @secret token: string? }\n\
               @tag(\"type\") variant outcome { done { value: json }, failed }\n\
               enum mode { fast, @default slow }\n\
               query list() -> list<tool>;\n\
             }",
        )
        .unwrap();
        let types = emit_types(&schema, &ImportMap::new());
        for expected in [
            "pub mod tools {",
            "pub struct Tool {",
            "pub schema: ::serde_json::Value",
            "pub enum Outcome {",
            "pub enum Mode {",
            "#[serde(deny_unknown_fields)]",
            "#[serde(tag = \"type\")]",
            "impl Default for Mode",
            "[REDACTED]",
        ] {
            assert!(
                types.contains(expected),
                "missing {expected:?} in:\n{types}"
            );
        }
        for absent in [
            "bmux_plugin_sdk",
            "bmux_ipc",
            "Contract",
            "SERVICE_DESCRIPTOR",
            "ACCESS",
            "Service",
            "client",
        ] {
            assert!(
                !types.contains(absent),
                "unexpected {absent:?} in:\n{types}"
            );
        }
        // The full emission declares the same types, with the plugin SDK around them.
        let full = emit(&schema);
        assert!(full.contains("pub struct Tool {") && full.contains("bmux_plugin_sdk"));
    }

    #[test]
    fn type_emission_carries_the_interface_identity_through_the_ident_crate() {
        let schema = compile(
            "plugin example version 1;\n\
             capability READ = example.read;\n\
             interface shapes { record item { id: u32 } }\n\
             @capability(READ)\n\
             interface tools { query list-tools() -> list<shapes.item>; }\n\
             interface tool-events { events shapes.item; }\n\
             interface tool-focus { @state events string; }\n\
             @capability(READ) @interface-version(2)\n\
             interface store { query get() -> u64; }",
        )
        .unwrap();
        let types = emit_types(&schema, &ImportMap::new());
        let full = emit(&schema);
        for (identity, in_types) in [
            (
                "pub const READ: ::bmux_plugin_sdk::CapabilityId = ::bmux_plugin_sdk::CapabilityId::from_static(\"example.read\");",
                "pub const READ: ::bmux_plugin_ident::CapabilityId = ::bmux_plugin_ident::CapabilityId::from_static(\"example.read\");",
            ),
            (
                "pub const INTERFACE_ID: ::bmux_plugin_sdk::InterfaceId = ::bmux_plugin_sdk::InterfaceId::from_static(\"tools\");",
                "pub const INTERFACE_ID: ::bmux_plugin_ident::InterfaceId = ::bmux_plugin_ident::InterfaceId::from_static(\"tools\");",
            ),
            (
                "pub const INTERFACE_ID: ::bmux_plugin_sdk::InterfaceId = ::bmux_plugin_sdk::InterfaceId::from_static(\"store/v2\");",
                "pub const INTERFACE_ID: ::bmux_plugin_ident::InterfaceId = ::bmux_plugin_ident::InterfaceId::from_static(\"store/v2\");",
            ),
            (
                "pub const OP_LIST_TOOLS: ::bmux_plugin_sdk::OperationId = ::bmux_plugin_sdk::OperationId::from_static(\"list-tools\");",
                "pub const OP_LIST_TOOLS: ::bmux_plugin_ident::OperationId = ::bmux_plugin_ident::OperationId::from_static(\"list-tools\");",
            ),
            (
                "pub const EVENT_KIND: ::bmux_plugin_sdk::PluginEventKind = ::bmux_plugin_sdk::PluginEventKind::from_static(\"example/tool-events\");",
                "pub const EVENT_KIND: ::bmux_plugin_ident::PluginEventKind = ::bmux_plugin_ident::PluginEventKind::from_static(\"example/tool-events\");",
            ),
            (
                "pub const STATE_KIND: ::bmux_plugin_sdk::PluginEventKind = ::bmux_plugin_sdk::PluginEventKind::from_static(\"example/tool-focus\");",
                "pub const STATE_KIND: ::bmux_plugin_ident::PluginEventKind = ::bmux_plugin_ident::PluginEventKind::from_static(\"example/tool-focus\");",
            ),
        ] {
            assert!(full.contains(identity), "missing {identity:?} in:\n{full}");
            assert!(
                types.contains(in_types),
                "missing {in_types:?} in:\n{types}"
            );
        }
        for module in ["shapes", "tools", "tool_events", "tool_focus", "store"] {
            let contract = |rust: &str| {
                let start = rust.find(&format!("pub mod {module} {{")).unwrap();
                let rest = &rust[start..];
                rest.lines()
                    .find(|line| line.contains("pub const SERVICE_CONTRACT"))
                    .unwrap()
                    .to_owned()
            };
            assert_eq!(contract(&types), contract(&full), "{module}");
        }
        assert!(
            types.contains("pub type EventPayload = super::shapes::Item;"),
            "{types}"
        );
        assert!(types.contains("pub type StatePayload = String;"), "{types}");
        assert!(!types.contains("bmux_plugin_sdk"), "{types}");
    }

    #[test]
    fn type_emission_keeps_versioned_interface_modules() {
        let schema = compile(
            "plugin example version 1;\n\
             capability READ = example.read;\n\
             interface shapes { record item { id: u32 } }\n\
             @capability(READ) @interface-version(1)\n\
             interface state { query get() -> shapes.item; }\n\
             @capability(READ) @interface-version(2)\n\
             interface state { query get() -> u64; }",
        )
        .unwrap();
        // Versioned families are service-only: their modules hold no types, but the
        // module layout (and the v1 alias) matches the full emission's.
        let types = emit_types(&schema, &ImportMap::new());
        assert!(types.contains("pub mod shapes {"));
        assert!(types.contains("pub struct Item {"));
        assert!(types.contains("pub mod state_v1 {"));
        assert!(types.contains("pub mod state_v2 {"));
        assert!(types.contains("pub use state_v1 as state;"));
    }

    #[test]
    fn emits_record_struct_with_fields() {
        let src = "plugin p version 1;\n\
                   interface my-iface {\n\
                     record pane-state { id: uuid, name: string?, count: u32 }\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(rust.contains("pub mod my_iface"));
        assert!(rust.contains("pub struct PaneState"));
        assert!(rust.contains("pub id: ::switchy_uuid::Uuid"));
        assert!(rust.contains("pub name: Option<String>"));
        assert!(rust.contains("pub count: u32"));
    }

    #[test]
    fn emits_request_scoped_streaming_operation_metadata() {
        let src = "plugin p version 1;\n\
                   capability I_RUN = bmux.i.run;\n\
                   @capability(I_RUN)\n\
                   interface i {\n\
                     record start { prompt: string }\n\
                     record finish { text: string }\n\
                     variant turn-event { delta { text: string }, done }\n\
                     command start-turn(request: start) -> finish emits turn-event;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(rust.contains("pub type StartTurnEvent = super::TurnEvent;"));
        assert!(rust.contains("type Event = super::TurnEvent;"));
        assert!(rust.contains("type Response = super::Finish;"));
        assert!(rust.contains("pub request: super::Start"));
        assert!(rust.contains(
            "impl ::bmux_plugin_sdk::StreamingTypedServiceEndpoint for StartTurnEndpoint"
        ));
        assert!(
            rust.contains(
                "::bmux_plugin_sdk::invoke_typed_streaming_service::<C, StartTurnEndpoint>"
            )
        );
        assert!(rust.contains("Request-scoped event sink"));
        assert!(rust.contains("zero or more typed event frames"));
    }

    #[test]
    fn emits_variant_with_payload() {
        let src = "plugin p version 1;\n\
                   interface i {\n\
                     variant status { running, exited { code: i32 } }\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(rust.contains("pub enum Status"));
        assert!(rust.contains("Running,"));
        assert!(rust.contains("Exited {"));
        assert!(rust.contains("code: i32"));
    }

    #[test]
    fn keyword_names_emit_valid_identifiers_with_bpdl_wire_names() {
        let src = "plugin p version 1;\n\
                   capability WRITE = p.write;\n\
                   @capability(WRITE)\n\
                   interface i {\n\
                     variant step { continue { self: u32, type: string }, self(u32), break }\n\
                     record self { super: step }\n\
                     command continue(crate: u32) -> self;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        // An operation: a raw method name, the wire name unchanged.
        assert!(
            rust.contains("fn r#continue<'a>(&'a self, crate_: u32)"),
            "{rust}"
        );
        assert!(
            rust.contains("self.inner.r#continue(request.crate_)"),
            "{rust}"
        );
        assert!(rust.contains("pub async fn continue_dispatch("), "{rust}");
        assert!(rust.contains("\"continue\" => {"), "{rust}");
        assert!(
            rust.contains("OperationId::from_static(\"continue\")"),
            "{rust}"
        );
        // A field: raw where Rust allows it, suffixed and renamed where not.
        assert!(rust.contains("r#type: String,"), "{rust}");
        assert!(
            rust.contains("#[serde(rename = \"self\")]\n            self_: u32,"),
            "{rust}"
        );
        assert!(
            rust.contains("#[serde(rename = \"super\")]\n        pub super_: Step,"),
            "{rust}"
        );
        assert!(
            rust.contains("#[serde(rename = \"crate\")]\n            pub crate_: u32,"),
            "{rust}"
        );
        // A variant case and a type: `Self` is suffixed and renamed.
        assert!(rust.contains("        Continue {"), "{rust}");
        assert!(
            rust.contains("#[serde(rename = \"self\")]\n        Self_(u32),"),
            "{rust}"
        );
        assert!(rust.contains("pub struct Self_ {"), "{rust}");
        assert!(rust.contains("type Response = super::Self_;"), "{rust}");
    }

    #[test]
    fn emits_byte_buffer_adapter_for_raw_byte_fields() {
        let src = "plugin p version 1;\n\
                   interface i {\n\
                     record raw-payload { data: bytes, legacy: list<u8>, maybe: bytes? }\n\
                     variant event { frame { data: list<u8> } }\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains(
                "#[serde(with = \"bmux_codec::serde_bytes_vec\")]\n        pub data: Vec<u8>"
            ),
            "bytes fields should use the codec byte-buffer adapter; got: {rust}"
        );
        assert!(
            rust.contains(
                "#[serde(with = \"bmux_codec::serde_bytes_vec\")]\n        pub legacy: Vec<u8>"
            ),
            "list<u8> fields should use the codec byte-buffer adapter; got: {rust}"
        );
        assert!(
            rust.contains("#[serde(with = \"bmux_codec::serde_bytes_vec::option\")]\n        pub maybe: Option<Vec<u8>>"),
            "optional bytes fields should use the optional byte-buffer adapter; got: {rust}"
        );
        assert!(
            rust.contains(
                "#[serde(with = \"bmux_codec::serde_bytes_vec\")]\n            data: Vec<u8>"
            ),
            "variant list<u8> payloads should use the codec byte-buffer adapter; got: {rust}"
        );
    }

    #[test]
    fn emits_service_trait_with_queries_and_commands() {
        let src = "plugin p version 1;\n\
                   capability TABS_READ = bmux.tabs.read;\n\
                   capability TABS_WRITE = bmux.tabs.write;\n\
                   @capability(TABS_READ)\n\
                   interface tabs-state {\n\
                      record pane-state { id: uuid }\n\
                      query pane-state(id: uuid) -> pane-state?;\n\
                   }\n\
                   @capability(TABS_WRITE)\n\
                   interface tabs-commands {\n\
                      command focus-pane(id: uuid) -> result<unit, string>;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(rust.contains("pub trait TabsStateService"));
        assert!(rust.contains("pub trait TabsCommandsService"));
        assert!(rust.contains("fn pane_state"));
        assert!(rust.contains("fn focus_pane"));
        assert!(rust.contains("Option<PaneState>"));
        assert!(rust.contains("::std::result::Result<(), String>"));
        assert!(rust.contains("pub const SERVICE_DESCRIPTOR"));
        assert!(rust.contains("pub fn service_declarations()"));
    }

    #[test]
    fn service_descriptor_exposes_reentrant_query_set() {
        let src = "plugin p version 1;\n\
                   capability READ = bmux.p.read;\n\
                   @capability(READ)\n\
                   interface state {\n\
                      @reentrant query provenance() -> u32;\n\
                      query plain() -> u32;\n\
                      @reentrant query other-thing(id: uuid) -> bool;\n\
                   }\n\
                   @capability(READ)\n\
                   interface unmarked {\n\
                      query get() -> u32;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains(
                "pub const REENTRANT_OPERATIONS: &[&str] = &[\"provenance\", \"other-thing\"];"
            ),
            "reentrant set must list exactly the marked queries; got: {rust}"
        );
        assert!(rust.contains("pub const REENTRANT_OPERATIONS: &[&str] = &[];"));
        assert!(rust.contains("reentrant_operations: REENTRANT_OPERATIONS,"));
    }

    #[test]
    fn emits_service_client_with_forwarders() {
        let src = "plugin p version 1;\n\
                   capability TABS_READ = bmux.tabs.read;\n\
                   @capability(TABS_READ)\n\
                   interface tabs-state {\n\
                      record pane-state { id: uuid }\n\
                      query pane-state(id: uuid) -> pane-state?;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains("pub struct TabsStateClient"),
            "client wrapper not emitted; got: {rust}"
        );
        assert!(
            rust.contains("inner: ::std::sync::Arc<dyn TabsStateService + Send + Sync>"),
            "client wrapper should hold Arc<dyn Service + Send + Sync>; got: {rust}"
        );
        assert!(
            rust.contains("pub fn new("),
            "client should have new ctor; got: {rust}"
        );
        assert!(
            rust.contains("pub fn as_service"),
            "client should expose as_service borrow; got: {rust}"
        );
        assert!(
            rust.contains("self.inner.pane_state("),
            "client should forward pane_state through inner; got: {rust}"
        );
        assert!(
            rust.contains("pub fn register_provider("),
            "client module should expose descriptor-backed provider registration; got: {rust}"
        );
    }

    #[test]
    fn emits_transport_client_with_endpoint_metadata() {
        let src = "plugin p version 1;\n\
                   capability TABS_READ = bmux.tabs.read;\n\
                   @capability(TABS_READ)\n\
                   interface tabs-state {\n\
                     record pane-state { id: uuid }\n\
                     query pane-state(id: uuid) -> pane-state?;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains("pub mod client"),
            "transport client module should be emitted; got: {rust}"
        );
        assert!(
            rust.contains("pub struct PaneStateEndpoint"),
            "endpoint marker should be emitted; got: {rust}"
        );
        assert!(
            rust.contains("const CAPABILITY: ::bmux_plugin_sdk::CapabilityId = super::super::capabilities::TABS_READ;"),
            "endpoint should carry explicit capability; got: {rust}"
        );
        assert!(
            rust.contains(
                "const KIND: ::bmux_ipc::InvokeServiceKind = ::bmux_ipc::InvokeServiceKind::Query;"
            ),
            "endpoint should carry query kind; got: {rust}"
        );
        assert!(
            rust.contains("pub async fn pane_state<C: ::bmux_plugin_sdk::TypedDispatchClient>"),
            "transport client function should be emitted; got: {rust}"
        );
        assert!(
            rust.contains("SERVICE_DESCRIPTOR.to_plugin_service()"),
            "interface should expose manifest-compatible service declaration conversion; got: {rust}"
        );
    }

    #[test]
    fn emits_one_checked_provider_adapter_and_real_stream_parameters() {
        let schema = compile("plugin example version 1; capability WRITE = example.write; @capability(WRITE) @interface-version(2) interface stream { command run(value: u32) -> u32 emits u32; }").expect("valid streaming schema");
        let rust = emit(&schema);
        assert!(rust.contains("pub struct StreamProviderAdapter"));
        assert!(rust.contains("PortableServiceProvider for StreamProviderAdapter"));
        assert!(rust.contains("decode_for(INTERFACE_ID.as_str(), SERVICE_CONTRACT, payload)?"));
        assert!(rust.contains("streaming operation requires an event sink"));
        assert!(rust.contains("let response = self.inner.run(request.value, stream.typed_sink(), stream.cancellation.clone()).await"));
        assert!(rust.contains("completion.finish()?"));
        assert!(rust.contains("TypedServiceEventSink<u32>"));
        assert!(rust.contains("const STREAMING: bool = true"));
        assert!(rust.contains("fn supports_streaming(&self, operation: &str)"));
        assert!(rust.contains("pub async fn run_dispatch(target:"));
        assert!(
            rust.contains("dispatch_service::<RunEndpoint, dyn super::StreamService + Send + Sync")
        );
        assert!(
            rust.contains("registry.insert_typed_provider(SERVICE_DESCRIPTOR, provider.clone()")
        );
        assert!(rust.contains("client, &request, events, cancellation"));
        assert!(!rust.contains("noop()"));
    }

    #[test]
    fn emits_interface_id_const() {
        let src = "plugin p version 1;\n\
                   capability TABS_READ = bmux.tabs.read;\n\
                   @capability(TABS_READ)\n\
                   interface tabs-state {\n\
                      query ping() -> bool;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains(
                "pub const INTERFACE_ID: ::bmux_plugin_sdk::InterfaceId = ::bmux_plugin_sdk::InterfaceId::from_static(\"tabs-state\");"
            ),
            "codegen must emit the canonical interface id as a typed const; got: {rust}"
        );
    }

    #[test]
    fn emits_capability_constants() {
        let src = "plugin bmux.foo version 1;\n\
                   capability FOO_READ = bmux.foo.read;\n\
                   capability FOO_WRITE = bmux.foo.write;\n\
                   @capability(FOO_READ)\n\
                   interface foo-state { query ping() -> bool; }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains("pub mod capabilities"),
            "codegen must emit capabilities module; got: {rust}"
        );
        assert!(
            rust.contains("pub const FOO_READ: ::bmux_plugin_sdk::CapabilityId = ::bmux_plugin_sdk::CapabilityId::from_static(\"bmux.foo.read\");"),
            "codegen must emit typed capability constants; got: {rust}"
        );
        assert!(
            rust.contains("pub const FOO_WRITE: ::bmux_plugin_sdk::CapabilityId = ::bmux_plugin_sdk::CapabilityId::from_static(\"bmux.foo.write\");"),
            "codegen must emit every declared capability; got: {rust}"
        );
    }

    #[test]
    fn emits_operation_id_constants() {
        let src = "plugin p version 1;\n\
                   capability TABS_READ = bmux.tabs.read;\n\
                   capability TABS_WRITE = bmux.tabs.write;\n\
                   @capability(TABS_READ)\n\
                   interface tabs-state {\n\
                      query list-panes(session: uuid) -> unit;\n\
                   }\n\
                   @capability(TABS_WRITE)\n\
                   interface tabs-commands {\n\
                      command focus-pane(id: uuid) -> unit;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains("pub const OP_LIST_PANES: ::bmux_plugin_sdk::OperationId = ::bmux_plugin_sdk::OperationId::from_static(\"list-panes\");"),
            "codegen must emit query operation id constants; got: {rust}"
        );
        assert!(
            rust.contains("pub const OP_FOCUS_PANE: ::bmux_plugin_sdk::OperationId = ::bmux_plugin_sdk::OperationId::from_static(\"focus-pane\");"),
            "codegen must emit command operation id constants; got: {rust}"
        );
    }

    #[test]
    fn unversioned_hyphenated_route_keeps_its_exact_generated_identity() {
        let schema = compile(
            "plugin example version 1; capability READ = example.read; \
             @capability(READ) interface example-state { \
             record reply { value: u32 } query get() -> reply; }",
        )
        .expect("valid neutral contract");
        let interface = schema
            .interfaces
            .iter()
            .find(|interface| interface.name == "example-state")
            .expect("modeled example interface");
        assert_eq!(interface.interface_version, None);
        let evidence = crate::canonical::interface_contract(&schema, interface, &ImportMap::new());
        assert_eq!(evidence.len(), 32);
        let rust = emit(&schema);
        assert!(rust.contains(
            "interface_id: \"example-state\", contract: example_state::SERVICE_CONTRACT"
        ));
        assert!(rust.contains("interface_id == example_state::INTERFACE_ID.as_str() && !example_state::SERVICE_CONTRACT.is_empty()"));
        assert!(rust.contains("InterfaceId::from_static(\"example-state\")"));
        assert!(
            rust.contains(
                "const INTERFACE_ID: ::bmux_plugin_sdk::InterfaceId = super::INTERFACE_ID;"
            )
        );
        assert!(rust.contains("decode_for(INTERFACE_ID.as_str(), SERVICE_CONTRACT, payload)?"));
        assert!(rust.contains(
            "dispatch_service::<GetEndpoint, dyn super::ExampleStateService + Send + Sync"
        ));
        assert!(!rust.contains("interface_id: \"example-state/v1\", contract:"));
    }

    #[test]
    fn modeled_contract_exports_preserve_versions_and_exclude_unmodeled_interfaces() {
        // A type-only interface is valid without a capability; callable legacy
        // aliases are host metadata, not undeclared BPDL service interfaces.
        let schema = compile("plugin example version 1; capability READ = example.read; @capability(READ) @interface-version(1) interface state { query get() -> u32; } @capability(READ) @interface-version(2) interface state { query get() -> u64; } interface legacy-alias { record metadata { value: u32 } }").expect("valid");
        let rust = emit(&schema);
        assert!(rust.contains("impl Contract {"));
        assert!(rust.contains("pub const fn service_contract_descriptors()"));
        assert!(rust.contains("{ Self::service_contract_descriptors() }"));
        assert!(!rust.contains("{ Contract::service_contract_descriptors() }"));
        assert!(rust.contains("fn service_contract_descriptors() -> &'static [::bmux_plugin_sdk::typed_dispatch::ModeledServiceContractDescriptor]"));
        assert!(rust.contains("interface_id: \"state/v1\", contract: state_v1::SERVICE_CONTRACT"));
        assert!(rust.contains("interface_id: \"state/v2\", contract: state_v2::SERVICE_CONTRACT"));
        assert!(rust.contains("pub mod legacy_alias"));
        assert!(rust.contains("pub struct Metadata"));
        assert!(rust.contains("pub use state_v1 as state;"));
        assert!(!rust.contains("interface_id: \"legacy-alias\", contract:"));
        assert!(!rust.contains("interface_id: \"state\", contract:"));
        assert!(!rust.contains("MODELED_SERVICE_CONTRACT"));
    }

    #[test]
    fn emits_distinct_modules_for_versioned_service_family() {
        let src = "plugin p version 1;\n\
                   capability RUN = bmux.test.run;\n\
                   @capability(RUN) @interface-version(1)\n\
                   interface actions { command run() -> unit; }\n\
                   @capability(RUN) @interface-version(2)\n\
                   interface actions { command run() -> unit; command stop() -> unit; }";
        let schema = compile(src).expect("valid versioned family");
        let rust = emit(&schema);
        assert!(rust.contains("pub mod actions_v1"));
        assert!(rust.contains("pub mod actions_v2"));
        assert!(rust.contains("pub use actions_v1 as actions;"));
        assert!(rust.contains("InterfaceId::from_static(\"actions/v1\")"));
        assert!(rust.contains("InterfaceId::from_static(\"actions/v2\")"));
        assert!(rust.contains("actions_v1::service_declaration()?"));
        assert!(rust.contains("actions_v2::service_declaration()?"));
    }

    #[test]
    fn emits_targeted_clippy_allow_for_wide_generated_operations() {
        let src = "plugin p version 1;\n\
                   capability RUN = bmux.test.run;\n\
                   @capability(RUN)\n\
                   interface actions {\n\
                     command run(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64, g: u64) -> unit;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert_eq!(
            rust.matches("#[allow(clippy::too_many_arguments)]").count(),
            6,
            "service trait, typed forwarder, transport client, and the author provider trait, erased trait and client should each carry a targeted allow; got: {rust}"
        );
    }

    #[test]
    fn emits_versioned_interface_id_without_changing_module_name() {
        let src = "plugin p version 1;\n\
                   capability CLUSTER_READ = bmux.server_clusters.read;\n\
                   @capability(CLUSTER_READ)\n\
                   @interface-version(1)\n\
                   interface cluster-query {\n\
                      query ping() -> bool;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains("pub mod cluster_query"),
            "source name should continue to define the Rust module; got: {rust}"
        );
        assert!(
            rust.contains(
                "pub const INTERFACE_ID: ::bmux_plugin_sdk::InterfaceId = ::bmux_plugin_sdk::InterfaceId::from_static(\"cluster-query/v1\");"
            ),
            "codegen must append the declared wire version; got: {rust}"
        );
        assert!(
            rust.contains("pub const INTERFACE_ID_STR: &str = \"cluster-query/v1\";"),
            "codegen must expose the wire id as a &'static str; got: {rust}"
        );
    }

    #[test]
    fn emits_event_bindings_for_events_declaration() {
        let src = "plugin bmux.tabs version 1;\n\
                   interface tabs-events {\n\
                     variant pane-event { focused { pane_id: uuid }, closed { pane_id: uuid } }\n\
                     events pane-event;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains(
                "pub const EVENT_KIND: ::bmux_plugin_sdk::PluginEventKind = ::bmux_plugin_sdk::PluginEventKind::from_static(\"bmux.tabs/tabs-events\");"
            ),
            "codegen must emit typed EVENT_KIND for interface with events; got: {rust}"
        );
        assert!(
            rust.contains("pub type EventPayload = PaneEvent;"),
            "codegen must emit EventPayload alias; got: {rust}"
        );
    }

    #[test]
    fn emits_no_event_bindings_without_events_declaration() {
        let src = "plugin p version 1;\n\
                   capability TABS_READ = bmux.tabs.read;\n\
                   @capability(TABS_READ)\n\
                   interface tabs-state {\n\
                      query ping() -> bool;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            !rust.contains("EVENT_KIND"),
            "interfaces without events must not emit EVENT_KIND; got: {rust}"
        );
        assert!(
            !rust.contains("EventPayload"),
            "interfaces without events must not emit EventPayload; got: {rust}"
        );
        assert!(
            !rust.contains("STATE_KIND"),
            "interfaces without events must not emit STATE_KIND; got: {rust}"
        );
        assert!(
            !rust.contains("StatePayload"),
            "interfaces without events must not emit StatePayload; got: {rust}"
        );
    }

    #[test]
    fn emits_state_bindings_for_state_annotated_events() {
        let src = "plugin bmux.pane_runtime version 1;\n\
                   interface pane-runtime-focus {\n\
                     record focus-state { focused_pane_id: uuid }\n\
                     @state events focus-state;\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains(
                "pub const STATE_KIND: ::bmux_plugin_sdk::PluginEventKind = ::bmux_plugin_sdk::PluginEventKind::from_static(\"bmux.pane_runtime/pane-runtime-focus\");"
            ),
            "@state events must emit STATE_KIND; got: {rust}"
        );
        assert!(
            rust.contains("pub type StatePayload = FocusState;"),
            "@state events must emit StatePayload alias; got: {rust}"
        );
        assert!(
            !rust.contains("EVENT_KIND"),
            "@state events must not emit EVENT_KIND; got: {rust}"
        );
        assert!(
            !rust.contains("pub type EventPayload"),
            "@state events must not emit EventPayload; got: {rust}"
        );
    }

    #[test]
    fn emits_btreemap_for_map_type() {
        let src = "plugin p version 1;\n\
                   interface i {\n\
                     record r { labels: map<string, u32> }\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains("::std::collections::BTreeMap<String, u32>"),
            "map lowers to BTreeMap; got: {rust}"
        );
    }

    #[test]
    fn emits_default_impl_for_enum_with_default_case() {
        let src = "plugin p version 1;\n\
                   interface i {\n\
                     enum e { a, @default b, c }\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains("impl Default for E"),
            "expected Default impl for enum E; got: {rust}"
        );
        assert!(
            rust.contains("Self::B"),
            "Default impl must use the designated case; got: {rust}"
        );
    }

    #[test]
    fn emits_default_impl_for_variant_unit_case() {
        let src = "plugin p version 1;\n\
                   interface i {\n\
                     variant v { @default a, b }\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains("impl Default for V"),
            "expected Default impl for variant V; got: {rust}"
        );
    }

    #[test]
    fn no_default_impl_when_unannotated() {
        let src = "plugin p version 1;\n\
                   interface i {\n\
                     enum e { a, b }\n\
                   }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            !rust.contains("impl Default for E"),
            "no Default impl should be emitted without @default; got: {rust}"
        );
    }

    #[test]
    fn emits_qualified_type_via_import_crate_path() {
        let importer = "plugin importer version 1;\n\
                        import windows = bmux.tabs;\n\
                        capability IMPORTER_READ = importer.read;\n\
                        @capability(IMPORTER_READ)\n\
                        interface my-iface {\n\
                          query pane-ref(id: uuid) -> windows.pane-state;\n\
                        }";
        let imported_src = "plugin bmux.tabs version 1;\n\
                            interface tabs-state {\n\
                              record pane-state { id: uuid }\n\
                            }";
        let schema = compile(importer).expect("valid");
        let unresolved = emit(&schema);
        assert!(unresolved.contains("pub const SERVICE_CONTRACT: &[u8] = &[]"));
        assert!(!unresolved.contains("interface_id: \"my-iface\", contract:"));
        assert!(unresolved.contains("my_iface::service_declaration()?"));
        assert!(unresolved.contains("&& !my_iface::SERVICE_CONTRACT.is_empty()"));
        let imported_schema = compile(imported_src).expect("valid");
        let mut imports = ImportMap::new();
        imports.insert(
            "windows".to_string(),
            ImportInfo {
                crate_path: "::bmux_tabs_plugin_api".to_string(),
                schema: imported_schema,
            },
        );
        let rust = emit_with_imports(&schema, &imports);
        assert!(rust.contains("interface_id: \"my-iface\", contract: my_iface::SERVICE_CONTRACT"));
        assert!(
            rust.contains("::bmux_tabs_plugin_api::tabs_state::PaneState"),
            "qualified type should resolve to imported crate path; got: {rust}"
        );
    }

    #[test]
    fn types_reaching_an_imported_float_derive_partial_eq_only() {
        let importer = "plugin importer version 1;\n\
                        import judge = bmux.judge;\n\
                        interface uses {\n\
                          record outcome { score: judge.measured? }\n\
                          record wrapped { outcome: outcome }\n\
                          record plain { label: judge.label }\n\
                          variant reply { scored(judge.measured), empty }\n\
                          record sibling { score: shared.reading }\n\
                        }\n\
                        interface shared { record reading { value: f64 } }\n\
                        interface other { record namesake { inner: reading } record reading { text: string } }";
        let imported_src = "plugin bmux.judge version 1;\n\
                            interface judging {\n\
                              record measured { value: f64 }\n\
                              record label { text: string }\n\
                            }";
        let schema = compile_with_imports(
            importer,
            &BTreeMap::from([("judge".to_owned(), compile(imported_src).expect("valid"))]),
        )
        .expect("valid");
        let mut imports = ImportMap::new();
        imports.insert(
            "judge".to_owned(),
            ImportInfo {
                crate_path: "::bmux_judge".to_owned(),
                schema: compile(imported_src).expect("valid"),
            },
        );
        for rust in [
            emit_with_imports(&schema, &imports),
            emit_types(&schema, &imports),
        ] {
            let derive = |name: &str| {
                let at = rust
                    .find(&format!("pub struct {name} "))
                    .or_else(|| rust.find(&format!("pub enum {name} ")))
                    .unwrap_or_else(|| panic!("{name} emitted; got: {rust}"));
                let start = rust[..at].rfind("#[derive(").expect("derive");
                rust[start..at]
                    .lines()
                    .next()
                    .expect("derive line")
                    .to_owned()
            };
            for name in ["Outcome", "Wrapped", "Reply", "Sibling"] {
                assert!(
                    !derive(name).contains(" Eq,"),
                    "{name} reaches a float and must not derive Eq: {}",
                    derive(name)
                );
            }
            // `Namesake` holds the `reading` of its own interface.
            for name in ["Plain", "Namesake"] {
                assert!(
                    derive(name).contains("PartialEq, Eq,"),
                    "{name} holds only Eq fields: {}",
                    derive(name)
                );
            }
        }
    }

    #[test]
    fn emits_qualified_type_via_same_schema_interface() {
        let src = "plugin p version 1;\n\
                   capability STATE_READ = p.state.read;\n\
                   interface shared-types { record shared-row { id: uuid } }\n\
                   @capability(STATE_READ)\n\
                   interface state { query row() -> shared-types.shared-row; }";
        let schema = compile(src).expect("valid");
        let rust = emit(&schema);
        assert!(
            rust.contains("fn row<'a>(&'a self) -> ::std::pin::Pin<Box<dyn ::std::future::Future<Output = super::shared_types::SharedRow> + Send + 'a>>;"),
            "same-schema qualified type should resolve to sibling module path; got: {rust}"
        );
    }

    const AUTHOR_SCHEMA: &str = "plugin acme.counter version 1;\n\
        capability WRITE = acme.counter.write;\n\
        capability READ = acme.counter.read;\n\
        @capability(WRITE) @interface-version(1)\n\
        interface counter { record counter { n: u64 } command incr(by: u64) -> u64; command stream(n: u32) -> u32 emits u32; }\n\
        interface changes { record changed { value: u64 } @state events changed; }\n\
        command bump(by: u64?, loud: bool, tag: list<string>) title \"Bump\";\n\
        extension-point display version 2 { data { label: string, blob: bytes } interface { query render(value: u64) -> string; } }\n\
        world counter { provide counter; provide changes capability acme.counter.read; }";

    #[test]
    fn single_operation_portable_dispatch_is_an_if_else() {
        let rust = emit(
            &compile(
                "plugin p version 1; capability READ = p.read; @capability(READ) interface one { query get() -> u32; } world w { provide one; }",
            )
            .expect("valid"),
        );
        let portable = rust
            .split("fn dispatch_checked<'a>")
            .nth(2)
            .expect("author portable adapter");
        assert!(portable.contains("if operation == \"get\" {"), "{portable}");
        assert!(
            portable.contains("else { let _ = (&call, failed, stream);"),
            "{portable}"
        );
        assert!(!portable.contains("match operation {"), "{portable}");

        let rust = emit(&compile(AUTHOR_SCHEMA).expect("valid"));
        let portable = rust
            .split("fn dispatch_checked<'a>")
            .nth(2)
            .expect("author portable adapter");
        assert!(portable.contains("match operation {"), "{portable}");
        assert!(
            portable.contains("_ => { let _ = (&call, failed, stream);"),
            "{portable}"
        );
    }

    #[test]
    fn author_provider_traits_are_async_dyn_markers_with_adapters() {
        let rust = emit(&compile(AUTHOR_SCHEMA).expect("valid"));
        // The interface's own `counter` record keeps its name; the trait yields.
        assert!(rust.contains("pub mod v1 {"), "{rust}");
        assert!(
            rust.contains("pub trait CounterProvider: Send + Sync + 'static {"),
            "{rust}"
        );
        assert!(rust.contains("fn incr(&self, cx: &::bmux_plugin_sdk::author::Call, by: u64) -> impl ::std::future::Future<Output = ::bmux_plugin_sdk::author::Result<u64>> + Send where Self: Sized;"), "{rust}");
        assert!(rust.contains("events: ::bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<u32>, cancellation: ::bmux_plugin_sdk::ServiceCancellation"));
        assert!(rust.contains("pub async fn dispatch<P: CounterProvider>"));
        assert!(rust.contains("pub async fn dispatch_streaming<P: CounterProvider>"));
        assert!(rust.contains("\"unary_operation\""));
        assert!(rust.contains("impl ::bmux_plugin_sdk::author::ServiceClient for Client<::bmux_plugin_sdk::definition::PluginHostServices>"));
        assert!(rust.contains("\"streaming_required\""));
        assert!(rust.contains(
            "impl<P: CounterProvider> ::bmux_plugin_sdk::PortableServiceProvider for Portable<P>"
        ));
        assert!(rust.contains("fn supports_streaming(&self, operation: &str) -> bool { matches!(operation, \"stream\") }"));
        assert!(
            rust.contains(
                "impl ::bmux_plugin_sdk::author::ProvidedInterface for dyn CounterProvider"
            )
        );
        assert!(rust.contains("impl<P: CounterProvider> ::bmux_plugin_sdk::author::Provides<P> for dyn CounterProvider"));
        assert!(
            rust.contains("impl<T> ::bmux_plugin_sdk::author::RequiredInterface for Client<T>")
        );
        assert!(rust.contains("pub fn register<P: CounterProvider>"));
        // Events-only interfaces get only their typed channel.
        assert!(rust.contains(
            "impl ::bmux_plugin_sdk::author::ContractEvent for super::super::changes::Changed"
        ));
        assert!(rust.contains("::bmux_plugin_sdk::author::EventDelivery::State"));
    }

    #[test]
    fn author_commands_and_extension_points_come_from_the_package() {
        let rust = emit(&compile(AUTHOR_SCHEMA).expect("valid"));
        assert!(rust.contains("pub mod commands {"));
        assert!(rust.contains("pub struct BumpArgs {"));
        assert!(rust.contains("pub by: Option<u64>,"));
        assert!(rust.contains("parser.optional(\"by\")?"));
        assert!(rust.contains("parser.flag(\"loud\")?"));
        assert!(rust.contains("parser.many(\"tag\")?"));
        assert!(rust.contains("CommandArgParser::new(arguments, &[\"loud\"])?"));
        assert!(rust.contains("pub const BUMP: ::bmux_plugin_sdk::author::CommandDecl<BumpArgs>"));
        assert!(rust.contains("pub mod display_v2 {"));
        assert!(rust.contains("const ID: &'static str = \"acme.counter.display/v2\";"));
        assert!(rust.contains("#[serde(with = \"bmux_codec::serde_bytes_vec\")]"));
        assert!(rust.contains("pub trait Behavior: Send + Sync + 'static {"));
        assert!(rust.contains("Render {\n                value: u64,"));
        assert!(rust.contains("impl<B: Behavior> ::bmux_plugin_sdk::author::Extends<B> for Point"));
    }

    #[test]
    fn command_handlers_cover_every_manifest_command() {
        let package = crate::ir::lower(&compile(AUTHOR_SCHEMA).expect("valid"));
        let manifest = "id = 'acme.counter'\n\
            [[commands]]\nname = 'bump'\nsummary = 'Bump it'\n\
            [[commands]]\nname = 'kill-all'\nsummary = 'Hand declared'\n\
            [[commands]]\nname = 'move'\n";
        let rust = emit_command_handlers(&package, manifest, "::acme_api").expect("handlers");
        assert!(rust.contains("pub trait Commands: Send + Sync + 'static {"));
        // BPDL commands are typed; `cli-command`s take the raw context.
        assert!(rust.contains(
            "fn bump(&self, cx: &::bmux_plugin_sdk::author::Call, args: ::acme_api::commands::BumpArgs) -> impl ::std::future::Future<Output = ::bmux_plugin_sdk::author::Result<()>>"
        ));
        assert!(rust.contains(
            "fn kill_all(&self, cx: &::bmux_plugin_sdk::author::Call, context: ::bmux_plugin_sdk::NativeCommandContext) -> impl ::std::future::Future<Output = ::bmux_plugin_sdk::author::Result<i32>>"
        ));
        assert!(rust.contains("fn r#move(&self"));
        assert!(rust.contains(
            "const NAMES: &'static [&'static str] = &[\"bump\", \"kill-all\", \"move\"];"
        ));
        assert!(rust.contains("<::acme_api::commands::BumpArgs as ::bmux_plugin_sdk::author::CommandArgs>::parse(&context.arguments)?"));
        assert!(rust.contains("\"kill-all\" => ::core::option::Option::Some(::std::boxed::Box::pin(plugin.kill_all(call, context))),"));
        assert!(rust.contains("#[doc = \" `bump`: Bump it\"]"));

        assert_eq!(
            emit_command_handlers(&package, "id = 'acme.counter'\n", "self").unwrap(),
            ""
        );
        let clash = "id = 'x'\n[[commands]]\nname = 'a-b'\n[[commands]]\nname = 'a_b'\n";
        assert!(
            emit_command_handlers(&package, clash, "self")
                .unwrap_err()
                .contains("share the handler method `a_b`")
        );
    }

    #[test]
    fn interfaces_without_capability_or_operations_get_no_provider() {
        let rust = emit(
            &compile("plugin p version 1;\ninterface shapes { record shape { n: u32 } }")
                .expect("valid"),
        );
        assert!(!rust.contains("pub mod v1"), "{rust}");
        assert!(!rust.contains("pub mod commands"), "{rust}");
    }

    #[test]
    fn provider_scoped_interfaces_bind_the_capability_at_each_provider_and_call() {
        let rust = emit(
            &compile(
                "plugin p version 1;\n@provider-scoped interface input { command handle(n: u32) -> u32; }",
            )
            .expect("valid"),
        );
        // One descriptor per provider's capability, never a fixed one.
        assert!(
            rust.contains(
                "pub const fn service_descriptor(capability: ::bmux_plugin_sdk::CapabilityId)"
            ),
            "{rust}"
        );
        assert!(!rust.contains("SERVICE_DESCRIPTOR"), "{rust}");
        assert!(!rust.contains("super::super::capabilities"), "{rust}");
        // Callers name the provider's capability.
        assert!(
            rust.contains("impl ::bmux_plugin_sdk::ScopedServiceEndpoint for HandleEndpoint"),
            "{rust}"
        );
        assert!(
            rust.contains("capability: &::bmux_plugin_sdk::CapabilityId, n: u32"),
            "{rust}"
        );
        assert!(
            rust.contains(
                "pub const fn remote(transport: T, capability: ::bmux_plugin_sdk::CapabilityId)"
            ),
            "{rust}"
        );
        // Providers are generated async providers declared with `provide_scoped`.
        assert!(
            rust.contains("pub trait Input: Send + Sync + 'static"),
            "{rust}"
        );
        assert!(
            rust.contains(
                "impl<P: Input> ::bmux_plugin_sdk::author::ProvidesScoped<P> for dyn Input"
            ),
            "{rust}"
        );
        assert!(!rust.contains("author::Provides<P>"), "{rust}");
        assert!(!rust.contains("RequiredInterface"), "{rust}");
    }
}
