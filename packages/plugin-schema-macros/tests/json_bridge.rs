//! The JSON bridge against the generated types it stands in for.
//!
//! For every case the oracle is the generated Rust type itself: what
//! `serde_json` accepts and then `bmux_codec` encodes is exactly what the
//! bridge must produce from the same JSON, and every JSON the generated type
//! refuses the bridge must refuse. Decoding is checked the same way: the
//! bridge reads the generated encoding back to the generated type's JSON.

use bmux_plugin_schema::json_bridge::ServiceSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const SOURCE: &str = r#"
plugin oracle.types version 1;

capability READ = oracle.read;

@capability(READ)
@interface-version(1)
interface all {
    enum color { red, @default dark-green, blue2 }

    flags perms { read, write }

    record lenient {
        n: u32,
        i: i64,
        s: string,
        l: list<u8>,
        b: bytes,
        m: map<u32, string>,
        o: string?,
        @boxed c: color?,
        j: json,
        f: f64,
        h: f32,
        ch: char,
        id: uuid,
        t: tuple<u8, string>,
        r: result<u32, string>,
        ob: bytes?,
        p: perms,
        @boxed e: ext,
    }

    record defaults { @default a: u32, @default(true) b: bool }

    record wide { v: u128, l: list<u128>, m: map<u128, u128>, o: u128?, @default(7) d: u128 }

    record point { x: i32, y: i32, label: string? }

    @strict
    record strict-point { x: i32 }

    variant shape {
        @default empty,
        dot(point),
        many(list<point>),
        maybe(point?),
        nested(ext),
        raw(bytes),
        count(u32),
        sized { w: u32 },
    }

    @tag("kind")
    variant tagged-shape { empty, dot(point), strict(strict-point), sized { w: u32 } }

    @tag("t")
    @content("c")
    variant adjacent-shape { empty, dot(point), maybe(point?), count(u32), nested(shape), many(list<u8>) }

    @strict
    record strict-rec {
        n: u32,
        o: string?,
        ob: bytes?,
        @default d: u32,
        @default(7) d7: u16,
        @default(dark-green) @boxed c: color,
        @default(["a", "b"]) tags: list<string>,
        @boxed @default inner: defaults,
        @default ev: ext,
        @default(3) @boxed of: u8?,
        @default blob: bytes,
        @default meta: json,
        version: u8,
        enum: string?,
    }

    variant ext {
        @default idle,
        run { pid: u32, @secret name: string? },
        fail-hard { @boxed code: i32, @default note: string },
    }

    @strict
    variant ext-strict { stop, go { speed: u8 } }

    @tag("kind")
    variant internal { ping, pong { n: u32 }, nested { @boxed e: color, @default d: u8 } }

    @strict
    @tag("kind")
    variant internal-strict { ping, pong { n: u32 } }

    @tag("t")
    @content("c")
    variant adjacent { none, some { v: u32 }, wrap { @boxed e: ext } }

    @strict
    @tag("t")
    @content("c")
    variant adjacent-strict { none, some { v: u32 } }

    query echo-lenient(value: lenient) -> lenient;
    query echo-strict(value: strict-rec) -> strict-rec;
    query echo-ext(value: ext) -> ext;
    query echo-ext-strict(value: ext-strict) -> ext-strict;
    query echo-internal(value: internal) -> internal;
    query echo-internal-strict(value: internal-strict) -> internal-strict;
    query echo-adjacent(value: adjacent) -> adjacent;
    query echo-adjacent-strict(value: adjacent-strict) -> adjacent-strict;
    query echo-color(value: color) -> color;
    query echo-wide(value: wide) -> wide;
    query wide-out(n: u128) -> u128;
    query echo-shape(value: shape) -> shape;
    query echo-tagged-shape(value: tagged-shape) -> tagged-shape;
    query echo-adjacent-shape(value: adjacent-shape) -> adjacent-shape;
    query multi(a: u32, b: string?, c: bytes?, d: list<lenient>, e: tuple<i8, char>?) -> map<string, ext>;
    query bytes-out(n: u8) -> bytes;
    query none() -> result<unit, string>;
}

