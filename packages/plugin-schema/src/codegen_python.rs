//! Emit an interface as one Python module, for process plugins
//! (`packages/plugin-ui-python/bmux_plugin`).
//!
//! The module has the types the interface's operations use, wherever they are
//! declared, a `Client` that calls it and a `Service` to derive from. How each
//! type crosses the wire stands beside it as a value of `bmux_plugin.types`,
//! which encodes and checks. Nothing is read from the schema when it runs.
//!
//! | BPDL                    | Python                                           |
//! |-------------------------|--------------------------------------------------|
//! | `record`                | a dataclass with keyword arguments               |
//! | `enum`, `flags`         | an `enum.Enum`, an `enum.IntFlag`                |
//! | `variant v { c {..} }`  | a class `V` and a dataclass `VC` derived from it |
//! | `newtype`               | what it wraps                                    |
//! | `result<T, E>`          | `T`, and `E` raised as `bmux_plugin.Failed`      |
//!
//! Resources, streams and futures as values have no Python form: an interface
//! that uses them is refused.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::Error;
use crate::codegen_rust::{pascal_case, snake_case};
use crate::ir::{
    Case, Field, FieldDefault, Function, Interface, Item, Literal, Package, PackageSet, Primitive,
    ServiceKind, Tagging, Type, TypeDef, TypeDefKind, TypeRef,
};
use crate::json_bridge::{bytes_adapter, case_name};

/// `keyword.kwlist`, whose names get a trailing `_`, as `self` does
/// (`types.attribute`).
const KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// Class names the module needs itself.
const RESERVED: &[&str] = &[
    "Any",
    "Call",
    "Client",
    "Generator",
    "INTERFACE",
    "None",
    "Service",
    "Stream",
    "True",
    "False",
];

/// The Python module for `iface` of `package`; `set` supplies imports.
///
/// # Errors
///
/// Returns an error when the interface has no operations, uses a type without
/// a Python form, or refers to a type `set` does not resolve.
pub fn emit(set: &PackageSet, package: &Package, iface: &Interface) -> Result<String, Error> {
    let Some(kind @ (ServiceKind::Query | ServiceKind::Command)) = iface.service_kind() else {
        return Err(refused(format!("`{}` has no operations", iface.name)));
    };
    let identity = crate::canonical::interface_identity(set, package, iface);
    if identity.is_empty() {
        return Err(refused(format!(
            "`{}` refers to types that do not resolve",
            iface.name
        )));
    }
    let mut module = Module::new(set);
    let scope = Scope { package, iface };
    let functions: Vec<&Function> = iface
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Function(function) => Some(function),
            _ => None,
        })
        .collect();
    for function in &functions {
        for field in &function.params {
            module.reach(scope, &field.ty)?;
        }
        module.reach(scope, &function.result)?;
        if let Some(emits) = &function.emits {
            module.reach(scope, emits)?;
        }
    }
    module.name_all();

    let mut body = String::new();
    let mut wires = String::new();
    for index in 0..module.types.len() {
        module.definition(index, &mut body, &mut wires)?;
    }
    if !wires.is_empty() {
        body.push('\n');
    }
    body.push_str(&wires);
    module.interface(scope, kind, &identity, &functions, &mut body)?;
    module.client(scope, &functions, &mut body)?;
    module.service(scope, &functions, &mut body)?;

    let mut out = format!(
        "\"\"\"`{}` of the BPDL package `{}`. Generated: do not edit.",
        iface.wire_id(),
        package.id
    );
    if iface.docs.is_empty() {
        out.push_str("\"\"\"\n");
    } else {
        let _ = write!(out, "\n\n{}\n\"\"\"\n", doc_text(&iface.docs, ""));
    }
    out.push_str("\nfrom __future__ import annotations\n\n");
    for (module, used) in [
        ("dataclasses", "dataclasses."),
        ("enum", "enum."),
        ("uuid", "uuid."),
    ] {
        if body.contains(used) {
            let _ = writeln!(out, "import {module}");
        }
    }
    let streams = functions.iter().any(|function| function.emits.is_some());
    let typing: Vec<&str> = [("Any", module.any.get()), ("Generator", streams)]
        .into_iter()
        .filter_map(|(name, used)| used.then_some(name))
        .collect();
    if !typing.is_empty() {
        let _ = writeln!(out, "from typing import {}", typing.join(", "));
    }
    let stream = if streams { ", Stream" } else { "" };
    let _ = write!(
        out,
        "\nfrom bmux_plugin import Call{stream}\nfrom bmux_plugin import types as t\n{body}"
    );
    Ok(out)
}

