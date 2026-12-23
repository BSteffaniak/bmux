//! A dependency-free differential fuzzer for `bmux_js`.
//!
//! A seeded generator writes random programs over the deterministic parts of the language
//! (no clocks, randomness, error message text, function source or locale data). Each program
//! records the value (or thrown error constructor) of every statement in a canonical text
//! form, and the fuzzer compares that text:
//!
//! * `--mode differential` (default): `bmux_js` against QuickJS;
//! * `--mode gc-stress`: `bmux_js` normally against `bmux_js` collecting every few allocated
//!   bytes, which turns a missing root into a different result or a crash;
//! * `--mode two-document`: `bmux_js` as a process's first document against later documents
//!   (the frozen atom base, the process's code cache, and a realm image once there is one),
//!   after checking that their realms dump alike.
//!
//! ```sh
//! cargo test --release -p bmux_web_api --features quickjs,bmux_js --test fuzz_differential -- \
//!     --seconds 600 [--seed 1] [--mode gc-stress] [--out DIR] [--print SEED]
//! ```
//!
//! A mismatch is written to `--out` (default `target/fuzz`) as `<seed>.js` with both outputs,
//! and the run fails. `--mode bytecode-mutation` compiles each program to
//! code-cache bytes, damages them a few bytes at a time and loads the result: the loader and
//! the bytecode verifier must reject it or the engine must run it to some completion, never
//! crash; panics (memory-safe, but a host would lose its document) are counted and fail the
//! run under `--strict`. Without arguments the test runs a short smoke pass (a few hundred programs).

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n.max(1) as u64)).unwrap_or(0)
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

const PRELUDE: &str = r#"
var __out = [];
function __show(v, d) {
  d = d || 0;
  if (d > 4) return "...";
  var t = typeof v;
  if (t === "number") return Object.is(v, -0) ? "-0" : String(v);
  if (t === "bigint") return String(v) + "n";
  if (t === "string") return JSON.stringify(v);
  if (t === "symbol") return "Symbol(" + (v.description === undefined ? "" : v.description) + ")";
  if (t === "function") return "function";
  if (t === "undefined") return "undefined";
  if (t === "boolean") return String(v);
  if (v === null) return "null";
  if (Array.isArray(v)) {
    var parts = [];
    for (var i = 0; i < v.length && i < 24; i++) parts.push(i in v ? __show(v[i], d + 1) : "hole");
    return "[" + parts.join(",") + (v.length > 24 ? ",+" + (v.length - 24) : "") + "]";
  }
  if (v instanceof Map) {
    var m = [];
    v.forEach(function (val, key) { m.push(__show(key, d + 1) + "=>" + __show(val, d + 1)); });
    return "Map{" + m.join(",") + "}";
  }
  if (v instanceof Set) {
    var s = [];
    v.forEach(function (val) { s.push(__show(val, d + 1)); });
    return "Set{" + s.join(",") + "}";
  }
  if (v instanceof Error) return "Error:" + v.name;
  var keys = Object.keys(v);
  var out = [];
  for (var k = 0; k < keys.length && k < 24; k++) out.push(JSON.stringify(keys[k]) + ":" + __show(v[keys[k]], d + 1));
  return "{" + out.join(",") + "}";
}
function __rec(f) {
  try {
    __out.push(__show(f()));
  } catch (e) {
    __out.push("throw " + (e !== null && typeof e === "object" && typeof e.constructor === "function" ? e.constructor.name : __show(e)));
  }
}
"#;

/// The random program writer.
struct Gen {
    rng: Rng,
    vars: usize,
    funcs: usize,
    depth: usize,
}

impl Gen {
    fn number(&mut self) -> String {
        let small = || {
            [
                "0", "1", "2", "3", "7", "10", "-1", "-5", "255", "256", "1024",
            ]
        };
        match self.rng.below(10) {
            0 => self
                .rng
                .pick(&[
                    "NaN",
                    "Infinity",
                    "-Infinity",
                    "-0",
                    "0.5",
                    "-0.5",
                    "1.5",
                    "2.5",
                ])
                .into(),
            1 => self
                .rng
                .pick(&[
                    "0.1",
                    "0.2",
                    "0.3",
                    "1e21",
                    "1e-7",
                    "123.456",
                    "1.7976931348623157e308",
                    "5e-324",
                ])
                .into(),
            2 => self
                .rng
                .pick(&[
                    "2147483647",
                    "2147483648",
                    "-2147483649",
                    "4294967295",
                    "9007199254740993",
                    "0x7fffffff",
                    "0b1011",
                    "0o17",
                ])
                .into(),
            3 => format!("{}.{}", self.rng.below(1000), self.rng.below(1000)),
            _ => self.rng.pick(&small()).into(),
        }
    }

    fn string(&mut self) -> String {
        self.rng
            .pick(&[
                "\"\"",
                "\"abc\"",
                "\"12\"",
                "\" 1e3 \"",
                "\"0x1f\"",
                "\"é\"",
                "\"\\u{1F600}x\"",
                "\"a,b,c\"",
                "\"Hello World\"",
                "\"  pad \"",
                "\"-0\"",
                "\"true\"",
                "\"null\"",
                "\"\\n\\t\"",
                "\"ABCdef\"",
                "\"ß\"",
                "\"İı\"",
                "\"\\uD800\"",
            ])
            .into()
    }