world oracle { provide all; }
"#;

bmux_plugin_schema_macros::schema_inline!(
    r#"
plugin oracle.types version 1;

capability READ = oracle.read;

@capability(READ)
@interface-version(1)
interface all {
    enum color { red, @default dark-green, blue2 }

    flags perms { read, write }

    record lenient {
        n: u32,
        i: i64,
        s: string,
        l: list<u8>,
        b: bytes,
        m: map<u32, string>,
        o: string?,
        @boxed c: color?,
        j: json,
        f: f64,
        h: f32,
        ch: char,
        id: uuid,
        t: tuple<u8, string>,
        r: result<u32, string>,
        ob: bytes?,
        p: perms,
        @boxed e: ext,
    }

    record defaults { @default a: u32, @default(true) b: bool }

    record wide { v: u128, l: list<u128>, m: map<u128, u128>, o: u128?, @default(7) d: u128 }

    record point { x: i32, y: i32, label: string? }

    @strict
    record strict-point { x: i32 }

    variant shape {
        @default empty,
        dot(point),
        many(list<point>),
        maybe(point?),
        nested(ext),
        raw(bytes),
        count(u32),
        sized { w: u32 },
    }

    @tag("kind")
    variant tagged-shape { empty, dot(point), strict(strict-point), sized { w: u32 } }

    @tag("t")
    @content("c")
    variant adjacent-shape { empty, dot(point), maybe(point?), count(u32), nested(shape), many(list<u8>) }

    @strict
    record strict-rec {
        n: u32,
        o: string?,
        ob: bytes?,
        @default d: u32,
        @default(7) d7: u16,
        @default(dark-green) @boxed c: color,
        @default(["a", "b"]) tags: list<string>,
        @boxed @default inner: defaults,
        @default ev: ext,
        @default(3) @boxed of: u8?,
        @default blob: bytes,
        @default meta: json,
        version: u8,
        enum: string?,
    }

    variant ext {
        @default idle,
        run { pid: u32, @secret name: string? },
        fail-hard { @boxed code: i32, @default note: string },
    }

    @strict
    variant ext-strict { stop, go { speed: u8 } }

    @tag("kind")
    variant internal { ping, pong { n: u32 }, nested { @boxed e: color, @default d: u8 } }

    @strict
    @tag("kind")
    variant internal-strict { ping, pong { n: u32 } }

    @tag("t")
    @content("c")
    variant adjacent { none, some { v: u32 }, wrap { @boxed e: ext } }

    @strict
    @tag("t")
    @content("c")
    variant adjacent-strict { none, some { v: u32 } }

    query echo-lenient(value: lenient) -> lenient;
    query echo-strict(value: strict-rec) -> strict-rec;
    query echo-ext(value: ext) -> ext;
    query echo-ext-strict(value: ext-strict) -> ext-strict;
    query echo-internal(value: internal) -> internal;
    query echo-internal-strict(value: internal-strict) -> internal-strict;
    query echo-adjacent(value: adjacent) -> adjacent;
    query echo-adjacent-strict(value: adjacent-strict) -> adjacent-strict;
    query echo-color(value: color) -> color;
    query echo-wide(value: wide) -> wide;
    query wide-out(n: u128) -> u128;
    query echo-shape(value: shape) -> shape;
    query echo-tagged-shape(value: tagged-shape) -> tagged-shape;
    query echo-adjacent-shape(value: adjacent-shape) -> adjacent-shape;
    query multi(a: u32, b: string?, c: bytes?, d: list<lenient>, e: tuple<i8, char>?) -> map<string, ext>;
    query bytes-out(n: u8) -> bytes;
    query none() -> result<unit, string>;
}

world oracle { provide all; }
"#
);