fn refused(message: impl Into<String>) -> Error {
    Error::Validate {
        message: format!("no Python module: {}", message.into()),
    }
}

/// Where a type reference is resolved from.
#[derive(Clone, Copy)]
struct Scope<'a> {
    package: &'a Package,
    iface: &'a Interface,
}

/// A type by package, interface and name.
type Key = (String, String, String);

fn key(scope: Scope<'_>, def: &TypeDef) -> Key {
    (
        scope.package.id.clone(),
        scope.iface.wire_id(),
        def.name.clone(),
    )
}

struct Module<'a> {
    set: &'a PackageSet,
    /// The definitions reached, in that order.
    types: Vec<(Scope<'a>, &'a TypeDef)>,
    seen: BTreeSet<Key>,
    /// The class of each type, and of each case of a variant.
    names: BTreeMap<Key, String>,
    cases: BTreeMap<(Key, String), String>,
    /// Whether an annotation says `Any`.
    any: Cell<bool>,
}

impl<'a> Module<'a> {
    fn new(set: &'a PackageSet) -> Self {
        Self {
            set,
            types: Vec::new(),
            seen: BTreeSet::new(),
            names: BTreeMap::new(),
            cases: BTreeMap::new(),
            any: Cell::new(false),
        }
    }

    fn resolve(
        &self,
        scope: Scope<'a>,
        reference: &TypeRef,
    ) -> Result<(Scope<'a>, &'a TypeDef), Error> {
        self.set
            .resolve(scope.package, scope.iface, reference)
            .map(|(package, iface, def)| (Scope { package, iface }, def))
            .ok_or_else(|| refused(format!("type `{}` does not resolve", reference.name)))
    }

    /// Take in every definition `ty` leads to.
    fn reach(&mut self, scope: Scope<'a>, ty: &Type) -> Result<(), Error> {
        match ty {
            Type::Primitive(_) | Type::Unit => Ok(()),
            Type::Option(inner) | Type::List(inner) => self.reach(scope, inner),
            Type::Map(first, second) | Type::Result(first, second) => {
                self.reach(scope, first)?;
                self.reach(scope, second)
            }
            Type::Tuple(items) => items.iter().try_for_each(|item| self.reach(scope, item)),
            Type::Ref(reference) => {
                let (inner, def) = self.resolve(scope, reference)?;
                if !self.seen.insert(key(inner, def)) {
                    return Ok(());
                }
                match &def.kind {
                    TypeDefKind::Newtype { inner: wrapped } => return self.reach(inner, wrapped),
                    TypeDefKind::Resource { .. } => {
                        return Err(refused(format!("`{}` is a resource", def.name)));
                    }
                    _ => self.types.push((inner, def)),
                }
                match &def.kind {
                    TypeDefKind::Record { fields, .. } => fields
                        .iter()
                        .try_for_each(|field| self.reach(inner, &field.ty)),
                    TypeDefKind::Variant { cases, .. } => cases.iter().try_for_each(|case| {
                        case.fields
                            .iter()
                            .map(|field| &field.ty)
                            .chain(&case.value)
                            .try_for_each(|ty| self.reach(inner, ty))
                    }),
                    _ => Ok(()),
                }
            }
            Type::Stream(_) | Type::Future(_) | Type::Own(_) | Type::Borrow(_) => {
                Err(refused("a stream, future or handle is no value here"))
            }
        }
    }