    fn literal(&mut self) -> String {
        match self.rng.below(12) {
            0..=3 => self.number(),
            4..=6 => self.string(),
            7 => self.rng.pick(&["true", "false"]).into(),
            8 => self.rng.pick(&["null", "undefined"]).into(),
            9 => self
                .rng
                .pick(&[
                    "0n",
                    "1n",
                    "-7n",
                    "123456789012345678901234567890n",
                    "2n ** 64n",
                ])
                .into(),
            10 if self.vars > 0 => format!("v{}", self.rng.below(self.vars)),
            _ => self.number(),
        }
    }

    fn array(&mut self) -> String {
        let n = self.rng.below(5);
        let items: Vec<String> = (0..n).map(|_| self.expr()).collect();
        if self.rng.chance(10) {
            return format!("[{}, , {}]", items.join(", "), self.literal());
        }
        format!("[{}]", items.join(", "))
    }

    fn object(&mut self) -> String {
        let n = self.rng.below(4);
        let keys = ["a", "b", "c", "1", "\"x y\"", "length", "2"];
        let mut items: Vec<String> = (0..n)
            .map(|_| {
                let k = keys[self.rng.below(keys.len())];
                let v = self.expr();
                format!("{k}: {v}")
            })
            .collect();
        if self.rng.chance(15) {
            let v = self.expr();
            items.push(format!("get g() {{ return {v}; }}"));
        }
        if self.rng.chance(10) {
            items.push(format!("...{}", self.array()));
        }
        format!("({{{}}})", items.join(", "))
    }

