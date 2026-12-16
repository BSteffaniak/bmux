//! Wire attributes: `@strict` records and variants, field `@default`s, the
//! `json` primitive and `@tag`/`@content` variant tagging, and the
//! representation-only `@boxed` field attribute. Parsing, validation,
//! generated Rust, IR, contract identity and WIT lowering.

use bmux_plugin_schema::canonical::interface_contract;
use bmux_plugin_schema::codegen_rust::{ImportMap, emit};
use bmux_plugin_schema::ir::{self, FieldDefault, Literal, PackageSet, Tagging, TypeDefKind};

const NOTES: &str = r#"
plugin acme.notes version 1;

capability WRITE = acme.notes.write;

@capability(WRITE)
@interface-version(1)
interface notes {
    @strict
    @tag("kind")
    variant anchor {
        @default current,
        at { value: u64 },
        span { from: u64, to: u64, @default(1) step: u64 },
    }

    enum level { low, @default mid, high }

    @strict
    record note {
        text: string,
        @default anchor: anchor,
        @default meta: json,
        @default(["counter"]) labels: list<string>,
        @default(high) level: level,
        @default("x") mark: char,
        author: string?,
    }

    record options {
        @default(5) retries: u8,
        @default verbose: bool,
    }

    @tag("status")
    @content("detail")
    variant filed {
        stored { id: u64, note: note },
        rejected { reason: string },
    }

    command annotate(note: note, options: options) -> filed;
}
"#;

fn identity(source: &str) -> Vec<u8> {
    let schema = bmux_plugin_schema::compile(source).unwrap_or_else(|error| panic!("{error}"));
    interface_contract(&schema, &schema.interfaces[0], &ImportMap::new())
}

fn error(source: &str) -> String {
    bmux_plugin_schema::compile(source)
        .expect_err("schema should be refused")
        .to_string()
}

fn wrap(items: &str) -> String {
    format!(
        "plugin acme.t version 1; capability W = acme.t.w; @capability(W) interface t {{ {items} command run(x: holder) -> unit; }}"
    )
}

#[test]
fn attributes_lower_into_the_ir() {
    let schema = bmux_plugin_schema::compile(NOTES).unwrap();
    let package = ir::lower(&schema);
    let iface = &package.interfaces[0];
    let TypeDefKind::Record { fields, strict } = &iface.type_def("note").unwrap().kind else {
        panic!("note is a record");
    };
    assert!(strict);
    assert_eq!(fields[0].default, None);
    assert_eq!(fields[1].default, Some(FieldDefault::Type));
    assert_eq!(fields[2].ty, ir::Type::Primitive(ir::Primitive::Json));
    assert_eq!(
        fields[3].default,
        Some(FieldDefault::Value(Literal::List(vec![Literal::String(
            "counter".into()
        )])))
    );
    let TypeDefKind::Variant {
        strict, tagging, ..
    } = &iface.type_def("anchor").unwrap().kind
    else {
        panic!("anchor is a variant");
    };
    assert!(strict);
    assert_eq!(tagging, &Some(Tagging::Internal { tag: "kind".into() }));
    let TypeDefKind::Variant { tagging, .. } = &iface.type_def("filed").unwrap().kind else {
        panic!("filed is a variant");
    };
    assert_eq!(
        tagging,
        &Some(Tagging::Adjacent {
            tag: "status".into(),
            content: "detail".into()
        })
    );
}