    /// Name every class: a type by its own name, or with its interface's in
    /// front where two have the same.
    fn name_all(&mut self) {
        let mut taken: BTreeSet<String> = RESERVED.iter().map(ToString::to_string).collect();
        let mut claim = |wanted: String, instead: String| {
            let mut name = if taken.contains(&wanted) {
                instead
            } else {
                wanted
            };
            while !taken.insert(name.clone()) {
                name.push('_');
            }
            name
        };
        for (scope, def) in &self.types {
            let own = pascal_case(&def.name);
            let long = format!("{}{own}", pascal_case(&scope.iface.name));
            self.names.insert(key(*scope, def), claim(own, long));
        }
        for (scope, def) in &self.types {
            if let TypeDefKind::Variant { cases, .. } = &def.kind {
                let key = key(*scope, def);
                for case in cases {
                    let name = format!("{}{}", self.names[&key], pascal_case(&case.name));
                    self.cases.insert(
                        (key.clone(), case.name.clone()),
                        claim(name.clone(), format!("{name}_")),
                    );
                }
            }
        }
    }

    /// One definition: its classes on `body`, how they cross the wire on
    /// `wires`, which follow every class.
    fn definition(&self, index: usize, body: &mut String, wires: &mut String) -> Result<(), Error> {
        let (scope, def) = self.types[index];
        let key = key(scope, def);
        let class = &self.names[&key];
        match &def.kind {
            TypeDefKind::Record { fields, strict } => {
                self.dataclass(scope, class, "", &def.docs, fields, body)?;
                let _ = writeln!(wires, "\n{class}.__bmux__ = t.Record(\n    {class},");
                for field in fields {
                    let _ = writeln!(wires, "    {},", self.wire_field(scope, field)?);
                }
                if *strict {
                    wires.push_str("    strict=True,\n");
                }
                wires.push_str(")\n");
            }
            TypeDefKind::Enum { cases } => {
                let _ = writeln!(body, "\n\nclass {class}(enum.Enum):");
                docstring(&def.docs, "    ", body);
                for case in cases {
                    comment(&case.docs, "    ", body);
                    let _ = writeln!(
                        body,
                        "    {} = {}",
                        constant(&case.name),
                        quoted(&case_name(&case.name))
                    );
                }
                let _ = writeln!(wires, "\n{class}.__bmux__ = t.Enum({class})");
            }
            TypeDefKind::Flags { flags } => {
                let _ = writeln!(body, "\n\nclass {class}(enum.IntFlag):");
                docstring(&def.docs, "    ", body);
                for (bit, flag) in flags.iter().enumerate() {
                    comment(&flag.docs, "    ", body);
                    let _ = writeln!(body, "    {} = 1 << {bit}", constant(&flag.name));
                }
                let _ = writeln!(wires, "\n{class}.__bmux__ = t.Flags({class})");
            }
            TypeDefKind::Variant {
                cases,
                strict,
                tagging,
            } => {
                let _ = writeln!(body, "\n\nclass {class}:");
                let mut docs = def.docs.clone();
                if !docs.is_empty() {
                    docs.push(String::new());
                }
                docs.push("One of the classes derived from it.".to_string());
                docstring(&docs, "    ", body);
                let _ = writeln!(wires, "\n{class}.__bmux__ = t.Variant(\n    {class},");
                for case in cases {
                    let name = &self.cases[&(key.clone(), case.name.clone())];
                    self.case(scope, class, name, case, body, wires)?;
                }
                if *strict {
                    wires.push_str("    strict=True,\n");
                }
                match tagging {
                    None => {}
                    Some(Tagging::Internal { tag }) => {
                        let _ = writeln!(wires, "    tag={},", quoted(tag));
                    }
                    Some(Tagging::Adjacent { tag, content }) => {
                        let _ = writeln!(
                            wires,
                            "    tag={},\n    content={},",
                            quoted(tag),
                            quoted(content)
                        );
                    }
                }
                wires.push_str(")\n");
            }
            TypeDefKind::Newtype { .. } | TypeDefKind::Resource { .. } => {}
        }
        Ok(())
    }