    fn call(&mut self) -> String {
        let a = self.expr();
        let b = self.expr();
        match self.rng.below(66) {
            0 => format!(
                "Math.{}({a})",
                self.rng.pick(&[
                    "floor", "ceil", "abs", "sign", "trunc", "round", "sqrt", "fround", "clz32"
                ])
            ),
            1 => format!("Math.{}({a}, {b})", self.rng.pick(&["max", "min", "imul"])),
            2 => format!("String({a})"),
            3 => format!("Number({a})"),
            4 => format!(
                "parseInt({a}, {})",
                self.rng.pick(&["undefined", "2", "10", "16", "36", "0"])
            ),
            5 => format!("parseFloat({a})"),
            // Radix conversion of non-integers or huge values is implementation-approximated.
            6 => format!(
                "(Math.trunc(Number({a})) % 1e15 || 0).toString({})",
                self.rng.pick(&["2", "8", "16", "36"])
            ),
            7 => format!("Number({a}).toFixed({})", self.rng.below(8)),
            8 => format!("Number({a}).toPrecision({})", 1 + self.rng.below(10)),
            9 => format!("Number({a}).toExponential({})", self.rng.below(6)),
            10 => format!(
                "String({a}).slice({}, {})",
                self.rng.below(4),
                self.rng.below(6)
            ),
            11 => format!("String({a}).indexOf(String({b}))"),
            12 => format!("String({a}).padStart({}, \"*\")", self.rng.below(8)),
            13 => format!(
                "String({a}).split({})",
                self.rng.pick(&["\"\"", "\",\"", "\"b\"", "/,/"])
            ),
            14 => format!(
                "String({a}).replace({}, {})",
                self.rng.pick(&["\"a\"", "/[a-c]/g", "/(\\d)/"]),
                self.rng.pick(&["\"$&$&\"", "\"-\"", "\"$1\""])
            ),
            15 => format!(
                "String({a}).{}()",
                self.rng.pick(&[
                    "toUpperCase",
                    "toLowerCase",
                    "trim",
                    "trimStart",
                    "normalize",
                    "at"
                ])
            ),
            16 => format!("String({a}).codePointAt({})", self.rng.below(3)),
            17 => format!("String({a}).repeat({})", self.rng.below(3)),
            18 => format!(
                "Array.from({{length: {}}}, (_, i) => i * {})",
                self.rng.below(6),
                self.number()
            ),
            19 => format!("{}.map((x, i) => {})", self.array(), self.small_expr("x")),
            20 => format!("{}.filter((x) => {})", self.array(), self.small_expr("x")),
            21 => format!(
                "{}.reduce((s, x) => s + x, {})",
                self.array(),
                self.literal()
            ),
            22 => format!("{}.concat({}, {})", self.array(), self.array(), a),
            23 => format!(
                "{}.join({})",
                self.array(),
                self.rng.pick(&["", "\"-\"", "undefined", "null"])
            ),
            24 => format!(
                "{}.slice({}, {})",
                self.array(),
                self.rng.below(3),
                self.rng.pick(&["-1", "2", "undefined"])
            ),
            25 => format!("{}.sort()", self.array()),
            // A comparator must be consistent (no NaN) for the order to be defined.
            26 => format!(
                "[{}].sort((x, y) => x - y)",
                (0..self.rng.below(6))
                    .map(|_| self.rng.below(50).to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            27 => format!("{}.indexOf({a})", self.array()),
            28 => format!("{}.includes({a})", self.array()),
            29 => format!(
                "[{a}, [{b}, [{a}]]].flat({})",
                self.rng.pick(&["", "Infinity", "1"])
            ),
            30 => format!("Object.keys({})", self.object()),
            31 => format!("Object.entries({})", self.object()),
            32 => format!("Object.assign({}, {})", self.object(), self.object()),
            33 => format!("JSON.stringify({a})"),
            34 => format!("JSON.parse(JSON.stringify({}))", self.object()),
            35 => format!("[...new Set({})]", self.array()),
            36 => format!("new Map([[{a}, {b}], [{b}, {a}]])"),
            37 => format!("`${{{a}}}|${{{b}}}`"),
            38 => format!("[{a}, {b}].findLast((x) => {})", self.small_expr("x")),
            39 => format!("[{a}, {b}].toSorted()"),
            40 => format!("Object.fromEntries([[\"k\", {a}], [\"j\", {b}]])"),
            41 => format!("Array.isArray({a})"),
            42 => format!("Number.isInteger({a})"),
            43 => format!(
                "String.fromCharCode({}, {})",
                self.rng.below(200),
                self.rng.below(70000)
            ),
            44 => format!("/(\\w)(\\d)?/.exec(String({a}))"),
            45 => format!("String({a}).match(/[a-z]+/g)"),
            46 => format!("[...String({a}).matchAll(/./gu)].length"),
            47 => format!(
                "JSON.stringify({}, null, {})",
                self.object(),
                self.rng.pick(&["2", "\"\\t\"", "0"])
            ),
            48 => format!("JSON.stringify({a}, (k, v) => typeof v === \"number\" ? v + 1 : v)"),
            49 => format!(
                "new Date(Date.UTC({}, {}, {})).toISOString()",
                1960 + self.rng.below(100),
                self.rng.below(12),
                1 + self.rng.below(28)
            ),
            50 => format!(
                "new Date({}).getTime()",
                self.rng.pick(&[
                    "0",
                    "8.64e15",
                    "8.64e15 + 1",
                    "-1",
                    "\"2020-02-30\"",
                    "\"2020-01-01T00:00:00Z\""
                ])
            ),
            51 => format!(
                "Array.from(new Uint8Array([{}, {}, 300, -1]))",
                self.rng.below(300),
                self.rng.below(300)
            ),
            52 => format!("new Float64Array([{a}, {b}]).map((x) => x * 2).join()"),
            53 => format!(
                "(() => {{ const o = {}; Object.defineProperty(o, \"q\", {{ value: {a}, enumerable: false }}); return [o.q, Object.keys(o), JSON.stringify(o)]; }})()",
                self.object()
            ),
            54 => format!(
                "(() => {{ const o = {}; delete o.a; return o; }})()",
                self.object()
            ),
            55 => format!(
                "(() => {{ const a = {}; a.length = {}; return a; }})()",
                self.array(),
                self.rng.below(5)
            ),
            56 => format!("Symbol.for(String({a})).description"),
            57 => format!("Object.getOwnPropertyNames({}).length", self.object()),
            58 => format!(
                "new Proxy({}, {{ get: (t, k) => k in t ? t[k] : \"miss\" }}).zz",
                self.object()
            ),
            59 => format!("Reflect.ownKeys({})", self.object()),
            60 => format!("String.raw`a\\n${{{a}}}`"),
            61 => format!(
                "(function () {{ return arguments.length + typeof this; }}).call({a}, {b}, {a})"
            ),
            62 => format!(
                "(() => {{ let n = 0; outer: for (const x of [1, 2, 3]) {{ for (const y of [1, 2]) {{ if (x * y > {}) break outer; n += x * y; }} }} return n; }})()",
                self.rng.below(6)
            ),
            63 => format!("Number.parseFloat(String({a})).toString()"),
            64 => format!("[{a}, {b}].with(0, {b})"),
            _ => format!("Object.groupBy([1, 2, 3, {a}], (x) => x % 2 ? \"odd\" : \"even\")"),
        }
    }

    /// An expression over `x` (callbacks).
    fn small_expr(&mut self, x: &str) -> String {
        match self.rng.below(6) {
            0 => format!("{x} * 2"),
            1 => format!("typeof {x} === \"number\""),
            2 => format!("{x} + \"\""),
            3 => format!("!{x}"),
            4 => format!("{x} > {}", self.number()),
            _ => x.to_string(),
        }
    }

    fn function_expr(&mut self) -> String {
        match self.rng.below(9) {
            0 => format!(
                "(([p, q = {}], {{r}}) => [p, q, r])({}, {})",
                self.literal(),
                self.array(),
                self.object()
            ),
            1 => format!(
                "((...rest) => rest.length + String(rest))({}, {})",
                self.expr(),
                self.expr()
            ),
            2 => format!(
                "(function* () {{ yield {}; yield* [{}, {}]; }})().next().value",
                self.expr(),
                self.expr(),
                self.expr()
            ),
            3 => format!(
                "[...(function* () {{ yield {}; return {}; }})()]",
                self.expr(),
                self.expr()
            ),
            4 => format!(
                "(() => {{ let s = {}; for (let i = 0; i < {}; i++) {{ s = s + i * {}; if (i === 3) continue; }} return s; }})()",
                self.literal(),
                self.rng.below(8),
                self.number()
            ),
            5 => format!(
                "(() => {{ try {{ {}; return \"ok\"; }} catch (e) {{ return e instanceof TypeError; }} finally {{ }} }})()",
                self.expr()
            ),
            6 => format!(
                "(() => {{ class A {{ constructor(v) {{ this.v = v; }} get w() {{ return this.v; }} static s() {{ return {}; }} }} class B extends A {{ get w() {{ return [super.w, {}]; }} }} return [new B({}).w, B.s()]; }})()",
                self.expr(),
                self.expr(),
                self.expr()
            ),
            7 => format!(
                "(() => {{ switch ({}) {{ case 1: return \"one\"; case \"abc\": return \"abc\"; default: return \"other\"; }} }})()",
                self.expr()
            ),
            _ if self.funcs > 0 => format!(
                "f{}({}, {})",
                self.rng.below(self.funcs),
                self.expr(),
                self.expr()
            ),
            _ => format!("(({}) => {})({})", "z", self.small_expr("z"), self.expr()),
        }
    }

    fn expr(&mut self) -> String {
        if self.depth > 3 {
            return self.literal();
        }
        self.depth += 1;
        let e = match self.rng.below(20) {
            0..=4 => self.literal(),
            5 => self.array(),
            6 => self.object(),
            7..=8 => {
                let op = self.rng.pick(&[
                    "+", "-", "*", "/", "%", "**", "<<", ">>", ">>>", "&", "|", "^", "==", "===",
                    "!=", "<", "<=", ">", "&&", "||", "??",
                ]);
                if op == "**" {
                    // Number exponentiation is implementation-approximated (engines' `pow`
                    // differ in the last bit): only exact cases, plus BigInt and mixed operands.
                    let base = self.rng.pick(&[
                        "-3", "-2", "0", "1", "2", "3", "7", "0.5", "2n", "-3n", "0n",
                    ]);
                    let exp = self.rng.pick(&["0", "1", "2", "5", "9", "3n", "0n", "-1n"]);
                    format!("({base} ** {exp})")
                } else {
                    let a = self.expr();
                    let b = self.expr();
                    format!("({a} {op} {b})")
                }
            }
            9 => {
                let op = self.rng.pick(&["-", "+", "!", "~", "typeof ", "void "]);
                format!("({op}({}))", self.expr())
            }
            10 => format!("({} ? {} : {})", self.expr(), self.expr(), self.expr()),
            11 => format!(
                "({})?.{}",
                self.expr(),
                self.rng.pick(&["a", "length", "b?.c", "[0]"])
            ),
            12 => format!(
                "({})[{}]",
                self.expr(),
                self.rng.pick(&["0", "\"a\"", "\"length\"", "-1", "1.5"])
            ),
            13..=16 => self.call(),
            _ => self.function_expr(),
        };
        self.depth -= 1;
        e
    }

    fn program(&mut self) -> String {
        let mut src = String::from(PRELUDE);
        let n = 4 + self.rng.below(14);
        for _ in 0..n {
            match self.rng.below(10) {
                0 => {
                    let body = self.expr();
                    let _ = writeln!(src, "function f{}(a, b) {{ return {body}; }}", self.funcs);
                    self.funcs += 1;
                }
                1..=3 => {
                    let e = self.expr();
                    let v = self.vars;
                    let _ = writeln!(
                        src,
                        "var v{v}; try {{ v{v} = {e}; }} catch (e) {{}}\n__rec(() => v{v});"
                    );
                    self.vars += 1;
                }
                _ => {
                    let e = self.expr();
                    let _ = writeln!(src, "__rec(() => {e});");
                }
            }
        }
        src.push_str("__out.join(\"\\n\");\n");
        src
    }
}

fn generate(seed: u64) -> String {
    Gen {
        rng: Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
        vars: 0,
        funcs: 0,
        depth: 0,
    }
    .program()
}

/// Runs a program on `bmux_js` (optionally collecting every `gc` bytes).
fn run_bmux(src: &str, gc: Option<usize>) -> String {
    let result = std::panic::catch_unwind(|| {
        let mut rt = bmux_js::Runtime::new(bmux_js::RuntimeOptions {
            max_steps: Some(20_000_000),
            max_heap_bytes: Some(256 << 20),
            ..bmux_js::RuntimeOptions::default()
        });
        rt.set_gc_interval(gc);
        // Bounds besides steps and heap: wall time (a program the bounds miss is a finding).
        rt.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
        match rt.eval_script(src, "fuzz.js") {
            Ok(v) => rt.display_value(&v),
            Err(bmux_js::JsError::Terminated(_)) => "<terminated>".to_string(),
            Err(e) => format!("<error {}>", e.error_name()),
        }
    });
    result.unwrap_or_else(|_| "<panic>".to_string())
}

/// Runs a program on `node --jitless` (`BMUX_BENCH_NODE`, as `scripts/bench-js-engines.sh`
/// sets it), the tie-breaker for a mismatch: `None` without node.
fn run_node(src: &str, dir: &std::path::Path) -> Option<String> {
    let node = std::env::var_os("BMUX_BENCH_NODE")?;
    let file = dir.join("node-tiebreak.js");
    let body = src.replace(
        "__out.join(\"\\n\");\n",
        "process.stdout.write(__out.join(\"\\n\"));\n",
    );
    std::fs::create_dir_all(dir).ok()?;
    std::fs::write(&file, body).ok()?;
    let out = std::process::Command::new(node)
        .arg("--jitless")
        .arg(&file)
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Runs a program on QuickJS.
fn run_quickjs(src: &str) -> String {
    let Ok(rt) = rquickjs::Runtime::new() else {
        return "<no runtime>".into();
    };
    rt.set_memory_limit(256 << 20);
    let budget = std::rc::Rc::new(std::cell::Cell::new(2_000_000u64));
    let b = budget.clone();
    rt.set_interrupt_handler(Some(Box::new(move || {
        let left = b.get();
        b.set(left.saturating_sub(1));
        left == 0
    })));
    let Ok(ctx) = rquickjs::Context::full(&rt) else {
        return "<no context>".into();
    };
    ctx.with(|ctx| {
        // A sloppy-mode global script, as `bmux_js::Runtime::eval_script` runs it.
        let mut options = rquickjs::context::EvalOptions::default();
        options.global = true;
        options.strict = false;
        match ctx.eval_with_options::<rquickjs::Coerced<String>, _>(src, options) {
            Ok(s) => s.0,
            Err(rquickjs::Error::Exception) => {
                let e = ctx.catch();
                if budget.get() == 0 {
                    return "<terminated>".to_string();
                }
                let name = e
                    .as_object()
                    .and_then(|o| o.get::<_, rquickjs::Object>("constructor").ok())
                    .and_then(|c| c.get::<_, String>("name").ok())
                    .unwrap_or_default();
                format!("<error {name}>")
            }
            Err(e) => format!("<error {e}>"),
        }
    })
}

struct Args {
    seconds: u64,
    seed: u64,
    gc: bool,
    mutate: bool,
    huge: bool,
    two_document: bool,
    out: PathBuf,
    print: Option<u64>,
    count: Option<u64>,
}

fn args() -> Args {
    let mut a = Args {
        seconds: 0,
        seed: 1,
        gc: false,
        mutate: false,
        huge: false,
        two_document: false,
        out: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/fuzz"),
        print: None,
        count: None,
    };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < argv.len() {
        let next = argv.get(i + 1).cloned().unwrap_or_default();
        match argv[i].as_str() {
            "--seconds" => a.seconds = next.parse().unwrap_or(60),
            "--seed" => a.seed = next.parse().unwrap_or(1),
            "--mode" => {
                a.gc = next == "gc-stress";
                a.mutate = next == "bytecode-mutation";
                a.huge = next == "huge-lengths";
                a.two_document = next == "two-document";
            }
            "--out" => a.out = PathBuf::from(next),
            "--print" => a.print = next.parse().ok(),
            "--count" => a.count = next.parse().ok(),
            _ => {
                i += 1;
                continue;
            }
        }
        i += 2;
    }
    a
}

fn main() {
    // A test runner listing tests (`--list`, as nextest does) gets none: this harness runs
    // only on request, and any other output breaks the runner's listing.
    if std::env::args().any(|a| a == "--list") {
        return;
    }
    let a = args();
    if let Some(seed) = a.print {
        let src = generate(seed);
        println!(
            "{src}\n// bmux_js:\n{}\n// quickjs:\n{}",
            run_bmux(&src, None),
            run_quickjs(&src)
        );
        return;
    }
    if a.mutate {
        mutation_main(&a);
        return;
    }
    if a.huge {
        huge_main(&a);
        return;
    }
    if a.two_document {
        two_document_main(&a);
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(a.seconds);
    let limit = a
        .count
        .unwrap_or(if a.seconds == 0 { 300 } else { u64::MAX });
    let mut failures = 0;
    let mut quickjs_only = 0;
    let mut seed = a.seed;
    let mut runs = 0u64;
    while runs < limit && (a.seconds == 0 || Instant::now() < deadline) {
        let src = generate(seed);
        let ours = run_bmux(&src, None);
        let theirs = if a.gc {
            run_bmux(&src, Some(4096))
        } else {
            run_quickjs(&src)
        };
        if ours != theirs && !(ours == "<terminated>" || theirs == "<terminated>") {
            // A third engine decides whether QuickJS is the one that deviates.
            if !a.gc && run_node(&src, &a.out).is_some_and(|n| n == ours) {
                quickjs_only += 1;
                seed += 1;
                runs += 1;
                continue;
            }
            failures += 1;
            let _ = std::fs::create_dir_all(&a.out);
            let report = format!(
                "{src}\n/* bmux_js:\n{ours}\n*/\n/* {}:\n{theirs}\n*/\n",
                if a.gc { "gc-stress" } else { "quickjs" }
            );
            let _ = std::fs::write(a.out.join(format!("{seed}.js")), report);
            println!("MISMATCH seed {seed}");
            if failures >= 20 {
                break;
            }
        }
        seed += 1;
        runs += 1;
    }
    println!(
        "{runs} programs, {failures} mismatches, {quickjs_only} where node agrees with bmux_js ({} mode)",
        if a.gc { "gc-stress" } else { "differential" }
    );
    assert_eq!(failures, 0, "mismatches written to {}", a.out.display());
}

/// Script-controlled sizes for `--mode huge-lengths`.
const HUGE: &[&str] = &[
    "2 ** 32 - 1",
    "2 ** 53 - 1",
    "2 ** 31",
    "2 ** 30",
    "2 ** 28",
    "4294967295",
];

/// Builtins over an array-like (any of them may run as long as the length says): name and
/// arguments.
const ARRAY_OPS: &[(&str, &str)] = &[
    ("fill", "0"),
    ("join", ""),
    ("toString", ""),
    ("toLocaleString", ""),
    ("indexOf", "1"),
    ("lastIndexOf", "1"),
    ("includes", "1"),
    ("copyWithin", "0, 1"),
    ("reverse", ""),
    ("unshift", "1"),
    ("shift", ""),
    ("splice", "0, 1"),
    ("forEach", "() => {}"),
    ("every", "() => true"),
    ("some", "() => false"),
    ("reduce", "(a) => a, 0"),
    ("reduceRight", "(a) => a, 0"),
    ("find", "() => false"),
    ("filter", "() => false"),
    ("map", "() => 0"),
    ("flat", ""),
    ("flatMap", "(x) => x"),
    ("sort", ""),
    ("toSorted", ""),
    ("toReversed", ""),
    ("with", "0, 1"),
    ("toSpliced", "0, 0"),
    ("slice", ""),
    ("push", "1"),
    ("pop", ""),
    ("concat", "[1]"),
    ("at", "-1"),
    ("findLastIndex", "() => false"),
];

/// A program that hands builtins a huge script-controlled size.
fn huge_program(seed: u64) -> String {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let n = rng.pick(HUGE);
    let (op, args) = ARRAY_OPS[rng.below(ARRAY_OPS.len())];
    let comma_args = if args.is_empty() {
        String::new()
    } else {
        format!(", {args}")
    };
    match rng.below(11) {
        0 => format!("var a = []; a.length = {n}; a.{op}({args}); 0"),
        1 => format!("Array.prototype.{op}.call({{ length: {n} }}{comma_args}); 0"),
        2 => format!("Array.from({{ length: {n} }}).length"),
        3 => format!(
            "'ab'.{}({n}).length",
            rng.pick(&["repeat", "padStart", "padEnd"])
        ),
        4 => format!("String.fromCharCode.apply(null, {{ length: {n} }}).length"),
        5 => format!("var a = []; a.length = {n}; JSON.stringify(a).length"),
        6 => format!("var a = []; a.length = {n}; [...a].length"),
        7 => format!(
            "new {}({n}).length",
            rng.pick(&["Uint8Array", "Float64Array", "Int32Array", "Array"])
        ),
        8 => "var s = 'xy'; for (var i = 0; i < 64; i++) s += s; s.length".to_string(),
        9 => format!("Math.max.apply(null, {{ length: {n} }})"),
        _ => format!("Array.prototype.join.call({{ length: {n} }}, 'abc').length"),
    }
}

/// `--mode huge-lengths`: programs that hand builtins huge script-controlled sizes must end
/// (any way) within the runtime's bounds: none may hang, run past the deadline or panic.
fn huge_main(a: &Args) {
    let deadline = Instant::now() + Duration::from_secs(a.seconds);
    let limit = a
        .count
        .unwrap_or(if a.seconds == 0 { 200 } else { u64::MAX });
    let (mut runs, mut seed) = (0u64, a.seed);
    while runs < limit && (a.seconds == 0 || Instant::now() < deadline) {
        let src = huge_program(seed);
        let job = src.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut rt = bmux_js::Runtime::new(bmux_js::RuntimeOptions {
                max_steps: Some(2_000_000),
                max_heap_bytes: Some(64 << 20),
                ..bmux_js::RuntimeOptions::default()
            });
            rt.set_deadline(Some(Instant::now() + Duration::from_secs(5)));
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rt.eval_script(&job, "huge.js").is_ok()
            }));
            let _ = tx.send(outcome.is_ok());
        });
        // A hang or a panic ends the run here (a stuck thread cannot be stopped).
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(true) => {}
            Ok(false) => panic!("seed {seed} panicked: {src}"),
            Err(_) => panic!("seed {seed} ran past the bounds: {src}"),
        }
        seed += 1;
        runs += 1;
    }
    println!("{runs} programs within the bounds (huge-lengths mode)");
}

