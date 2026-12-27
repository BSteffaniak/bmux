//! The Python modules the compiler generates: those checked in with
//! `examples/process-plugin-python-services` are current, and what they encode
//! is what the generated Rust types take.
#![cfg(unix)]

use bmux_plugin_schema::ir::{self, Interface, Package, PackageSet};
use bmux_plugin_schema::json_bridge::ServiceSchema;
use bmux_plugin_schema::manifest::{ProcessEntry, Release, generate_process};
use serde_json::{Value, json};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn compile(source: &str) -> Package {
    ir::lower(&bmux_plugin_schema::compile(source).expect("schema"))
}

fn package(path: &str) -> Package {
    compile(&std::fs::read_to_string(root().join(path)).expect(path))
}

fn interface<'a>(package: &'a Package, name: &str) -> &'a Interface {
    package.find_interface(name, None).expect(name)
}

#[test]
fn the_python_example_is_generated_from_its_contracts() {
    let example = "examples/process-plugin-python-services";
    let counter = package("examples/counter-plugin-api/bpdl/counter.bpdl");
    let tabs = package("plugins/tabs-plugin-api/bpdl/tabs-plugin.bpdl");
    let own = package(&format!("{example}/bpdl/python-counter.bpdl"));
    let mut set = PackageSet::new();
    set.insert(counter.clone());
    set.insert(tabs.clone());
    let module = |package: &Package, name: &str| {
        bmux_plugin_schema::codegen_python::emit(&set, package, interface(package, name))
            .expect(name)
    };
    let manifest = generate_process(
        &set,
        &own,
        &Release {
            version: "0.1.0".into(),
        },
        &ProcessEntry {
            entry: "python3".into(),
            args: vec!["plugin.py".into()],
        },
    )
    .expect("manifest");
    for (file, generated) in [
        ("counter_commands.py", module(&counter, "counter-commands")),
        ("counter_state.py", module(&counter, "counter-state")),
        ("tabs_commands.py", module(&tabs, "tabs-commands")),
        ("goto_commands.py", module(&own, "goto-commands")),
        ("plugin.toml", manifest),
    ] {
        let path = root().join(example).join(file);
        if std::env::var_os("UPDATE_GENERATED").is_some() {
            std::fs::write(&path, &generated).expect("write generated file");
        }
        assert!(
            std::fs::read_to_string(&path).unwrap_or_default() == generated,
            "{} is not current: run this test with UPDATE_GENERATED=1",
            path.display()
        );
    }
}

/// One type of every kind, in places where each is written differently.
const SHAPES: &str = r#"plugin acme.shapes version 1;
capability SHAPES = acme.shapes;
@capability(SHAPES)
interface shapes {
    enum colour { red, @default deep-blue }
    flags mode { read, write, execute-all }
    newtype name = string;
    record inner { id: uuid, tags: list<string>, @default(3) step: u8 }
    @strict record exact { a: u8, @default b: list<u16> }
    variant shape {
        @default none,
        circle { radius: f64 },
        named { from: name, inner: inner },
    }
    @tag("kind") variant event { @default idle, moved { by: i32 } }
    @tag("kind") @content("data") variant boxed { one { a: u8 }, two { b: string } }
    record everything {
        yes: bool,
        small: u8, medium: u16, large: u32, huge: u64, giant: u128,
        tiny: i8, short: i16, int: i32, long: i64,
        single: f32, double: f64,
        letter: char, text: string, raw: bytes, bytes-too: list<u8>,
        id: uuid,
        meta: json,
        colour: colour,
        mode: mode,
        class: name,
        maybe: string?,
        nested: list<inner?>,
        pair: tuple<u64, string>,
        counts: map<string, u32>,
        exact: exact,
        shapes: list<shape>,
        event: event,
        boxed: boxed,
    }
    query echo(value: everything, note: string?) -> result<everything, shape>;
    query nothing() -> unit;
}
"#;

const SCRIPT: &str = r#"
import sys, uuid
sys.path[:0] = [sys.argv[1], sys.argv[2]]
import shapes as s
from bmux_ui import codec
from bmux_plugin import Failed
from bmux_plugin.types import of