fn schema() -> ServiceSchema {
    let ast = bmux_plugin_schema::compile(SOURCE).expect("oracle schema");
    let package = bmux_plugin_schema::ir::lower(&ast);
    let mut set = bmux_plugin_schema::ir::PackageSet::new();
    set.insert(package.clone());
    let iface = package.find_interface("all", Some(1)).expect("interface");
    ServiceSchema::new(&set, &package, iface)
}

/// The request side: the generated request type is the oracle.
fn request<R: DeserializeOwned + Serialize>(
    schema: &ServiceSchema,
    operation: &str,
    value: &Value,
) {
    let oracle = serde_json::from_value::<R>(value.clone())
        .map(|typed| bmux_codec::to_typed_vec(&typed).expect("generated type encodes"));
    let bridged = schema.encode_request(operation, value);
    match (oracle, bridged) {
        (Ok(expected), Ok(actual)) => assert_eq!(
            actual, expected,
            "{operation}: the bridge encodes {value} differently"
        ),
        (Err(_), Err(_)) => {}
        (Ok(_), Err(error)) => {
            panic!("{operation}: the bridge refuses {value}, which the type accepts: {error}")
        }
        (Err(error), Ok(_)) => {
            panic!("{operation}: the bridge accepts {value}, which the type refuses: {error}")
        }
    }
}

/// The response side: decoding the generated encoding gives the generated
/// type's JSON.
fn response<T: DeserializeOwned + Serialize>(
    schema: &ServiceSchema,
    operation: &str,
    value: &Value,
) {
    let Ok(typed) = serde_json::from_value::<T>(value.clone()) else {
        return;
    };
    let bytes = bmux_codec::to_typed_vec(&typed).expect("generated type encodes");
    let decoded = schema
        .decode_response(operation, &bytes)
        .unwrap_or_else(|error| panic!("{operation}: cannot decode {value}: {error}"));
    assert_eq!(
        decoded,
        serde_json::to_value(&typed).expect("JSON"),
        "{operation}: decoded {value} differently"
    );
}

macro_rules! echo {
    ($schema:expr, $operation:literal, $request:ty, $response:ty, [$($value:expr),* $(,)?]) => {
        for value in [$($value),*] {
            request::<$request>($schema, $operation, &json!({ "value": value.clone() }));
            response::<$response>($schema, $operation, &value);
        }
    };
}

fn lenient_value() -> Value {
    json!({
        "n": 1, "i": -4, "s": "x", "l": [1, 2], "b": [3, 4], "m": {"7": "seven"},
        "o": "o", "c": "dark_green", "j": {"a": [1, null, 2.5, "x"]}, "f": 1.5, "h": 2,
        "ch": "c", "id": "67e55044-10b1-426f-9247-bb680e5fe0c8", "t": [1, "t"],
        "r": {"Ok": 3}, "ob": [9], "p": 3, "e": {"run": {"pid": 2}},
    })
}