/// A script code cache that hands out one buffer of damaged bytes (the same shared buffer to
/// every runtime, as a real cache does) and keeps nothing offered to it.
struct DamagedCache(std::sync::Arc<[u8]>);

impl bmux_js::ModuleCodeCache for DamagedCache {
    fn lookup(&self, _: &str) -> Option<std::sync::Arc<[u8]>> {
        Some(self.0.clone())
    }

    fn store(&self, _: &str, _: Vec<u8>) {}
}

/// `--mode bytecode-mutation`: every program's code-cache bytes are damaged (a few random
/// bytes replaced, flipped or nudged) and loaded again, many times per program, on their own
/// and as a code cache's shared bytes in two runtimes.
fn mutation_main(a: &Args) {
    let strict = std::env::args().any(|x| x == "--strict");
    let trace = std::env::args().any(|x| x == "--trace");
    // `--only SEED K`: just that damaged load.
    let argv: Vec<String> = std::env::args().collect();
    let only = argv.iter().position(|x| x == "--only").and_then(|i| {
        Some((
            argv.get(i + 1)?.parse::<u64>().ok()?,
            argv.get(i + 2)?.parse::<u64>().ok()?,
        ))
    });
    let deadline = Instant::now() + Duration::from_secs(a.seconds);
    let limit = a
        .count
        .unwrap_or(if a.seconds == 0 { 40 } else { u64::MAX });
    let (mut programs, mut loads, mut accepted, mut panics) = (0u64, 0u64, 0u64, 0u64);
    let mut seed = a.seed;
    let mut first_panics = Vec::new();
    // Panics are expected outcomes here; keep their messages out of the output.
    let hook = std::panic::take_hook();
    if !trace {
        std::panic::set_hook(Box::new(|_| {}));
    }
    while programs < limit && (a.seconds == 0 || Instant::now() < deadline) {
        let src = generate(seed);
        let mut rt = bmux_js::Runtime::new(bmux_js::RuntimeOptions::default());
        let (_, bytes) = rt.eval_script_keeping_bytes(&src, "fuzz.js");
        drop(rt);
        let Some(bytes) = bytes else {
            seed += 1;
            programs += 1;
            continue;
        };
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for k in 0..64 {
            if trace {
                eprintln!("load {seed} {k}");
            }
            let mut m = bytes.clone();
            for _ in 0..=rng.below(3) {
                let at = rng.below(m.len());
                match rng.below(3) {
                    0 => m[at] = u8::try_from(rng.below(256)).unwrap_or(0),
                    1 => m[at] ^= 1 << rng.below(8),
                    _ => m[at] = m[at].wrapping_add(if rng.below(2) == 0 { 1 } else { 255 }),
                }
            }
            if only.is_some_and(|(s, o)| s != seed || o != k) {
                continue;
            }
            loads += 1;
            let outcome = std::panic::catch_unwind(|| {
                let bounded = || {
                    let rt = bmux_js::Runtime::new(bmux_js::RuntimeOptions {
                        max_steps: Some(200_000),
                        max_heap_bytes: Some(64 << 20),
                        ..bmux_js::RuntimeOptions::default()
                    });
                    rt.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
                    rt
                };
                let accepted = bounded().eval_script_bytes(&m, &src).is_some();
                // The same damaged bytes as a code cache's, shared by two runtimes: the
                // first checks each body it runs, the second takes the process's verdict.
                let shared = std::rc::Rc::new(DamagedCache(m.as_slice().into()));
                for _ in 0..2 {
                    let mut rt = bounded();
                    rt.set_script_code_cache(Some(shared.clone()));
                    let _ = rt.eval_script(&src, "fuzz.js");
                }
                accepted
            });
            match outcome {
                Ok(true) => accepted += 1,
                Ok(false) => {}
                Err(_) => {
                    panics += 1;
                    if first_panics.len() < 10 {
                        first_panics.push(seed);
                    }
                }
            }
        }
        seed += 1;
        programs += 1;
    }
    std::panic::set_hook(hook);
    println!(
        "{programs} programs, {loads} damaged loads, {accepted} accepted and run, {panics} panics (seeds {first_panics:?}) (bytecode-mutation mode)"
    );
    assert!(!strict || panics == 0, "{panics} panics");
}

