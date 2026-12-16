//! The `u128` primitive: parsing, validation, generated Rust, IR, contract
//! identity, WIT lowering and the JSON bridge's wire form.

use bmux_plugin_schema::canonical::interface_contract;
use bmux_plugin_schema::codegen_rust::{ImportMap, emit, emit_types};
use bmux_plugin_schema::ir::{self, PackageSet, Primitive, Type, TypeDefKind};

const WIDE: &str = r#"
plugin acme.wide version 1;

capability R = acme.wide.r;

@capability(R)
@interface-version(1)
interface wide {
    record sample {
        total: u128,
        parts: list<u128>,
        by-id: map<u128, string>,
        peak: u128?,
        @default(7) floor: u128,
        @default spare: u128,
    }

    query get(at: u128) -> u128;
    query sample() -> sample;
}
"#;

fn identity(source: &str) -> Vec<u8> {
    let schema = bmux_plugin_schema::compile(source).unwrap_or_else(|error| panic!("{error}"));
    interface_contract(&schema, &schema.interfaces[0], &ImportMap::new())
}

#[test]
fn u128_parses_lowers_and_is_a_map_key() {
    let schema = bmux_plugin_schema::compile(WIDE).unwrap_or_else(|error| panic!("{error}"));
    let package = ir::lower(&schema);
    let TypeDefKind::Record { fields, .. } =
        &package.interfaces[0].type_def("sample").unwrap().kind
    else {
        panic!("sample is a record");
    };
    assert_eq!(fields[0].ty, Type::Primitive(Primitive::U128));
    assert_eq!(Primitive::from_keyword("u128"), Some(Primitive::U128));
    assert_eq!(Primitive::U128.keyword(), "u128");
    assert!(Primitive::U128.is_valid_map_key());
}

#[test]
fn u128_is_its_own_identity() {
    let source = "plugin acme.t version 1; capability R = acme.t.r; @capability(R) interface t { query get() -> u64; }";
    assert_ne!(identity(source), identity(&source.replace("u64", "u128")));
    assert!(!identity(WIDE).is_empty());
}

#[test]
fn generated_rust_names_the_decimal_string_type() {
    let schema = bmux_plugin_schema::compile(WIDE).unwrap();
    let rust = emit(&schema);
    for expected in [
        "pub total: ::bmux_plugin_sdk::U128,",
        "pub parts: Vec<::bmux_plugin_sdk::U128>,",
        "pub by_id: ::std::collections::BTreeMap<::bmux_plugin_sdk::U128, String>,",
        "pub peak: Option<::bmux_plugin_sdk::U128>,",
        "fn __bpdl_default_sample_floor() -> ::bmux_plugin_sdk::U128 {\n        ::bmux_plugin_sdk::U128::new(7)",
    ] {
        assert!(rust.contains(expected), "missing {expected:?}\n{rust}");
    }
    // `U128` is `Eq`, so records holding it stay `Eq`.
    assert!(
        rust.contains("#[derive(Debug, Clone, PartialEq, Eq, ::serde::Serialize, ::serde::Deserialize)]\n    pub struct Sample"),
        "{rust}"
    );
    // The data-types-only emission names it without the plugin SDK.
    let types = emit_types(&schema, &ImportMap::new());
    assert!(types.contains("pub total: ::bmux_codec::U128,"), "{types}");
    assert!(types.contains("::bmux_codec::U128::new(7)"), "{types}");
    assert!(!types.contains("bmux_plugin_sdk"), "{types}");
}

#[test]
fn wit_lowers_u128_to_its_halves() {
    let schema = bmux_plugin_schema::compile(WIDE).unwrap();
    let package = ir::lower(&schema);
    let mut set = PackageSet::new();
    set.insert(package.clone());
    let source = bmux_plugin_schema::wit::emit(&set, &package).expect("WIT");
    let mut resolve = wit_parser::Resolve::new();
    resolve
        .push_source("wide.wit", &source)
        .unwrap_or_else(|error| panic!("{error:?}\n{source}"));
    assert!(source.contains("total: tuple<u64, u64>,"), "{source}");
}

#[test]
fn validation_bounds_u128_defaults_like_other_integers() {
    // A literal fits when it is a non-negative integer (BPDL integer
    // literals are at most `u64::MAX`).
    let source = |default: &str| {
        format!(
            "plugin acme.t version 1; interface t {{ record r {{ @default({default}) n: u128 }} }}"
        )
    };
    assert!(bmux_plugin_schema::compile(&source("18446744073709551615")).is_ok());
    assert!(bmux_plugin_schema::compile(&source("\"7\"")).is_err());
    assert!(bmux_plugin_schema::compile(&source("true")).is_err());
}