#[test]
fn records_match_the_generated_types() {
    let schema = schema();
    let mut missing_primitives = lenient_value();
    for key in [
        "n", "s", "l", "b", "m", "o", "c", "j", "f", "ch", "id", "ob", "p",
    ] {
        missing_primitives.as_object_mut().unwrap().remove(key);
    }
    let mut missing_named = lenient_value();
    missing_named.as_object_mut().unwrap().remove("e");
    let mut unknown = lenient_value();
    unknown["extra"] = json!(true);
    let mut wrong = lenient_value();
    wrong["n"] = json!(-1);
    let mut float_int = lenient_value();
    float_int["n"] = json!(1.0);
    let mut big = lenient_value();
    big["n"] = json!(5_000_000_000_u64);
    let mut bad_uuid = lenient_value();
    bad_uuid["id"] = json!("not-a-uuid");
    let mut simple_uuid = lenient_value();
    simple_uuid["id"] = json!("67e5504410b1426f9247bb680e5fe0c8");
    let mut two_chars = lenient_value();
    two_chars["ch"] = json!("ab");
    let mut map_key = lenient_value();
    map_key["m"] = json!({"x": "y"});
    let mut err = lenient_value();
    err["r"] = json!({"Err": "bad"});
    let mut both = lenient_value();
    both["r"] = json!({"Ok": 1, "Err": "x"});
    let mut tuple = lenient_value();
    tuple["t"] = json!([1]);
    let mut nulls = lenient_value();
    nulls["o"] = Value::Null;
    nulls["ob"] = Value::Null;
    nulls["j"] = Value::Null;
    let mut null_required = lenient_value();
    null_required["s"] = Value::Null;
    let mut unit_case_null = lenient_value();
    unit_case_null["e"] = json!({"idle": null});
    let mut unit_case_payload = lenient_value();
    unit_case_payload["e"] = json!({"idle": {}});
    let mut enum_object = lenient_value();
    enum_object["c"] = json!({"red": null});
    let mut array_record = lenient_value();
    array_record["e"] = json!({"fail_hard": [3]});
    echo!(
        &schema,
        "echo-lenient",
        all::client::EchoLenientRequest,
        all::Lenient,
        [
            lenient_value(),
            missing_primitives,
            missing_named,
            unknown,
            wrong,
            float_int,
            big,
            bad_uuid,
            simple_uuid,
            two_chars,
            map_key,
            err,
            both,
            tuple,
            nulls,
            null_required,
            unit_case_null,
            unit_case_payload,
            enum_object,
            array_record,
            json!([]),
            json!("lenient"),
        ]
    );

    echo!(
        &schema,
        "echo-strict",
        all::client::EchoStrictRequest,
        all::StrictRec,
        [
            json!({"n": 1, "version": 2}),
            json!({"n": 1, "version": 2, "enum": "e", "o": null}),
            json!({"n": 1}),
            json!({"version": 1}),
            json!({"n": 1, "version": 2, "extra": 0}),
            json!({"n": 1, "version": 2, "ob": [1]}),
            json!({"n": 1, "version": 2, "d": 4, "d7": 8, "c": "blue2", "tags": [],
                   "inner": {"a": 1}, "ev": "idle", "of": null, "blob": [1], "meta": [1]}),
            json!({"n": 1, "version": 2, "inner": {"a": 1, "zz": 0}}),
            json!({"n": 1, "version": 2, "of": 300}),
            json!([1, null, null]),
            json!([1, null]),
            json!([
                1,
                null,
                null,
                2,
                3,
                "red",
                ["t"],
                {},
                "idle",
                4,
                [],
                null,
                9,
                "e"
            ]),
            json!([
                1,
                null,
                null,
                2,
                3,
                "red",
                ["t"],
                {},
                "idle",
                4,
                [],
                null,
                9,
                "e",
                0
            ]),
        ]
    );
}