    fn case(
        &self,
        scope: Scope<'a>,
        class: &str,
        name: &str,
        case: &Case,
        body: &mut String,
        wires: &mut String,
    ) -> Result<(), Error> {
        let mut wire = vec![quoted(&case_name(&case.name)), name.to_string()];
        if let Some(value) = &case.value {
            let _ = writeln!(body, "\n\n@dataclasses.dataclass\nclass {name}({class}):");
            docstring(&case.docs, "    ", body);
            let _ = writeln!(body, "    value: {}", self.annotation(scope, value)?);
            wire.push(format!("value={}", self.wire(scope, value, false)?));
        } else {
            self.dataclass(scope, name, class, &case.docs, &case.fields, body)?;
            for field in &case.fields {
                wire.push(self.wire_field(scope, field)?);
            }
        }
        let _ = writeln!(wires, "    t.Case({}),", wire.join(", "));
        Ok(())
    }

    fn dataclass(
        &self,
        scope: Scope<'a>,
        class: &str,
        base: &str,
        docs: &[String],
        fields: &[Field],
        body: &mut String,
    ) -> Result<(), Error> {
        let base = if base.is_empty() {
            String::new()
        } else {
            format!("({base})")
        };
        let _ = writeln!(
            body,
            "\n\n@dataclasses.dataclass(kw_only=True)\nclass {class}{base}:"
        );
        docstring(docs, "    ", body);
        for field in fields {
            comment(&field.docs, "    ", body);
            let _ = write!(
                body,
                "    {}: {}",
                attribute(&field.name),
                self.annotation(scope, &field.ty)?
            );
            let default = self.default(scope, field)?.map(|default| match default {
                Default::Value(value) => ("default", value),
                Default::Fresh(value) => ("default_factory", format!("lambda: {value}")),
            });
            match (default, field.secret) {
                (None, false) => {}
                (Some(("default", value)), false) => {
                    let _ = write!(body, " = {value}");
                }
                (default, secret) => {
                    let arguments: Vec<String> = default
                        .map(|(name, value)| format!("{name}={value}"))
                        .into_iter()
                        .chain(secret.then(|| "repr=False".to_string()))
                        .collect();
                    let _ = write!(body, " = dataclasses.field({})", arguments.join(", "));
                }
            }
            body.push('\n');
        }
        if fields.is_empty() && docs.is_empty() {
            body.push_str("    pass\n");
        }
        Ok(())
    }

    /// What a field is when it is left out, if it may be.
    fn default(&self, scope: Scope<'a>, field: &Field) -> Result<Option<Default>, Error> {
        match &field.default {
            Some(FieldDefault::Value(literal)) => self.literal(scope, &field.ty, literal).map(Some),
            Some(FieldDefault::Type) => self.type_default(scope, &field.ty).map(Some),
            None if field.omits_absent() => Ok(Some(Default::Value("None".into()))),
            None => Ok(None),
        }
    }