#[test]
fn generated_rust_carries_the_serde_representation() {
    let rust = emit(&bmux_plugin_schema::compile(NOTES).unwrap());
    let note = &rust[rust.find("pub struct Note").unwrap() - 200..];
    assert!(
        note.contains("#[serde(deny_unknown_fields)]\n    pub struct Note"),
        "{note}"
    );
    // Strict: only explicit defaults; the required string has none.
    assert!(note.contains("pub text: String"), "{note}");
    assert!(!note[..note.find("pub text").unwrap()].ends_with("#[serde(default)]\n        "));
    assert!(
        rust.contains("pub meta: ::bmux_plugin_sdk::JsonValue"),
        "{rust}"
    );
    assert!(
        rust.contains(
            "#[serde(default = \"__bpdl_default_note_labels\")]\n        pub labels: Vec<String>"
        ),
        "{rust}"
    );
    assert!(rust.contains("fn __bpdl_default_note_labels() -> Vec<String>"));
    assert!(rust.contains("::std::vec![::std::string::String::from(\"counter\")]"));
    assert!(rust.contains("fn __bpdl_default_note_level() -> Level {\n        Level::High"));
    assert!(rust.contains("fn __bpdl_default_note_mark() -> char {\n        'x'"));
    assert!(rust.contains("#[serde(tag = \"kind\")]\n    #[serde(deny_unknown_fields)]"));
    assert!(rust.contains("#[serde(default = \"__bpdl_default_anchor_span_step\")]"));
    assert!(rust.contains("#[serde(tag = \"status\", content = \"detail\")]"));
    // Every field defaulted: a generated `Default`; otherwise none.
    assert!(rust.contains("impl ::core::default::Default for Options"));
    assert!(rust.contains("retries: __bpdl_default_options_retries(),"));
    assert!(!rust.contains("impl ::core::default::Default for Note"));
    // Lenient records keep the implicit defaults.
    let options = &rust[rust.find("pub struct Options").unwrap()..];
    assert!(options.contains("#[serde(default)]\n        pub verbose: bool"));
}

#[test]
fn unattributed_types_keep_their_identity_and_attributes_change_it() {
    let base = "plugin acme.t version 1; capability R = acme.t.r; @capability(R) @interface-version(1) interface t { record row { n: u32, tags: list<string> } variant shape { a, b { n: u32 } } query get(s: shape) -> row; }";
    let first = identity(base);
    assert_eq!(first.len(), 32);
    let variants = [
        base.replace("record row", "@strict record row"),
        base.replace("n: u32, tags", "@default n: u32, tags"),
        base.replace("n: u32, tags", "@default(2) n: u32, tags"),
        base.replace("n: u32, tags", "@default(3) n: u32, tags"),
        base.replace("variant shape", "@strict variant shape"),
        base.replace("variant shape", "@tag(\"kind\") variant shape"),
        base.replace("variant shape", "@tag(\"type\") variant shape"),
        base.replace(
            "variant shape",
            "@tag(\"kind\") @content(\"data\") variant shape",
        ),
        base.replace("b { n: u32 }", "b { @default n: u32 }"),
        base.replace("tags: list<string>", "tags: list<json>"),
        base.replace("tags: list<string>", "tags: json"),
    ];
    let mut seen = vec![first.clone()];
    for source in &variants {
        let digest = identity(source);
        assert_eq!(digest.len(), 32, "{source}");
        assert!(!seen.contains(&digest), "identity collides: {source}");
        seen.push(digest);
    }
    // Attributes on a type the interface does not reach change nothing.
    let unreachable = base.replace(
        "query get",
        "@strict @tag(\"k\") variant other { x { @default n: json } } query get",
    );
    assert_eq!(identity(&unreachable), first);
}

#[test]
fn validation_refuses_what_cannot_decode() {
    for (items, expected) in [
        (
            "record inner { n: u32 } record holder { @default i: inner }",
            "has a type without a default",
        ),
        (
            "variant v { a { n: u32 } } record holder { @default v: v }",
            "has a type without a default",
        ),
        (
            "record holder { @default r: result<u32, string> }",
            "has a type without a default",
        ),
        ("record holder { @default(300) n: u8 }", "300 is not a `u8`"),
        (
            "record holder { @default(\"x\") n: u32 }",
            "does not fit the field's type",
        ),
        (
            "record holder { @default(\"xy\") c: char }",
            "one character",
        ),
        (
            "enum e { a } record holder { @default(b) e: e }",
            "is not a case",
        ),
        (
            "record holder { @default(1) j: json }",
            "`json` takes `@default` (`null`), not a literal",
        ),
        (
            "@tag(\"kind\") variant v { a { kind: string } } record holder { v: v }",
            "shadows the tag `kind`",
        ),
        (
            "variant inner { x { n: u32 } } @tag(\"kind\") variant v { a { i: inner } } record holder { v: v }",
            "externally tagged variant `inner`",
        ),
        (
            "@tag(\"kind\") variant v { a { r: list<result<u32, string>> } } record holder { v: v }",
            "a `result`",
        ),
    ] {
        let message = error(&wrap(items));
        assert!(message.contains(expected), "{items}: {message}");
    }
    // Defaults that do resolve, and internal payloads that buffer.
    for items in [
        "record inner { @default n: u32 } record holder { @default i: inner }",
        "variant v { @default a, b { n: u32 } } record holder { @default v: v, @default(a) w: v }",
        "flags f { a } record holder { @default f: f, @default(7) x: f64, @default([1, 2]) l: list<u16>?, @default(true) b: bool? }",
        "variant inner { x, y } @tag(\"t\") variant nested { p { n: u8 } } @tag(\"kind\") variant v { a { i: inner, n: nested, m: map<string, json>, o: tuple<u8, bytes>? } } record holder { v: v }",
        "variant inner { x { n: u32 } } @tag(\"kind\") @content(\"c\") variant v { a { i: inner, kind: string } } record holder { v: v }",
    ] {
        bmux_plugin_schema::compile(&wrap(items))
            .unwrap_or_else(|error| panic!("{items}: {error}"));
    }
    // Only record and variant case fields take a default.
    let message =
        error("plugin acme.t version 1; extension-point p version 1 { data { @default n: u32 } }");
    assert!(
        message.contains("extension point data take no default"),
        "{message}"
    );
}