/// A process's script code cache as a host keeps one: every runtime offered a script's code
/// shares the buffer it keeps.
#[derive(Default)]
struct SharedCache(std::cell::RefCell<std::collections::BTreeMap<String, CachedCode>>);

/// A cached script's shared code bytes and source.
type CachedCode = (std::sync::Arc<[u8]>, std::sync::Arc<str>);

impl bmux_js::ModuleCodeCache for SharedCache {
    fn lookup(&self, source: &str) -> Option<std::sync::Arc<[u8]>> {
        self.0.borrow().get(source).map(|(bytes, _)| bytes.clone())
    }

    fn lookup_shared(&self, source: &str) -> Option<(std::sync::Arc<[u8]>, std::sync::Arc<str>)> {
        self.0.borrow().get(source).cloned()
    }

    fn store(&self, source: &str, bytes: Vec<u8>) {
        self.store_blob(&std::sync::Arc::from(source), bytes.into());
    }

    fn store_blob(&self, source: &std::sync::Arc<str>, bytes: std::sync::Arc<[u8]>) {
        self.0
            .borrow_mut()
            .insert(source.to_string(), (bytes, source.clone()));
    }
}

/// What every document of a process runs before its own scripts, standing in for the web
/// platform's prelude: it names many properties (they end up in the frozen atom base) and
/// leaves a few globals behind.
const DEFINITIONS: &str = r#"
(function (G) {
  "use strict";
  class Node { constructor(id) { this.id = id; } get firstChild() { return null; } }
  class Element extends Node { getAttribute(name) { return name; } }
  const registry = new Map([["div", Element]]);
  G.Node = Node;
  G.Element = Element;
  G.__lookup = (tag) => registry.get(tag) || Node;
  G.__names = Object.getOwnPropertyNames(G).length;
})(globalThis);
"#;