#[test]
fn variants_match_the_generated_types() {
    let schema = schema();
    echo!(
        &schema,
        "echo-ext",
        all::client::EchoExtRequest,
        all::Ext,
        [
            json!("idle"),
            json!("run"),
            json!({"run": {"pid": 1}}),
            json!({"run": {"pid": 1, "name": "n", "extra": 1}}),
            json!({"fail_hard": {"code": -2}}),
            json!({"fail-hard": {"code": -2}}),
            json!({"run": {"pid": 1}, "idle": null}),
            json!({"nope": null}),
            json!({}),
            json!(3),
        ]
    );
    echo!(
        &schema,
        "echo-ext-strict",
        all::client::EchoExtStrictRequest,
        all::ExtStrict,
        [
            json!("stop"),
            json!({"go": {"speed": 3}}),
            json!({"go": {"speed": 3, "extra": 1}}),
            json!({"go": {}}),
        ]
    );
    echo!(
        &schema,
        "echo-internal",
        all::client::EchoInternalRequest,
        all::Internal,
        [
            json!({"kind": "ping"}),
            json!({"kind": "ping", "extra": 1}),
            json!({"kind": "pong", "n": 2}),
            json!({"n": 2, "kind": "pong"}),
            json!({"kind": "pong", "n": 2, "extra": "x"}),
            json!({"kind": "pong"}),
            json!({"kind": "nested", "e": "red"}),
            json!({"kind": "nested", "e": "red", "d": 4}),
            json!({"kind": 1, "n": 2}),
            json!({"kind": "zap"}),
            json!({"n": 2}),
            json!("ping"),
        ]
    );
    echo!(
        &schema,
        "echo-internal-strict",
        all::client::EchoInternalStrictRequest,
        all::InternalStrict,
        [
            json!({"kind": "ping"}),
            json!({"kind": "pong", "n": 2}),
            json!({"kind": "pong", "n": 2, "extra": "x"}),
        ]
    );
    echo!(
        &schema,
        "echo-adjacent",
        all::client::EchoAdjacentRequest,
        all::Adjacent,
        [
            json!({"t": "none"}),
            json!({"t": "none", "c": null}),
            json!({"t": "some", "c": {"v": 1}}),
            json!({"c": {"v": 1}, "t": "some"}),
            json!({"t": "some", "c": {"v": 1, "x": 0}}),
            json!({"t": "some", "c": {"v": 1}, "x": 0}),
            json!({"t": "some"}),
            json!({"t": "wrap", "c": {"e": {"run": {"pid": 7}}}}),
            json!({"t": "zap", "c": {}}),
            json!({"t": "some", "c": [1]}),
            json!({"t": 1, "c": {"v": 1}}),
            json!({"t": "none", "c": {}}),
        ]
    );
    echo!(
        &schema,
        "echo-adjacent-strict",
        all::client::EchoAdjacentStrictRequest,
        all::AdjacentStrict,
        [
            json!({"t": "none"}),
            json!({"t": "some", "c": {"v": 1}}),
            json!({"t": "some", "c": {"v": 1}, "x": 0}),
            json!({"t": "some", "c": {"v": 1, "x": 0}}),
        ]
    );
    echo!(
        &schema,
        "echo-color",
        all::client::EchoColorRequest,
        all::Color,
        [
            json!("red"),
            json!("dark_green"),
            json!("darkGreen"),
            json!("blue2"),
            json!(0)
        ]
    );
}

#[test]
fn envelopes_and_results_match_the_generated_types() {
    let schema = schema();
    for value in [
        json!({"a": 1, "d": []}),
        json!({"a": 1, "b": "x", "c": [1, 2], "d": [lenient_value()], "e": [-1, "z"]}),
        json!({"a": 1, "d": [], "extra": true}),
        json!({"d": []}),
        json!({"a": 1}),
        json!([1, null, null, [], null]),
        json!(null),
    ] {
        request::<all::client::MultiRequest>(&schema, "multi", &value);
    }
    response::<std::collections::BTreeMap<String, all::Ext>>(
        &schema,
        "multi",
        &json!({"a": "idle", "b": {"run": {"pid": 1, "name": null}}}),
    );
    request::<()>(&schema, "none", &json!(null));
    request::<()>(&schema, "none", &json!({}));
    response::<Result<(), String>>(&schema, "none", &json!({"Ok": null}));
    response::<Result<(), String>>(&schema, "none", &json!({"Err": "x"}));
    response::<Vec<u8>>(&schema, "bytes-out", &json!([1, 2, 255]));

    assert!(schema.encode_request("missing", &json!(null)).is_err());
    let bytes = bmux_codec::to_typed_vec(&7_u32).unwrap();
    assert!(schema.decode_response("echo-color", &bytes).is_err());
}