    fn type_default(&self, scope: Scope<'a>, ty: &Type) -> Result<Default, Error> {
        use Default::{Fresh, Value};
        let bytes = bytes_adapter(ty);
        Ok(match ty {
            Type::Primitive(primitive) => match primitive {
                Primitive::Bool => Value("False".into()),
                Primitive::F32 | Primitive::F64 => Value("0.0".into()),
                Primitive::String => Value("\"\"".into()),
                Primitive::Char => Value("\"\\0\"".into()),
                Primitive::Bytes => Value("b\"\"".into()),
                Primitive::Uuid => Fresh("uuid.UUID(int=0)".into()),
                Primitive::Json => Value("None".into()),
                _ => Value("0".into()),
            },
            Type::Unit | Type::Option(_) => Value("None".into()),
            Type::List(_) if bytes => Value("b\"\"".into()),
            Type::List(_) => Fresh("[]".into()),
            Type::Map(_, _) => Fresh("{}".into()),
            Type::Tuple(items) => {
                let items = items
                    .iter()
                    .map(|item| Ok(self.type_default(scope, item)?.expression() + ", "))
                    .collect::<Result<String, Error>>()?;
                Fresh(format!("({})", items.trim_end()))
            }
            Type::Ref(reference) => {
                let (inner, def) = self.resolve(scope, reference)?;
                let key = key(inner, def);
                let none = || refused(format!("`{}` has no default", def.name));
                match &def.kind {
                    TypeDefKind::Enum { cases } => {
                        let case = cases.iter().find(|case| case.default).ok_or_else(none)?;
                        Fresh(format!("{}.{}", self.names[&key], constant(&case.name)))
                    }
                    TypeDefKind::Variant { cases, .. } => {
                        let case = cases.iter().find(|case| case.default).ok_or_else(none)?;
                        Fresh(format!("{}()", self.cases[&(key, case.name.clone())]))
                    }
                    TypeDefKind::Record { fields, .. } => {
                        // Those with a default of their own need no argument.
                        let required = fields
                            .iter()
                            .filter(|field| field.default.is_none() && !field.omits_absent())
                            .map(|field| {
                                let value = self.type_default(inner, &field.ty)?.expression();
                                Ok(format!("{}={value}", attribute(&field.name)))
                            })
                            .collect::<Result<Vec<_>, Error>>()?;
                        Fresh(format!("{}({})", self.names[&key], required.join(", ")))
                    }
                    TypeDefKind::Flags { .. } => Fresh(format!("{}(0)", self.names[&key])),
                    TypeDefKind::Newtype { inner: wrapped } => self.type_default(inner, wrapped)?,
                    TypeDefKind::Resource { .. } => return Err(none()),
                }
            }
            _ => return Err(refused("a type without a default is defaulted")),
        })
    }

    fn literal(&self, scope: Scope<'a>, ty: &Type, literal: &Literal) -> Result<Default, Error> {
        use Default::{Fresh, Value};
        Ok(match (ty, literal) {
            (Type::Option(inner), _) => self.literal(scope, inner, literal)?,
            (Type::Primitive(Primitive::F32 | Primitive::F64), Literal::Int(value)) => {
                Value(format!("{value}.0"))
            }
            (Type::Primitive(_), Literal::Int(value)) => Value(value.to_string()),
            (Type::Primitive(_), Literal::String(text)) => Value(quoted(text)),
            (Type::Primitive(_), Literal::Bool(true)) => Value("True".into()),
            (Type::Primitive(_), Literal::Bool(false)) => Value("False".into()),
            (Type::Ref(reference), _) => {
                let (inner, def) = self.resolve(scope, reference)?;
                let key = key(inner, def);
                match (&def.kind, literal) {
                    (TypeDefKind::Newtype { inner: wrapped }, _) => {
                        self.literal(inner, wrapped, literal)?
                    }
                    (TypeDefKind::Enum { .. }, Literal::Case(case)) => {
                        Fresh(format!("{}.{}", self.names[&key], constant(case)))
                    }
                    (TypeDefKind::Variant { .. }, Literal::Case(case)) => {
                        Fresh(format!("{}()", self.cases[&(key, case.clone())]))
                    }
                    _ => return Err(refused("a default does not fit its field")),
                }
            }
            (Type::List(inner), Literal::List(items)) => {
                let items = items
                    .iter()
                    .map(|item| Ok(self.literal(scope, inner, item)?.expression()))
                    .collect::<Result<Vec<_>, Error>>()?
                    .join(", ");
                if bytes_adapter(ty) {
                    Value(format!("bytes([{items}])"))
                } else {
                    Fresh(format!("[{items}]"))
                }
            }
            _ => return Err(refused("a default does not fit its field")),
        })
    }