/// The process's frozen atom base, frozen from the first document after its definitions (as
/// the web platform freezes it after a setup).
fn atom_base() -> std::sync::Arc<bmux_js::atoms::AtomBase> {
    static BASE: std::sync::OnceLock<std::sync::Arc<bmux_js::atoms::AtomBase>> =
        std::sync::OnceLock::new();
    BASE.get_or_init(|| {
        let mut rt = bmux_js::Runtime::new(bmux_js::RuntimeOptions::default());
        rt.eval_script(DEFINITIONS, "definitions.js")
            .expect("the definitions run");
        std::sync::Arc::new(rt.freeze_atoms())
    })
    .clone()
}

/// How a document's realm is made.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Realm {
    /// Built from scratch, on the runtime's own atom table: the first document of a process.
    Fresh,
    /// On the frozen atom base: a later document. The first such runtime builds its realm
    /// and captures the process's realm image; the others copy their realm from it.
    Later,
}

/// A bounded runtime for one document, its realm made as `realm` says, with `cache` as its
/// script code cache, after the definitions.
fn document(realm: Realm, cache: &std::rc::Rc<SharedCache>) -> bmux_js::Runtime {
    let mut rt = bmux_js::Runtime::new(bmux_js::RuntimeOptions {
        max_steps: Some(20_000_000),
        max_heap_bytes: Some(256 << 20),
        atom_base: (realm == Realm::Later).then(atom_base),
        ..bmux_js::RuntimeOptions::default()
    });
    rt.set_script_code_cache(Some(
        cache.clone() as std::rc::Rc<dyn bmux_js::ModuleCodeCache>
    ));
    rt.eval_script(DEFINITIONS, "definitions.js")
        .expect("the definitions run");
    rt.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    rt
}