#[test]
fn parsing_refuses_misplaced_attributes() {
    let base = "plugin acme.t version 1; interface t { ITEM }";
    for (item, expected) in [
        (
            "@strict enum e { a }",
            "unknown annotation `@strict` on an enum",
        ),
        (
            "@tag(\"k\") record r { n: u32 }",
            "unknown annotation `@tag` on a record",
        ),
        ("@content(\"c\") variant v { a }", "needs `@tag`"),
        (
            "@tag(\"k\") @content(\"k\") variant v { a }",
            "must name different fields",
        ),
        ("@tag(kind) variant v { a }", "non-empty string argument"),
        ("@strict @strict record r { n: u32 }", "duplicate `@strict`"),
        (
            "record r { @default @default n: u32 }",
            "duplicate `@default`",
        ),
        (
            "record r { @frozen n: u32 }",
            "unknown field annotation `@frozen`",
        ),
    ] {
        let message = error(&base.replace("ITEM", item));
        assert!(message.contains(expected), "{item}: {message}");
    }
}

#[test]
fn wit_lowers_json_to_text_and_documents_the_attributes() {
    let schema = bmux_plugin_schema::compile(NOTES).unwrap();
    let package = ir::lower(&schema);
    let mut set = PackageSet::new();
    set.insert(package.clone());
    let source = bmux_plugin_schema::wit::emit(&set, &package).expect("WIT");
    let mut resolve = wit_parser::Resolve::new();
    resolve
        .push_source("notes.wit", &source)
        .unwrap_or_else(|error| panic!("{error:?}\n{source}"));
    for expected in [
        "meta: string,",
        "/// `json` values are carried as JSON text.",
        "/// Strict: self-describing encodings refuse unknown fields.",
        "/// Self-describing encodings tag cases internally by field `kind`.",
        "/// Self-describing encodings tag cases by field `status`, payload in `detail`.",
        "/// Defaults to `[\"counter\"]` when absent.",
        "/// Defaults to its type's default when absent.",
    ] {
        assert!(source.contains(expected), "missing {expected:?}\n{source}");
    }
}

const BOXED: &str = r#"
plugin acme.boxed version 1;

capability W = acme.boxed.w;

@capability(W)
@interface-version(1)
interface t {
    enum level { low, @default mid }

    record detail { code: u32, message: string }

    record report {
        @boxed detail: detail,
        @boxed cause: detail?,
        @boxed @default(mid) level: level,
        @default(7) @boxed retries: u8?,
        @boxed pair: tuple<u8, string>,
        @boxed @secret token: uuid,
    }

    variant failure {
        @default unknown,
        rejected { @boxed detail: detail, @boxed context: detail?, reason: string },
    }

    command run(report: report) -> failure;
}
"#;

