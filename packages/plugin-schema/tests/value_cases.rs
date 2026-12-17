//! Variant value cases (`dot(point)`, Rust `Dot(Point)`): parsing,
//! validation, generated Rust, IR, contract identity and WIT lowering.

use bmux_plugin_schema::canonical::interface_contract;
use bmux_plugin_schema::codegen_rust::{ImportMap, emit, emit_types};
use bmux_plugin_schema::ir::{self, PackageSet, Primitive, Type, TypeDefKind};

const SHAPES: &str = r#"
plugin acme.shapes version 1;

capability R = acme.shapes.r;

@capability(R)
@interface-version(1)
interface shapes {
    record point { x: i32, y: i32 }

    variant shape {
        @default empty,
        dot(point),
        many(list<point>),
        maybe(point?),
        raw(bytes),
        nested(shape-error),
        sized { w: u32 },
    }

    variant shape-error { rejected { @secret token: string }, other(string) }

    @tag("kind")
    variant tagged { dot(point), sized { w: u32 } }

    @tag("t")
    @content("c")
    variant adjacent { count(u32), maybe(point?) }

    query draw(shape: shape, tagged: tagged, adjacent: adjacent) -> shape-error;
}
"#;

fn compile(source: &str) -> bmux_plugin_schema::ast::Schema {
    bmux_plugin_schema::compile(source).unwrap_or_else(|error| panic!("{error}"))
}

fn error(source: &str) -> String {
    bmux_plugin_schema::compile(source)
        .expect_err("schema should be refused")
        .to_string()
}

fn identity(source: &str) -> Vec<u8> {
    let schema = compile(source);
    interface_contract(&schema, &schema.interfaces[0], &ImportMap::new())
}

fn wrap(items: &str) -> String {
    format!("plugin acme.t version 1; interface t {{ record point {{ x: i32 }} {items} }}")
}

#[test]
fn value_cases_parse_and_lower_into_the_ir() {
    let schema = compile(SHAPES);
    let package = ir::lower(&schema);
    let TypeDefKind::Variant { cases, .. } = &package.interfaces[0].type_def("shape").unwrap().kind
    else {
        panic!("shape is a variant");
    };
    let dot = cases.iter().find(|case| case.name == "dot").unwrap();
    assert!(dot.fields.is_empty());
    assert!(matches!(&dot.value, Some(Type::Ref(reference)) if reference.name == "point"));
    let maybe = cases.iter().find(|case| case.name == "maybe").unwrap();
    assert!(matches!(&maybe.value, Some(Type::Option(_))));
    let raw = cases.iter().find(|case| case.name == "raw").unwrap();
    assert_eq!(raw.value, Some(Type::Primitive(Primitive::Bytes)));
    assert!(cases[0].is_unit() && !dot.is_unit());
    // The IR JSON of a case without a value is unchanged.
    let json = serde_json::to_string(&cases[0]).unwrap();
    assert!(!json.contains("value"), "{json}");
}

#[test]
fn generated_rust_is_a_newtype_variant() {
    let schema = compile(SHAPES);
    let rust = emit(&schema);
    for expected in [
        "Dot(Point),",
        "Many(Vec<Point>),",
        "Maybe(Option<Point>),",
        "Raw(#[serde(with = \"bmux_codec::serde_bytes_vec\")] Vec<u8>),",
        "Nested(ShapeError),",
        "Count(u32),",
        // A redacted `Debug` prints a value case as a tuple.
        "Self::Other(value) => f.debug_tuple(\"Other\").field(value).finish(),",
    ] {
        assert!(rust.contains(expected), "missing {expected:?}\n{rust}");
    }
    assert!(emit_types(&schema, &ImportMap::new()).contains("Dot(Point),"));
}

#[test]
fn value_cases_have_their_own_identity() {
    let base = "plugin acme.t version 1; capability R = acme.t.r; @capability(R) interface t { record point { x: i32 } variant shape { dot { point: point } } query get() -> shape; }";
    let value = base.replace("dot { point: point }", "dot(point)");
    assert!(!identity(&value).is_empty());
    assert_ne!(identity(base), identity(&value));
    assert_ne!(
        identity(&value),
        identity(&value.replace("dot(point)", "dot(point?)"))
    );
    assert_ne!(
        identity(&value),
        identity(&value.replace("variant shape", "@tag(\"t\") variant shape"))
    );
    // A variant without value cases keeps its bytes.
    let unit = "plugin acme.t version 1; capability R = acme.t.r; @capability(R) interface t { variant shape { a, b { n: u32 } } query get() -> shape; }";
    assert_eq!(
        identity(unit),
        identity(&unit.replace("b { n: u32 }", "b {n:u32}"))
    );
}

#[test]
fn wit_lowers_a_value_case_to_its_type() {
    let schema = compile(SHAPES);
    let package = ir::lower(&schema);
    let mut set = PackageSet::new();
    set.insert(package.clone());
    let source = bmux_plugin_schema::wit::emit(&set, &package).expect("WIT");
    let mut resolve = wit_parser::Resolve::new();
    resolve
        .push_source("shapes.wit", &source)
        .unwrap_or_else(|error| panic!("{error:?}\n{source}"));
    for expected in [
        "dot(point),",
        "many(list<point>),",
        "maybe(option<point>),",
        "raw(list<u8>),",
    ] {
        assert!(source.contains(expected), "missing {expected:?}\n{source}");
    }
}

#[test]
fn parsing_and_validation_refuse_what_cannot_be_a_value_case() {
    for (items, expected) in [
        (
            "variant v { @default dot(point) }",
            "@default is only allowed on unit cases",
        ),
        ("variant v { dot() }", "expected"),
        ("variant v { dot(point, point) }", "expected `)`"),
        ("variant v { dot(missing) }", "unknown type `missing`"),
        ("variant v { a, neg(v) }", "cycle"),
        (
            "@tag(\"kind\") variant v { count(u32) }",
            "carries a value that is not a record",
        ),
        (
            "@tag(\"kind\") variant v { dot(point?) }",
            "carries a value that is not a record",
        ),
        (
            "variant inner { a } @tag(\"kind\") variant v { dot(inner) }",
            "carries a value that is not a record",
        ),
        (
            "record tagged { kind: string } @tag(\"kind\") variant v { dot(tagged) }",
            "shadows the tag `kind`",
        ),
        (
            "variant ext { p(point) } record holder { e: ext } @tag(\"kind\") variant v { dot(holder) }",
            "externally tagged variant `ext` with payload cases",
        ),
        (
            "variant v { a, dot(point) } record r { @default(dot) value: v }",
            "not a case of the field's enum, or a unit case of its variant",
        ),
    ] {
        let message = error(&wrap(items));
        assert!(message.contains(expected), "{items}: {message}");
    }
    // Recursion through a container is fine, as for fields.
    compile(&wrap("variant v { a, all(list<v>) }"));
    // Adjacent tagging takes any value.
    compile(&wrap(
        "@tag(\"t\") @content(\"c\") variant v { n(u32), p(point?) }",
    ));
}
