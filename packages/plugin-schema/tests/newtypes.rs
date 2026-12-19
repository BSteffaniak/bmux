//! `newtype` declarations: parsing, validation, lowering, contract identity,
//! WIT, Rust codegen, imports across schemas and the JSON bridge.

use std::collections::BTreeMap;

use bmux_plugin_schema::codegen_rust::{ImportInfo, ImportMap};
use bmux_plugin_schema::ir::{self, Item, PackageSet, Primitive, Type, TypeDefKind};
use bmux_plugin_schema::json_bridge::ServiceSchema;

const IDS: &str = r"
plugin acme.runs version 1;

capability READ = acme.runs.read;

interface types {
    /// Identifies one run.
    newtype run-id = string;
    newtype task-id = u64;
    newtype ratio = f64;
    newtype payload = json;

    record run {
        id: run-id,
        task: task-id,
        @default(7) retries: task-id,
        @default(42) fallback: task-id?,
        @default(1) ratio: ratio,
        @default data: payload,
        parent: run-id?,
        tasks: map<task-id, run-id>,
        name: string,
    }
}

@capability(READ)
interface runs {
    query get(id: types.run-id) -> types.run?;
    query by-task(tasks: map<types.task-id, types.run-id>) -> list<types.run-id>;
}
";

fn identity_of(source: &str) -> Vec<u8> {
    let schema = bmux_plugin_schema::compile(source).expect("schema compiles");
    let package = ir::lower(&schema);
    let mut set = PackageSet::new();
    set.insert(package.clone());
    let iface = package
        .interfaces
        .iter()
        .find(|iface| iface.capability.is_some())
        .expect("service interface");
    bmux_plugin_schema::canonical::interface_identity(&set, &package, iface)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn rejected(source: &str) -> String {
    bmux_plugin_schema::compile(source)
        .expect_err("schema must be rejected")
        .to_string()
}

#[test]
fn newtypes_parse_and_lower_as_named_types() {
    let schema = bmux_plugin_schema::compile(IDS).expect("schema compiles");
    let package = ir::lower(&schema);
    let types = &package.interfaces[0];
    let run_id = types.type_def("run-id").expect("run-id");
    assert_eq!(run_id.docs, ["Identifies one run."]);
    assert_eq!(
        run_id.kind,
        TypeDefKind::Newtype {
            inner: Type::Primitive(Primitive::String)
        }
    );
    assert!(matches!(
        types.items.get(1),
        Some(Item::Type(def)) if def.kind == TypeDefKind::Newtype { inner: Type::Primitive(Primitive::U64) }
    ));
}

const SIMPLE: &str = r"
plugin acme.ids version 1;
capability READ = acme.ids.read;
interface types {
    newtype run-id = string;
    record run { id: run-id, name: string }
}
@capability(READ)
interface runs { query get(id: types.run-id) -> types.run; }
";

/// A newtype is its own named definition in contract identity: replacing a
/// primitive with a newtype, renaming a newtype or changing its inner type
/// all change identity, as the same edits to a record would.
#[test]
fn newtypes_are_named_in_contract_identity() {
    let base = identity_of(SIMPLE);
    assert_eq!(base.len(), 32);
    // Pinned: the canonical bytes of a newtype (item tag 12, name, inner)
    // never change once released.
    assert_eq!(
        hex(&base),
        "08d7b85b54833629cb8d72f016929681ab468f05fd2aef7c81c8dc4ba3ba1a47",
        "newtype contract identity changed"
    );
    let plain = SIMPLE
        .replace("    newtype run-id = string;\n", "")
        .replace("id: run-id", "id: string")
        .replace("id: types.run-id", "id: string");
    assert_ne!(base, identity_of(&plain), "a newtype is not its inner type");
    assert_ne!(
        base,
        identity_of(&SIMPLE.replace("run-id", "job-id")),
        "renaming a newtype changes identity"
    );
    assert_ne!(
        base,
        identity_of(&SIMPLE.replace("newtype run-id = string;", "newtype run-id = uuid;")),
        "changing the inner type changes identity"
    );
    // Documentation stays metadata.
    assert_eq!(
        base,
        identity_of(&SIMPLE.replace(
            "    newtype run-id",
            "    /// Documented.\n    newtype run-id"
        ))
    );
}

#[test]
fn invalid_newtypes_are_rejected() {
    let wrap = |declaration: &str| {
        format!("plugin p version 1; interface t {{ {declaration} record r {{ k: k }} }}")
    };
    assert!(rejected(&wrap("newtype k = list<string>;")).contains("must wrap a primitive"));
    assert!(rejected(&wrap("record o { a: u8 } newtype k = o;")).contains("must wrap a primitive"));
    assert!(rejected(&wrap("newtype k = string?;")).contains("must wrap a primitive"));
    assert!(rejected(&wrap("newtype k = bytes;")).contains("wraps `bytes`"));
    assert!(rejected(&wrap("newtype k = string; newtype k = u8;")).contains("duplicate type"));
    assert!(rejected(&wrap("@strict newtype k = string;")).contains("unknown annotation"));
    assert!(rejected("plugin p version 1; interface t { newtype k = string }").contains("`;`"));
    // Map keys: a newtype of a key primitive only.
    let keyed = |inner: &str| {
        format!(
            "plugin p version 1; interface t {{ newtype k = {inner}; record r {{ m: map<k, u8> }} }}"
        )
    };
    bmux_plugin_schema::compile(&keyed("string")).expect("string newtype key");
    bmux_plugin_schema::compile(&keyed("uuid")).expect("uuid newtype key");
    bmux_plugin_schema::compile(&keyed("i64")).expect("integer newtype key");
    assert!(rejected(&keyed("bool")).contains("not a valid map key"));
    assert!(rejected(&keyed("f64")).contains("not a valid map key"));
    assert!(
        rejected(
            "plugin p version 1; interface t { record k { a: u8 } record r { m: map<k, u8> } }"
        )
        .contains("map key must be a primitive type or a newtype")
    );
    // Defaults follow the inner type.
    let defaulted = |inner: &str, literal: &str| {
        format!(
            "plugin p version 1; interface t {{ newtype k = {inner}; record r {{ @default({literal}) f: k }} }}"
        )
    };
    bmux_plugin_schema::compile(&defaulted("u8", "255")).expect("fits");
    bmux_plugin_schema::compile(&defaulted("string", "\"x\"")).expect("fits");
    assert!(rejected(&defaulted("u8", "256")).contains("256 is not a `u8`"));
    assert!(rejected(&defaulted("string", "true")).contains("does not fit"));
    bmux_plugin_schema::compile(
        "plugin p version 1; interface t { newtype k = string; record r { @default f: k } }",
    )
    .expect("a newtype has its inner type's default");
}

#[test]
fn newtype_stays_usable_as_a_name() {
    let schema = bmux_plugin_schema::compile(
        "plugin p version 1; interface newtype { record newtype { newtype: u32 } }",
    )
    .expect("`newtype` is a contextual keyword");
    assert_eq!(schema.interfaces[0].name, "newtype");
}

#[test]
fn newtypes_lower_to_wit_type_aliases() {
    let schema = bmux_plugin_schema::compile(SIMPLE).expect("schema compiles");
    let package = ir::lower(&schema);
    let mut set = PackageSet::new();
    set.insert(package.clone());
    let source = bmux_plugin_schema::wit::emit(&set, &package).expect("WIT");
    let mut resolve = wit_parser::Resolve::new();
    resolve
        .push_source("ids.wit", &source)
        .unwrap_or_else(|error| panic!("{error:?}\n{source}"));
    assert!(source.contains("type run-id = string;"), "{source}");
    assert!(source.contains("get: func(id: run-id) -> run;"), "{source}");
}

#[test]
fn rust_codegen_emits_transparent_tuple_structs() {
    let schema = bmux_plugin_schema::compile(IDS).expect("schema compiles");
    let rust = bmux_plugin_schema::codegen_rust::emit(&schema);
    for expected in [
        "#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, ::serde::Serialize, ::serde::Deserialize)]\n    #[serde(transparent)]\n    pub struct RunId(pub String);",
        "#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, ::serde::Serialize, ::serde::Deserialize)]\n    #[serde(transparent)]\n    pub struct TaskId(pub u64);",
        "#[derive(Debug, Clone, Copy, Default, PartialEq, PartialOrd, ::serde::Serialize, ::serde::Deserialize)]\n    #[serde(transparent)]\n    pub struct Ratio(pub f64);",
        "#[derive(Debug, Clone, Default, PartialEq, Eq, ::serde::Serialize, ::serde::Deserialize)]\n    #[serde(transparent)]\n    pub struct Payload(pub ::bmux_plugin_sdk::JsonValue);",
        "pub fn as_str(&self) -> &str",
        "impl ::core::borrow::Borrow<str> for RunId",
        "impl ::core::convert::From<RunId> for String",
        "pub const fn get(self) -> u64",
        "impl ::core::fmt::Display for TaskId",
        // Literal defaults wrap the inner literal.
        "TaskId(7)",
        "::core::option::Option::Some(TaskId(42))",
        "Ratio(1.0)",
    ] {
        assert!(rust.contains(expected), "missing `{expected}` in\n{rust}");
    }
    // A record holding a float newtype cannot derive `Eq`.
    assert!(
        rust.contains(
            "#[derive(Debug, Clone, PartialEq, ::serde::Serialize, ::serde::Deserialize)]\n    pub struct Run {"
        ),
        "{rust}"
    );
    // A lenient record lets a newtype field be absent, as its primitive.
    assert!(
        rust.contains("        #[serde(default)]\n        pub task: TaskId,"),
        "{rust}"
    );
}

const SHARED: &str = r"
plugin acme.shared version 1;
interface ids {
    newtype owner-id = string;
    newtype stamp = u64;
}
";

const CONSUMER: &str = r"
plugin acme.consumer version 1;
import shared = acme.shared;
capability READ = acme.consumer.read;
interface types {
    record lease {
        owner: shared.owner-id,
        @default(3) at: shared.stamp,
        by-owner: map<shared.owner-id, shared.stamp>,
    }
}
@capability(READ)
interface leases { query get(owner: shared.owner-id) -> types.lease; }
";

#[test]
fn newtypes_import_across_schemas() {
    let shared = bmux_plugin_schema::compile(SHARED).expect("shared schema");
    let mut imports = BTreeMap::new();
    imports.insert("shared".to_string(), shared.clone());
    let consumer =
        bmux_plugin_schema::compile_with_imports(CONSUMER, &imports).expect("consumer compiles");
    assert!(
        bmux_plugin_schema::compile_with_imports(
            &CONSUMER.replace("map<shared.owner-id", "map<shared.missing"),
            &imports,
        )
        .is_err()
    );
    let mut map = ImportMap::new();
    map.insert(
        "shared".to_string(),
        ImportInfo {
            crate_path: "::acme_shared".to_string(),
            schema: shared.clone(),
        },
    );
    let rust = bmux_plugin_schema::codegen_rust::emit_with_imports(&consumer, &map);
    for expected in [
        "pub owner: ::acme_shared::ids::OwnerId,",
        "::acme_shared::ids::Stamp(3)",
        "::std::collections::BTreeMap<::acme_shared::ids::OwnerId, ::acme_shared::ids::Stamp>",
        "        #[serde(default)]\n        pub by_owner:",
    ] {
        assert!(rust.contains(expected), "missing `{expected}` in\n{rust}");
    }

    // Identity reaches the imported newtype: changing it upstream changes
    // the consumer's contract.
    let identity = |shared_source: &str| {
        let shared = bmux_plugin_schema::compile(shared_source).unwrap();
        let mut set = PackageSet::new();
        set.insert(ir::lower(&shared));
        let package = ir::lower(&consumer);
        bmux_plugin_schema::canonical::interface_identity(&set, &package, &package.interfaces[1])
    };
    let base = identity(SHARED);
    assert_eq!(base.len(), 32);
    assert_ne!(
        base,
        identity(&SHARED.replace("stamp = u64", "stamp = u32"))
    );
}

/// The JSON bridge carries a newtype exactly as its inner primitive: the
/// payload a contract with newtypes encodes is byte-for-byte the payload of
/// the same contract written with primitives.
#[test]
fn json_bridge_carries_newtypes_as_their_inner_type() {
    let bridge = |source: &str| {
        let schema = bmux_plugin_schema::compile(source).expect("schema compiles");
        let package = ir::lower(&schema);
        let mut set = PackageSet::new();
        set.insert(package.clone());
        ServiceSchema::new(&set, &package, &package.interfaces[1])
    };
    let source = r"
plugin acme.ids version 1;
capability READ = acme.ids.read;
interface types {
    newtype run-id = string;
    newtype task-id = u64;
    record run { id: run-id, task: task-id, tasks: map<task-id, run-id>, @default(9) retries: task-id }
}
@capability(READ)
interface runs { query get(id: types.run-id, run: types.run) -> types.run; }
";
    let plain = source
        .replace("    newtype run-id = string;\n", "")
        .replace("    newtype task-id = u64;\n", "")
        .replace("types.run-id", "string")
        .replace("task-id", "u64")
        .replace("run-id", "string");
    let typed = bridge(source);
    let untyped = bridge(&plain);
    assert_eq!(typed.identity().len(), 32);
    let request = serde_json::json!({
        "id": "r1",
        "run": { "id": "r1", "task": 4, "tasks": { "5": "r2" } }
    });
    let bytes = typed.encode_request("get", &request).expect("encode");
    assert_eq!(
        bytes,
        untyped.encode_request("get", &request).expect("encode")
    );
    // A lenient record fills an absent newtype field with its default, and
    // an explicit `@default` with its literal.
    let sparse = serde_json::json!({ "id": "r1", "run": { "id": "r1" } });
    assert_eq!(
        typed.encode_request("get", &sparse).expect("encode"),
        untyped.encode_request("get", &sparse).expect("encode")
    );
    let wrong = serde_json::json!({ "id": 5, "run": { "id": "r1" } });
    assert!(typed.encode_request("get", &wrong).is_err());

    let run = serde_json::json!({ "id": "r3", "task": 1, "tasks": { "2": "r4" }, "retries": 2 });
    let payload = bmux_codec::to_typed_vec(&run_value(&run)).expect("payload");
    assert_eq!(
        typed.decode_response("get", &payload).expect("decode"),
        untyped.decode_response("get", &payload).expect("decode")
    );
}

#[derive(serde::Serialize)]
struct Run {
    id: String,
    task: u64,
    tasks: BTreeMap<u64, String>,
    retries: u64,
}

fn run_value(value: &serde_json::Value) -> Run {
    Run {
        id: value["id"].as_str().unwrap().to_owned(),
        task: value["task"].as_u64().unwrap(),
        tasks: value["tasks"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| (key.parse().unwrap(), value.as_str().unwrap().to_owned()))
            .collect(),
        retries: value["retries"].as_u64().unwrap(),
    }
}