#[test]
fn decoding_refuses_what_the_types_refuse() {
    let schema = schema();
    // A strict record's unknown field and missing required field.
    #[derive(Serialize)]
    struct Smuggled {
        n: u32,
        version: u8,
        smuggled: bool,
    }
    let bytes = bmux_codec::to_typed_vec(&Smuggled {
        n: 1,
        version: 1,
        smuggled: true,
    })
    .unwrap();
    assert!(
        serde_json::from_value::<all::StrictRec>(json!({"n": 1, "version": 1, "smuggled": true}))
            .is_err()
    );
    assert!(schema.decode_response("echo-strict", &bytes).is_err());
    #[derive(Serialize)]
    struct Partial {
        n: u32,
    }
    let bytes = bmux_codec::to_typed_vec(&Partial { n: 1 }).unwrap();
    assert!(bmux_codec::from_typed_bytes::<all::StrictRec>(&bytes).is_err());
    assert!(schema.decode_response("echo-strict", &bytes).is_err());
    // The absent defaults decode to the declared ones, and absent optional
    // fields (even a strict record's `bytes?`) to `None`.
    #[derive(Serialize)]
    struct Minimal {
        n: u32,
        version: u8,
    }
    let bytes = bmux_codec::to_typed_vec(&Minimal { n: 1, version: 2 }).unwrap();
    let typed: all::StrictRec = bmux_codec::from_typed_bytes(&bytes).unwrap();
    assert_eq!(
        schema.decode_response("echo-strict", &bytes).unwrap(),
        serde_json::to_value(&typed).unwrap()
    );
    // Trailing bytes.
    let mut bytes = bmux_codec::to_typed_vec(&all::Color::Red).unwrap();
    bytes.push(0);
    assert!(schema.decode_response("echo-color", &bytes).is_err());
}

#[test]
fn absent_optionals_are_omitted_and_decode_absent_or_null() {
    let schema = schema();
    // Generated types write no `None`, in JSON or in frames.
    let strict: all::StrictRec =
        serde_json::from_value(json!({"n": 1, "version": 2, "o": null})).unwrap();
    let written = serde_json::to_value(&strict).unwrap();
    for key in ["o", "ob", "enum"] {
        assert!(written.get(key).is_none(), "{key} written: {written}");
    }
    // `@default(3) of: u8?` keeps writing its `None`, which would otherwise
    // decode as `Some(3)`.
    let explicit = all::StrictRec {
        of: None,
        ..strict.clone()
    };
    let written = serde_json::to_value(&explicit).unwrap();
    assert_eq!(written["of"], Value::Null);
    assert_eq!(
        serde_json::from_value::<all::StrictRec>(written).unwrap(),
        explicit
    );
    #[derive(Serialize)]
    struct Dense {
        n: u32,
        d: u32,
    }
    #[derive(Serialize)]
    struct Holder {
        n: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        o: Option<String>,
        d: u32,
    }
    assert_eq!(
        bmux_codec::to_typed_vec(&Holder {
            n: 1,
            o: None,
            d: 2
        })
        .unwrap(),
        bmux_codec::to_typed_vec(&Dense { n: 1, d: 2 }).unwrap()
    );
    // Decoding accepts both an absent field and `null`, for every optional
    // field position: records, case fields, tagged cases and parameters.
    for value in [
        json!({"run": {"pid": 1}}),
        json!({"run": {"pid": 1, "name": null}}),
        json!({"run": {"pid": 1, "name": "x"}}),
    ] {
        let typed: all::Ext = serde_json::from_value(value.clone()).unwrap();
        let round_trip = bmux_codec::to_typed_vec(&typed).unwrap();
        assert_eq!(
            bmux_codec::from_typed_bytes::<all::Ext>(&round_trip).unwrap(),
            typed
        );
        request::<all::client::EchoExtRequest>(&schema, "echo-ext", &json!({ "value": value }));
        response::<all::Ext>(&schema, "echo-ext", &value);
    }
    for value in [
        json!({"a": 1, "d": []}),
        json!({"a": 1, "b": null, "c": null, "d": [], "e": null}),
        json!({"a": 1, "b": "x", "c": [1], "d": [], "e": [1, "c"]}),
        json!([1]),
    ] {
        request::<all::client::MultiRequest>(&schema, "multi", &value);
    }
    let request = all::client::MultiRequest {
        a: 1,
        b: None,
        c: None,
        d: Vec::new(),
        e: None,
    };
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({"a": 1, "d": []})
    );
    // A frame an older writer produced with explicit `None`s still decodes,
    // and the bridge reads it back to the JSON the generated type writes.
    #[derive(Serialize)]
    struct Explicit {
        n: u32,
        o: Option<String>,
        ob: Option<Vec<u8>>,
        version: u8,
    }
    let bytes = bmux_codec::to_typed_vec(&Explicit {
        n: 1,
        o: None,
        ob: None,
        version: 2,
    })
    .unwrap();
    let typed: all::StrictRec = bmux_codec::from_typed_bytes(&bytes).unwrap();
    let decoded = schema.decode_response("echo-strict", &bytes).unwrap();
    assert_eq!(decoded, serde_json::to_value(&typed).unwrap());
    assert!(decoded.get("o").is_none(), "{decoded}");
}