#[test]
fn boxed_fields_change_the_rust_type_only() {
    let schema = bmux_plugin_schema::compile(BOXED).unwrap();
    let rust = emit(&schema);
    for expected in [
        "pub detail: ::std::boxed::Box<Detail>,",
        "pub cause: Option<::std::boxed::Box<Detail>>,",
        "pub level: ::std::boxed::Box<Level>,",
        "pub retries: Option<::std::boxed::Box<u8>>,",
        "pub pair: ::std::boxed::Box<(u8, String)>,",
        "pub token: ::std::boxed::Box<::switchy_uuid::Uuid>,",
        "fn __bpdl_default_report_level() -> ::std::boxed::Box<Level> {\n        ::std::boxed::Box::new(Level::Mid)",
        "fn __bpdl_default_report_retries() -> Option<::std::boxed::Box<u8>> {\n        ::core::option::Option::Some(::std::boxed::Box::new(7))",
        "detail: ::std::boxed::Box<Detail>,\n",
        "context: Option<::std::boxed::Box<Detail>>,\n",
        "debug.field(\"token\", &\"[REDACTED]\");",
    ] {
        assert!(rust.contains(expected), "missing {expected}\n{rust}");
    }
    // Operation parameters keep their plain types.
    assert!(rust.contains("pub report: super::Report,"), "{rust}");

    // The wire is unchanged: identity, payload schemas and the wire IR the
    // JSON bridge carries are the unboxed ones.
    let plain = BOXED.replace("@boxed ", "");
    assert_eq!(identity(BOXED), identity(&plain));
    let plain_schema = bmux_plugin_schema::compile(&plain).unwrap();
    assert_eq!(
        bmux_plugin_schema::canonical::interface_payload_schemas(
            &schema,
            &schema.interfaces[0],
            &ImportMap::new()
        ),
        bmux_plugin_schema::canonical::interface_payload_schemas(
            &plain_schema,
            &plain_schema.interfaces[0],
            &ImportMap::new()
        ),
    );

    let package = ir::lower(&schema);
    let TypeDefKind::Record { fields, .. } =
        &package.interfaces[0].type_def("report").unwrap().kind
    else {
        panic!("report is a record");
    };
    assert!(fields.iter().all(|field| field.boxed));
    assert_eq!(
        fields[2].default,
        Some(FieldDefault::Value(Literal::Case("mid".into())))
    );
    let mut set = PackageSet::new();
    set.insert(package.clone());
    let wit = bmux_plugin_schema::wit::emit(&set, &package).expect("WIT");
    assert!(
        wit.contains("/// Boxed in generated Rust.\n        detail: detail,"),
        "{wit}"
    );
    let bridge =
        bmux_plugin_schema::json_bridge::ServiceSchema::new(&set, &package, &package.interfaces[0]);
    assert!(!bridge.to_json().contains("\"boxed\""));
    assert_eq!(bridge.identity(), identity(BOXED));
}

#[test]
fn boxed_holds_only_plain_record_and_case_fields() {
    for (items, expected) in [
        (
            "record holder { @boxed s: string }",
            "already holds its contents on the heap",
        ),
        (
            "record holder { @boxed b: bytes? }",
            "already holds its contents on the heap",
        ),
        (
            "record holder { @boxed l: list<u32> }",
            "already holds its contents on the heap",
        ),
        (
            "record holder { @boxed m: map<string, u32> }",
            "a map already holds",
        ),
        (
            "variant v { a { @boxed s: string? } } record holder { v: v }",
            "case `a` of variant `v`",
        ),
        // A required self-reference has no finite value, boxed or not.
        ("record holder { @boxed next: holder }", "cycle"),
    ] {
        let message = error(&wrap(items));
        assert!(message.contains(expected), "{items}: {message}");
    }
    bmux_plugin_schema::compile(&wrap("record holder { @boxed next: holder? }")).unwrap();
    let message =
        error("plugin acme.t version 1; extension-point p version 1 { data { @boxed n: u32 } }");
    assert!(
        message.contains("extension point data are never boxed"),
        "{message}"
    );
    let base =
        "plugin acme.t version 1; capability W = acme.t.w; @capability(W) interface t { ITEM }";
    for (item, expected) in [
        ("record r { @boxed @boxed n: u32 }", "duplicate `@boxed`"),
        (
            "command run(@boxed n: u32) -> unit;",
            "parameters take only `@secret`",
        ),
        ("@boxed record r { n: u32 }", "@boxed"),
    ] {
        let message = error(&base.replace("ITEM", item));
        assert!(message.contains(expected), "{item}: {message}");
    }
}