/// Runs `src` as a document's script in a runtime from [`document`].
fn run_document(src: &str, realm: Realm, cache: &std::rc::Rc<SharedCache>) -> String {
    // A panic leaves only the cache behind, whose bytes the next runtime checks as any.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut rt = document(realm, cache);
        match rt.eval_script(src, "fuzz.js") {
            Ok(v) => rt.display_value(&v),
            Err(bmux_js::JsError::Terminated(_)) => "<terminated>".to_string(),
            Err(e) => format!("<error {}>", e.error_name()),
        }
    }))
    .unwrap_or_else(|_| "<panic>".to_string())
}

/// A canonical dump of everything reachable from the global object: per object (named by
/// the first path that reaches it, breadth first) its prototype, extensibility and each own
/// property's key, attributes and value (objects by name). Two realms built alike dump alike.
const REALM_DUMP: &str = r#"
(() => {
  const names = new Map();
  const queue = [];
  const out = [];
  const ref = (v, path) => {
    if (v === null) return "null";
    const t = typeof v;
    if (t !== "object" && t !== "function") {
      if (t === "symbol") return "symbol(" + String(v.description) + ")";
      if (t === "number" && Object.is(v, -0)) return "number:-0";
      return t + ":" + String(v);
    }
    if (!names.has(v)) { names.set(v, path); queue.push(v); }
    return "@" + names.get(v);
  };
  const keyText = (k) => typeof k === "symbol" ? "[" + String(k.description) + "]" : k;
  ref(globalThis, "globalThis");
  for (let i = 0; i < queue.length; i++) {
    const o = queue[i];
    const path = names.get(o);
    out.push(path + " " + typeof o + " proto=" + ref(Object.getPrototypeOf(o), path + ".__proto__")
      + (Object.isExtensible(o) ? "" : " sealed"));
    for (const k of Reflect.ownKeys(o)) {
      const d = Object.getOwnPropertyDescriptor(o, k);
      const at = path + "." + keyText(k);
      const flags = (d.enumerable ? "e" : "-") + (d.configurable ? "c" : "-")
        + ("value" in d ? (d.writable ? "w" : "-") : "a");
      const value = "value" in d ? ref(d.value, at)
        : "get=" + ref(d.get, at + "<get>") + " set=" + ref(d.set, at + "<set>");
      out.push("  " + keyText(k) + " " + flags + " " + value);
    }
  }
  return out.join("\n");
})()
"#;