    /// The Python type of `ty`, for annotations.
    fn annotation(&self, scope: Scope<'a>, ty: &Type) -> Result<String, Error> {
        Ok(match ty {
            Type::Primitive(primitive) => match primitive {
                Primitive::Bool => "bool",
                Primitive::F32 | Primitive::F64 => "float",
                Primitive::String | Primitive::Char => "str",
                Primitive::Bytes => "bytes",
                Primitive::Uuid => "uuid.UUID",
                Primitive::Json => {
                    self.any.set(true);
                    "Any"
                }
                _ => "int",
            }
            .to_string(),
            Type::Unit => "None".to_string(),
            Type::Option(inner) => format!("{} | None", self.annotation(scope, inner)?),
            Type::List(_) if bytes_adapter(ty) => "bytes".to_string(),
            Type::List(inner) => format!("list[{}]", self.annotation(scope, inner)?),
            Type::Map(key, value) => format!(
                "dict[{}, {}]",
                self.annotation(scope, key)?,
                self.annotation(scope, value)?
            ),
            Type::Tuple(items) => {
                let items = items
                    .iter()
                    .map(|item| self.annotation(scope, item))
                    .collect::<Result<Vec<_>, _>>()?;
                if items.is_empty() {
                    "tuple[()]".to_string()
                } else {
                    format!("tuple[{}]", items.join(", "))
                }
            }
            // The other one is raised.
            Type::Result(ok, _) => self.annotation(scope, ok)?,
            Type::Ref(reference) => {
                let (inner, def) = self.resolve(scope, reference)?;
                match &def.kind {
                    TypeDefKind::Newtype { inner: wrapped } => self.annotation(inner, wrapped)?,
                    _ => self.names[&key(inner, def)].clone(),
                }
            }
            Type::Stream(_) | Type::Future(_) | Type::Own(_) | Type::Borrow(_) => {
                return Err(refused("a stream, future or handle is no value here"));
            }
        })
    }

    /// How `ty` crosses the wire. Bytes of a `field` are one buffer.
    fn wire(&self, scope: Scope<'a>, ty: &Type, field: bool) -> Result<String, Error> {
        Ok(match ty {
            Type::Primitive(Primitive::Bytes) => byte_wire(field),
            Type::List(_) if bytes_adapter(ty) => byte_wire(field),
            Type::Primitive(primitive) => format!("t.{}", primitive.keyword().to_uppercase()),
            Type::Unit => "t.UNIT".to_string(),
            Type::Option(inner) => format!("t.Option({})", self.wire(scope, inner, field)?),
            Type::List(inner) => format!("t.List({})", self.wire(scope, inner, false)?),
            Type::Map(key, value) => format!(
                "t.Map({}, {})",
                self.wire(scope, key, false)?,
                self.wire(scope, value, false)?
            ),
            Type::Result(ok, error) => format!(
                "t.Result({}, {})",
                self.wire(scope, ok, false)?,
                self.wire(scope, error, false)?
            ),
            Type::Tuple(items) => {
                let items = items
                    .iter()
                    .map(|item| self.wire(scope, item, false))
                    .collect::<Result<Vec<_>, _>>()?;
                format!("t.Tuple({})", items.join(", "))
            }
            Type::Ref(reference) => {
                let (inner, def) = self.resolve(scope, reference)?;
                match &def.kind {
                    TypeDefKind::Newtype { inner: wrapped } => self.wire(inner, wrapped, false)?,
                    _ => self.names[&key(inner, def)].clone(),
                }
            }
            Type::Stream(_) | Type::Future(_) | Type::Own(_) | Type::Borrow(_) => {
                return Err(refused("a stream, future or handle is no value here"));
            }
        })
    }