some = uuid.UUID("00112233-4455-6677-8899-aabbccddeeff")
inner = s.Inner(id=some, tags=["a", ""])
value = s.Everything(
    yes=True, small=255, medium=65535, large=2**32 - 1, huge=2**64 - 1, giant=2**128 - 1,
    tiny=-128, short=-32768, int=-(2**31), long=-(2**63), single=1.5, double=-0.1,
    letter="ß", text="tab\t", raw=b"\x00\xff", bytes_too=b"\x01\x02", id=some,
    meta={"k": [1, -2, None, 1.5, "x"]}, colour=s.Colour.DEEP_BLUE, mode=s.Mode.READ | s.Mode.WRITE,
    class_="n", maybe=None, nested=[inner, None], pair=(7, "seven"), counts={"b": 2, "a": 1},
    exact=s.Exact(a=1, b=[300]),
    shapes=[s.ShapeNone(), s.ShapeCircle(radius=2.0), s.ShapeNamed(from_="here", inner=inner)],
    event=s.EventMoved(by=-5), boxed=s.BoxedTwo(b="two"),
)
echo = s.INTERFACE.operations["echo"]
request = echo.encode_request({"value": value, "note": "hi"})
assert echo.decode_request(request) == {"value": value, "note": "hi"}
answers = [codec.encode(of(echo.result).encode(answer)) for answer in (value, Failed(s.ShapeCircle(radius=1.0)))]
assert of(echo.result).decode(codec.decode(answers[0])) == value
try:
    of(echo.result).decode(codec.decode(answers[1]))
    raise SystemExit("an error is raised")
except Failed as failed:
    assert failed.error == s.ShapeCircle(radius=1.0)
nothing = s.INTERFACE.operations["nothing"]
for line in (s.INTERFACE.contract, request, *answers, nothing.encode_request({}), codec.encode(of(nothing.result).encode(None))):
    print(line.hex())
# What Rust encoded, on stdin, is read as well.
assert echo.decode_request(bytes.fromhex(sys.stdin.read())) == {"value": value, "note": "hi"}
"#;

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

fn everything() -> Value {
    let id = "00112233-4455-6677-8899-aabbccddeeff";
    let inner = json!({"id": id, "tags": ["a", ""], "step": 3});
    json!({
        "yes": true, "small": 255, "medium": 65535, "large": u32::MAX, "huge": u64::MAX,
        "giant": u128::MAX.to_string(), "tiny": -128, "short": -32768, "int": i32::MIN,
        "long": i64::MIN, "single": 1.5, "double": -0.1, "letter": "ß", "text": "tab\t",
        "raw": [0, 255], "bytes_too": [1, 2], "id": id,
        "meta": {"k": [1, -2, null, 1.5, "x"]}, "colour": "deep_blue", "mode": 3, "class": "n",
        "nested": [inner, null], "pair": [7, "seven"], "counts": {"a": 1, "b": 2},
        "exact": {"a": 1, "b": [300]},
        "shapes": ["none", {"circle": {"radius": 2.0}}, {"named": {"from": "here", "inner": inner}}],
        "event": {"kind": "moved", "by": -5}, "boxed": {"kind": "two", "data": {"b": "two"}},
    })
}

#[test]
fn generated_python_writes_and_reads_what_generated_rust_does() {
    let package = compile(SHAPES);
    let set = PackageSet::new();
    let iface = interface(&package, "shapes");
    let schema = ServiceSchema::new(&set, &package, iface);
    let request = schema
        .encode_request("echo", &json!({"value": everything(), "note": "hi"}))
        .expect("request");

    let modules = Path::new(env!("CARGO_TARGET_TMPDIR")).join("generated-python");
    std::fs::create_dir_all(&modules).expect("module dir");
    std::fs::write(
        modules.join("shapes.py"),
        bmux_plugin_schema::codegen_python::emit(&set, &package, iface).expect("module"),
    )
    .expect("write module");
    let mut python = Command::new("python3")
        .args(["-B", "-c", SCRIPT])
        .arg(&modules)
        .arg(root().join("packages/plugin-ui-python"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("python3");
    python
        .stdin
        .take()
        .expect("stdin")
        .write_all(hex(&request).as_bytes())
        .expect("send the request");
    let output = python.wait_with_output().expect("python3");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).expect("text");
    let lines: Vec<Vec<u8>> = text.lines().map(unhex).collect();
    let [contract, echo, ok, failed, nothing, unit] = lines.as_slice() else {
        panic!("six lines: {text}");
    };

    assert_eq!(*contract, schema.identity());
    let answer = |operation, payload| schema.decode_response(operation, payload).expect(operation);
    // Maps have no order, so the request is compared as what it says.
    assert_eq!(echo.len(), request.len());
    assert_eq!(answer("echo", ok), json!({"Ok": everything()}));
    assert_eq!(
        answer("echo", failed),
        json!({"Err": {"circle": {"radius": 1.0}}})
    );
    assert_eq!(
        *nothing,
        schema
            .encode_request("nothing", &Value::Null)
            .expect("nothing")
    );
    assert_eq!(answer("nothing", unit), Value::Null);
}