#[test]
fn u128_matches_the_generated_type() {
    let schema = schema();
    let max = "340282366920938463463374607431768211455";
    echo!(
        &schema,
        "echo-wide",
        all::client::EchoWideRequest,
        all::Wide,
        [
            json!({"v": max, "l": ["0", "18446744073709551616"], "m": {max: "1"}, "o": max}),
            json!({"v": "5", "l": [], "m": {}, "o": null, "d": "9"}),
            json!({"v": 5, "l": [1, "2"], "m": {"3": 4}}),
            json!({"v": "007", "l": [], "m": {}}),
            json!({"v": "-1", "l": [], "m": {}}),
            json!({"v": -1, "l": [], "m": {}}),
            json!({"v": "+1", "l": [], "m": {}}),
            json!({"v": "340282366920938463463374607431768211456", "l": [], "m": {}}),
            json!({"v": 1.5, "l": [], "m": {}}),
            json!({"v": "1", "l": [], "m": {"x": "1"}}),
            json!({"v": true, "l": [], "m": {}}),
        ]
    );
    request::<all::client::WideOutRequest>(&schema, "wide-out", &json!({"n": max}));
    response::<bmux_plugin_sdk::U128>(&schema, "wide-out", &json!(max));
    // The generated encoding is the decimal string, in JSON and in frames.
    let wide = all::Wide {
        v: bmux_plugin_sdk::U128::MAX,
        l: vec![],
        m: std::collections::BTreeMap::new(),
        o: None,
        d: bmux_plugin_sdk::U128::new(7),
    };
    assert_eq!(serde_json::to_value(&wide).unwrap()["v"], json!(max));
    let bytes = bmux_codec::to_typed_vec(&bmux_plugin_sdk::U128::MAX).unwrap();
    assert_eq!(bmux_codec::from_typed_bytes::<String>(&bytes).unwrap(), max);
    assert_eq!(
        schema.decode_response("wide-out", &bytes).unwrap(),
        json!(max)
    );
}