/// The realm dump of a document's runtime, after its definitions.
fn realm_dump(realm: Realm) -> String {
    let cache = std::rc::Rc::new(SharedCache::default());
    let mut rt = document(realm, &cache);
    match rt.eval_script(REALM_DUMP, "dump.js") {
        Ok(v) => rt.display_value(&v),
        Err(e) => format!("<error {}>", e.error_name()),
    }
}

/// Fails the run, keeping both dumps, unless a later document's realm dumps as a first
/// document's.
fn compare_realms(fresh: &str, later: &str, a: &Args) {
    if fresh != later {
        let at = fresh
            .lines()
            .zip(later.lines())
            .position(|(x, y)| x != y)
            .unwrap_or_else(|| fresh.lines().count().min(later.lines().count()));
        let _ = std::fs::create_dir_all(&a.out);
        let _ = std::fs::write(a.out.join("realm-fresh.txt"), fresh);
        let _ = std::fs::write(a.out.join("realm-later.txt"), later);
        panic!(
            "the realms differ at line {at}: {:?} / {:?} (dumps in {})",
            fresh.lines().nth(at),
            later.lines().nth(at),
            a.out.display()
        );
    }
}

/// `--mode two-document`: each program runs as a process's first document would (a fresh
/// realm on its own atom table, compiling it) and as later documents do (on the frozen atom
/// base, their realm copied from the process's realm image; the first of them offering its
/// code to the process's cache, the second running the cached code). All three must agree,
/// and the realms must dump alike first.
fn two_document_main(a: &Args) {
    // The first later document builds its realm (and captures the image), the second copies
    // it: both must dump as a first document's does.
    let fresh = realm_dump(Realm::Fresh);
    for later in [realm_dump(Realm::Later), realm_dump(Realm::Later)] {
        compare_realms(&fresh, &later, a);
    }
    let deadline = Instant::now() + Duration::from_secs(a.seconds);
    let limit = a
        .count
        .unwrap_or(if a.seconds == 0 { 100 } else { u64::MAX });
    let (mut runs, mut failures, mut cached_runs) = (0u64, 0u64, 0u64);
    let mut seed = a.seed;
    while runs < limit && (a.seconds == 0 || Instant::now() < deadline) {
        let src = generate(seed);
        let cache = std::rc::Rc::new(SharedCache::default());
        let first = run_document(
            &src,
            Realm::Fresh,
            &std::rc::Rc::new(SharedCache::default()),
        );
        let offered = run_document(&src, Realm::Later, &cache);
        cached_runs += u64::from(cache.0.borrow().contains_key(&src));
        let cached = run_document(&src, Realm::Later, &cache);
        let terminated = [&first, &offered, &cached]
            .iter()
            .any(|out| out.as_str() == "<terminated>");
        if !terminated && (first != offered || first != cached) {
            failures += 1;
            let _ = std::fs::create_dir_all(&a.out);
            let report = format!(
                "{src}\n/* first document:\n{first}\n*/\n/* later document:\n{offered}\n*/\n/* later document, cached code:\n{cached}\n*/\n"
            );
            let _ = std::fs::write(a.out.join(format!("{seed}.js")), report);
            println!("MISMATCH seed {seed}");
            if failures >= 20 {
                break;
            }
        }
        seed += 1;
        runs += 1;
    }
    println!(
        "{runs} programs ({cached_runs} from cached code), {failures} mismatches, realms of {} lines alike (two-document mode)",
        fresh.lines().count()
    );
    assert_eq!(failures, 0, "mismatches written to {}", a.out.display());
}