    fn wire_field(&self, scope: Scope<'a>, field: &Field) -> Result<String, Error> {
        let mut out = format!(
            "t.Field({}, {}",
            quoted(&snake_case(&field.name)),
            self.wire(scope, &field.ty, true)?
        );
        if field.default.is_some() {
            match self.default(scope, field)? {
                Some(Default::Value(value)) => {
                    let _ = write!(out, ", default={value}");
                }
                Some(Default::Fresh(value)) => {
                    let _ = write!(out, ", default=lambda: {value}");
                }
                None => {}
            }
        }
        if field.omits_absent() {
            out.push_str(", omit=True");
        }
        out.push(')');
        Ok(out)
    }

    fn interface(
        &self,
        scope: Scope<'a>,
        kind: ServiceKind,
        identity: &[u8],
        functions: &[&Function],
        body: &mut String,
    ) -> Result<(), Error> {
        let identity = identity.iter().fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        });
        let _ = writeln!(
            body,
            "\n#: The contract, which a client and a service name to each other.\n\
             INTERFACE = t.Interface(\n    id={},\n    kind={},\n    contract=bytes.fromhex(\"{identity}\"),",
            quoted(&scope.iface.wire_id()),
            quoted(kind.as_str()),
        );
        let capability = scope
            .iface
            .capability
            .as_ref()
            .and_then(|name| scope.package.capability_id(name));
        if let Some(capability) = capability {
            let _ = writeln!(body, "    capability={},", quoted(capability));
        }
        body.push_str("    operations={\n");
        for function in functions {
            let params = function
                .params
                .iter()
                .map(|field| Ok(self.wire_field(scope, field)? + ", "))
                .collect::<Result<String, Error>>()?;
            let emits = match &function.emits {
                Some(emits) => format!(", emits={}", self.wire(scope, emits, false)?),
                None => String::new(),
            };
            let _ = writeln!(
                body,
                "        {}: t.Operation(params=({}), result={}{emits}),",
                quoted(&function.name),
                params.trim_end(),
                self.wire(scope, &function.result, false)?,
            );
        }
        body.push_str("    },\n)\n");
        Ok(())
    }

    fn client(
        &self,
        scope: Scope<'a>,
        functions: &[&Function],
        body: &mut String,
    ) -> Result<(), Error> {
        body.push_str("\n\nclass Client:\n");
        body.push_str("    \"\"\"Calls the plugin that provides this interface.\"\"\"\n\n");
        body.push_str(
            "    def __init__(self, call: Call, *, capability: str | None = None) -> None:\n        \
             self._call, self._capability = call, capability\n",
        );
        for function in functions {
            // An optional parameter may be left out; those after it are named.
            let mut named = false;
            let mut params = String::new();
            for field in &function.params {
                let optional = field.omits_absent();
                if optional && !named {
                    named = true;
                    params.push_str(", *");
                }
                let _ = write!(
                    params,
                    ", {}: {}{}",
                    attribute(&field.name),
                    self.annotation(scope, &field.ty)?,
                    if optional { " = None" } else { "" }
                );
            }
            if !named {
                params.push_str(", *");
            }
            let timeout = free("timeout", "call_timeout", function);
            let (method, result) = if function.emits.is_some() {
                ("stream", "Stream".to_string())
            } else {
                ("invoke", self.annotation(scope, &function.result)?)
            };
            let _ = writeln!(
                body,
                "\n    def {}(self{params}, {timeout}: float | None = None) -> {result}:",
                attribute(&function.name)
            );
            let mut docs = function.docs.clone();
            let mut note = |text: String| {
                if !docs.is_empty() {
                    docs.push(String::new());
                }
                docs.push(text);
            };
            if let Some(emits) = &function.emits {
                note(format!(
                    "Streams: {}. Its result: {}.",
                    self.annotation(scope, emits)?,
                    self.annotation(scope, &function.result)?
                ));
            }
            if let Type::Result(_, error) = &function.result {
                note(format!(
                    "Raises `Failed` with: {}.",
                    self.annotation(scope, error)?
                ));
            }
            docstring(&docs, "        ", body);
            let arguments: Vec<String> = function
                .params
                .iter()
                .map(|field| {
                    format!(
                        "{}: {}",
                        quoted(&snake_case(&field.name)),
                        attribute(&field.name)
                    )
                })
                .collect();
            let _ = writeln!(
                body,
                "        arguments = {{{}}}\n        \
                 return self._call.{method}(INTERFACE, {}, arguments, timeout={timeout}, capability=self._capability)",
                arguments.join(", "),
                quoted(&function.name)
            );
        }
        Ok(())
    }

    fn service(
        &self,
        scope: Scope<'a>,
        functions: &[&Function],
        body: &mut String,
    ) -> Result<(), Error> {
        body.push_str(
            "\n\nclass Service:\n    \"\"\"Derive from it and pass an instance to `Plugin.provide`.\"\"\"\n\n    \
             INTERFACE = INTERFACE\n",
        );
        for function in functions {
            let mut params = String::new();
            for field in &function.params {
                let _ = write!(
                    params,
                    ", {}: {}",
                    attribute(&field.name),
                    self.annotation(scope, &field.ty)?
                );
            }
            let mut result = self.annotation(scope, &function.result)?;
            if let Some(emits) = &function.emits {
                result = format!(
                    "Generator[{}, None, {result}]",
                    self.annotation(scope, emits)?
                );
            }
            let _ = writeln!(
                body,
                "\n    def {}(self, {}: Call{params}) -> {result}:",
                attribute(&function.name),
                free("call", "invocation", function),
            );
            docstring(&function.docs, "        ", body);
            body.push_str("        raise NotImplementedError\n");
        }
        Ok(())
    }
}