#[test]
fn value_cases_match_the_generated_types() {
    let schema = schema();
    let point = json!({"x": 1, "y": -2, "label": "p"});
    echo!(
        &schema,
        "echo-shape",
        all::client::EchoShapeRequest,
        all::Shape,
        [
            json!("empty"),
            json!({"dot": point.clone()}),
            json!({"dot": {"x": 1, "y": 2}}),
            json!({"dot": {"y": 2}}),
            json!({"dot": [1, 2]}),
            json!({"dot": {"x": 1, "y": 2, "extra": 0}}),
            json!({"many": [point.clone(), {"x": 0, "y": 0}]}),
            json!({"maybe": point.clone()}),
            json!({"maybe": null}),
            json!({"nested": {"run": {"pid": 3}}}),
            json!({"nested": "idle"}),
            json!({"raw": [1, 2, 255]}),
            json!({"count": 7}),
            json!({"count": "7"}),
            json!({"sized": {"w": 4}}),
            json!("dot"),
            json!({"dot": null}),
            json!({"empty": null}),
        ]
    );
    echo!(
        &schema,
        "echo-tagged-shape",
        all::client::EchoTaggedShapeRequest,
        all::TaggedShape,
        [
            json!({"kind": "empty"}),
            json!({"kind": "dot", "x": 1, "y": 2, "label": "p"}),
            json!({"kind": "dot", "x": 1, "y": 2}),
            json!({"kind": "dot", "y": 2}),
            json!({"kind": "dot", "x": 1, "y": 2, "extra": true}),
            json!({"x": 1, "y": 2, "kind": "dot"}),
            json!({"kind": "strict", "x": 1}),
            json!({"kind": "strict", "x": 1, "extra": true}),
            json!({"kind": "strict"}),
            json!({"kind": "sized", "w": 3}),
            json!({"kind": "dot", "kind2": 1, "x": 0, "y": 0}),
        ]
    );
    echo!(
        &schema,
        "echo-adjacent-shape",
        all::client::EchoAdjacentShapeRequest,
        all::AdjacentShape,
        [
            json!({"t": "empty"}),
            json!({"t": "dot", "c": point.clone()}),
            json!({"t": "dot", "c": {"x": 1}}),
            json!({"t": "dot"}),
            json!({"t": "maybe", "c": point.clone()}),
            json!({"t": "maybe", "c": null}),
            json!({"t": "maybe"}),
            json!({"t": "count", "c": 9}),
            json!({"t": "count"}),
            json!({"t": "nested", "c": {"dot": {"x": 1, "y": 1}}}),
            json!({"t": "nested", "c": {"maybe": null}}),
            json!({"t": "many", "c": [1, 2, 3]}),
            json!({"c": 9, "t": "count"}),
            json!({"t": "count", "c": 9, "x": 0}),
        ]
    );
    // The generated Rust is a newtype variant in serde's representation of
    // each tagging.
    let dot = all::Point {
        x: 1,
        y: 2,
        label: None,
    };
    assert_eq!(
        serde_json::to_value(all::Shape::Dot(dot.clone())).unwrap(),
        json!({"dot": {"x": 1, "y": 2}})
    );
    assert_eq!(
        serde_json::to_value(all::TaggedShape::Dot(dot.clone())).unwrap(),
        json!({"kind": "dot", "x": 1, "y": 2})
    );
    assert_eq!(
        serde_json::to_value(all::AdjacentShape::Maybe(None)).unwrap(),
        json!({"t": "maybe", "c": null})
    );
    for value in [
        all::Shape::Dot(dot.clone()),
        all::Shape::Maybe(None),
        all::Shape::Nested(all::Ext::Idle),
        all::Shape::Raw(vec![1, 2]),
    ] {
        let bytes = bmux_codec::to_typed_vec(&value).unwrap();
        assert_eq!(
            bmux_codec::from_typed_bytes::<all::Shape>(&bytes).unwrap(),
            value
        );
    }
    // The bridge takes each tagging's value case (the oracle above also
    // passes when both sides refuse).
    for (operation, value) in [
        ("echo-shape", json!({"maybe": null})),
        ("echo-shape", json!({"many": [point.clone()]})),
        ("echo-tagged-shape", json!({"kind": "dot", "x": 1, "y": 2})),
        ("echo-adjacent-shape", json!({"t": "maybe"})),
        ("echo-adjacent-shape", json!({"t": "many", "c": [1, 2]})),
    ] {
        schema
            .encode_request(operation, &json!({ "value": value }))
            .unwrap_or_else(|error| panic!("{operation} {value}: {error}"));
    }
    let tagged = all::TaggedShape::Dot(dot);
    let bytes = bmux_codec::to_typed_vec(&tagged).unwrap();
    assert_eq!(
        bmux_codec::from_typed_bytes::<all::TaggedShape>(&bytes).unwrap(),
        tagged
    );
}

#[test]
fn the_schema_reproduces_the_generated_identity() {
    let schema = schema();
    assert_eq!(schema.identity(), all::SERVICE_CONTRACT);
    let round_trip = ServiceSchema::from_json(&schema.to_json()).unwrap();
    assert_eq!(round_trip, schema);
    assert_eq!(round_trip.identity(), all::SERVICE_CONTRACT);
}