/// A default: an immutable value, or an expression to evaluate for each use.
enum Default {
    Value(String),
    Fresh(String),
}

impl Default {
    fn expression(self) -> String {
        match self {
            Self::Value(value) | Self::Fresh(value) => value,
        }
    }
}

fn byte_wire(field: bool) -> String {
    if field { "t.BYTES" } else { "t.BYTE_LIST" }.to_string()
}

/// `name` for a parameter of the generated method, unless `function` has one
/// called so.
fn free(name: &'static str, instead: &'static str, function: &Function) -> &'static str {
    let taken = function
        .params
        .iter()
        .any(|field| attribute(&field.name) == name);
    if taken { instead } else { name }
}

/// The Python name of a field, parameter or operation (`types.attribute`).
fn attribute(name: &str) -> String {
    let mut name = snake_case(name);
    if name == "self" || KEYWORDS.contains(&name.as_str()) {
        name.push('_');
    }
    name
}

/// The name of an enum case or a flag.
fn constant(name: &str) -> String {
    case_name(name).to_uppercase()
}

fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            ch if ch.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(ch));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn doc_text(docs: &[String], indent: &str) -> String {
    let lines: Vec<String> = docs
        .iter()
        .flat_map(|line| line.split('\n'))
        .map(|line| {
            line.trim()
                .replace('\\', "\\\\")
                .replace("\"\"\"", "\\\"\\\"\\\"")
        })
        .collect();
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| match (index, line.is_empty()) {
            (0, _) => line.clone(),
            (_, true) => "\n".to_string(),
            (_, false) => format!("\n{indent}{line}"),
        })
        .collect()
}

fn docstring(docs: &[String], indent: &str, body: &mut String) {
    if docs.is_empty() {
        return;
    }
    let text = doc_text(docs, indent);
    // A quote before the closing ones would end them early.
    let end = if text.contains('\n') || text.ends_with('"') {
        format!("\n{indent}")
    } else {
        String::new()
    };
    let _ = writeln!(body, "{indent}\"\"\"{text}{end}\"\"\"");
}

fn comment(docs: &[String], indent: &str, body: &mut String) {
    for line in docs.iter().flat_map(|line| line.split('\n')) {
        let _ = writeln!(body, "{}", format!("{indent}#: {}", line.trim()).trim_end());
    }
}
