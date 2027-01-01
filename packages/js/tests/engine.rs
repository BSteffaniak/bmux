//! End-to-end evaluation tests.

use bmux_js::{Runtime, RuntimeOptions, Value};

fn eval(src: &str) -> String {
    let mut rt = Runtime::new(RuntimeOptions::default());
    match rt.eval_script(src, "test.js") {
        Ok(v) => {
            rt.run_jobs().unwrap();
            rt.display_value(&v)
        }
        Err(e) => format!("error: {e}"),
    }
}

#[track_caller]
fn check(src: &str, expected: &str) {
    assert_eq!(eval(src), expected, "{src}");
}

#[test]
fn arithmetic_and_variables() {
    check("1 + 2 * 3", "7");
    check("var x = 10; x += 5; x", "15");
    check("let a = 'a'; a + 1", "a1");
    check("2 ** 10", "1024");
    check("(5 % 3) + (-5 % 3)", "0");
    check("10n ** 20n", "100000000000000000000");
    check(
        "typeof null + typeof undefined + typeof 1n",
        "objectundefinedbigint",
    );
}

#[test]
fn functions_and_closures() {
    check("function f(a, b) { return a + b } f(1, 2)", "3");
    check(
        "function mk() { let n = 0; return () => ++n } const c = mk(); c(); c(); c()",
        "3",
    );
    check(
        "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2) } fib(15)",
        "610",
    );
    check("(function () { return arguments.length })(1, 2, 3)", "3");
    check(
        "((a, b = a + 1, ...rest) => [a, b, rest.length].join())(1)",
        "1,2,0",
    );
    check(
        "var fs = []; for (let i = 0; i < 3; i++) fs.push(() => i); fs.map(f => f()).join()",
        "0,1,2",
    );
}

#[test]
fn arrow_functions_of_a_script_have_its_this() {
    let same = "this === globalThis";
    for arrow in [
        format!("(() => {same})()"),
        format!("var f = () => () => {same}; f()()"),
        format!("let g = () => {same}; g.call(1)"),
        format!("[1].map(() => {same})[0]"),
        format!("{{ let x = 1; var h = () => x && {same}; }} h()"),
        format!("var o = {{ m: () => {same} }}; o.m()"),
        format!("(() => eval('{same}'))()"),
        format!("var y; function q() {{ return y }} (() => {{ y = {same} }})(); q()"),
    ] {
        check(&arrow, "true");
        check(&format!("'use strict'; {arrow}"), "true");
        check(&format!("(0, eval)({arrow:?})"), "true");
        check(&format!("eval({arrow:?})"), "true");
        check(
            &format!("(function () {{ return (0, eval)({arrow:?}) }}).call(1)"),
            "true",
        );
    }
    check(
        "(async () => { globalThis.t = this })(); t === this",
        "true",
    );
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.eval_module("globalThis.u = (() => () => typeof this)()()", "m.mjs")
        .unwrap();
    let v = rt.eval_script("u", "u.js").unwrap();
    assert_eq!(rt.display_value(&v), "undefined");
}

#[test]
fn objects_and_arrays() {
    check("var o = {a: 1, b: {c: 2}}; o.b.c + o.a", "3");
    check("[1, 2, 3].map(x => x * 2).join('-')", "2-4-6");
    check(
        "var {a, ...r} = {a: 1, b: 2, c: 3}; Object.keys(r).join()",
        "b,c",
    );
    check("var [x, , y = 5] = [1, 2]; x + y", "6");
    check(
        "JSON.stringify({a: [1, 'x', null], b: true})",
        "{\"a\":[1,\"x\",null],\"b\":true}",
    );
    check("JSON.parse('{\"k\": [1, 2, {\"z\": 3}]}').k[2].z", "3");
    check("[3, 1, 2].sort().join()", "1,2,3");
    check("Array.from({length: 3}, (_, i) => i * i).join()", "0,1,4");
}

#[test]
fn classes() {
    check(
        "class A { #x = 1; constructor(y) { this.y = y } get x() { return this.#x } static s() { return 's' } }
         class B extends A { constructor() { super(5) } m() { return super.x + this.y } }
         new B().m() + A.s()",
        "6s",
    );
    check(
        "class C { static #p = 3; static get() { return C.#p } } C.get()",
        "3",
    );
}

#[test]
fn control_flow_and_exceptions() {
    check(
        "var s = 0; for (var i = 0; i < 10; i++) { if (i % 2) continue; s += i } s",
        "20",
    );
    check(
        "try { throw new TypeError('x') } catch (e) { e instanceof TypeError && e.message }",
        "x",
    );
    check(
        "function f() { try { return 1 } finally { return 2 } } f()",
        "2",
    );
    check(
        "var r = []; outer: for (var i of [1, 2]) { for (var j of [1, 2]) { if (j === 2) continue outer; r.push(i + '' + j) } } r.join()",
        "11,21",
    );
    check(
        "switch (3) { case 1: 'a'; break; case 3: 'c'; break; default: 'd' }",
        "c",
    );
}

#[test]
fn generators_and_async() {
    check(
        "function* g() { yield 1; yield 2; return 3 } [...g()].join()",
        "1,2",
    );
    check(
        "function* g() { const x = yield 1; yield x * 2 } const it = g(); it.next(); it.next(21).value",
        "42",
    );
    check(
        "var out = []; async function f() { out.push(1); await null; out.push(3) } f(); out.push(2); out.join()",
        "1,2",
    );
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.eval_script(
        "var log = []; async function f() { log.push(await Promise.resolve(7)) } f().then(() => log.push('done'));",
        "t.js",
    )
    .unwrap();
    rt.run_jobs().unwrap();
    let v = rt.eval_script("log.join()", "t.js").unwrap();
    assert_eq!(rt.display_value(&v), "7,done");
}

#[test]
fn typed_arrays_and_buffers() {
    check("const a = new Uint8Array([1, 2, 300]); a.join()", "1,2,44");
    check(
        "new Uint8ClampedArray([-5, 2.5, 3.5, 999]).join()",
        "0,2,4,255",
    );
    check(
        "const f = new Float64Array(2); f[1] = 0.5; f[5] = 1; [f.length, f[1], f[5]].join()",
        "2,0.5,",
    );
    check(
        "const b = new ArrayBuffer(8); const v = new DataView(b); v.setUint16(0, 0x1234); \
         [new Uint8Array(b)[0], v.getUint16(0, true)].join()",
        "18,13330",
    );
    check(
        "const r = new ArrayBuffer(4, { maxByteLength: 8 }); const t = new Int8Array(r); \
         r.resize(8); const n = t.length; r.transfer(); [n, t.length, r.detached].join()",
        "8,0,true",
    );
    check("typeof new BigInt64Array([-1n]).subarray(0)[0]", "bigint");
    check(
        "const i = new Int32Array(new SharedArrayBuffer(8)); Atomics.add(i, 1, 5); \
         [Atomics.load(i, 1), Atomics.compareExchange(i, 1, 5, 7), i[1]].join()",
        "5,5,7",
    );
    check("Object.keys(new Int16Array(3)).join()", "0,1,2");
}

#[test]
fn weak_references() {
    check("const o = {}; new WeakRef(o).deref() === o", "true");
    check(
        "const r = new FinalizationRegistry(() => {}); const t = {}; \
         r.register(t, 1, t); [r.unregister(t), r.unregister(t)].join()",
        "true,false",
    );
}

#[test]
fn limits() {
    let mut rt = Runtime::new(RuntimeOptions {
        max_steps: Some(10_000),
        ..RuntimeOptions::default()
    });
    assert!(matches!(
        rt.eval_script("while (true) {}", "loop.js"),
        Err(bmux_js::JsError::Terminated(_))
    ));
    let mut rt = Runtime::new(RuntimeOptions::default());
    let r = rt.eval_script(
        "function r() { return r() } try { r() } catch (e) { e instanceof RangeError }",
        "s.js",
    );
    assert!(matches!(r, Ok(Value::Bool(true))), "{r:?}");
}

#[test]
fn regexp_and_date() {
    check(
        "'2024-01-15'.replace(/(\\d+)-(\\d+)-(\\d+)/, '$3/$2/$1')",
        "15/01/2024",
    );
    check("/(?<year>\\d{4})/.exec('in 1999').groups.year", "1999");
    check("'a1b2c3'.split(/\\d/).join(',')", "a,b,c,");
    check("[...'aXbXc'.matchAll(/X/g)].length", "2");
    check(
        "new Date(Date.UTC(2020, 1, 29, 12)).toISOString()",
        "2020-02-29T12:00:00.000Z",
    );
    check("new Date('2000-01-01T00:00:00Z').getTime()", "946684800000");
}

#[test]
fn regexp_fast_paths_stay_observable() {
    // Unmodified RegExp objects take the fast paths; these must give what the protocol gives.
    check("'a-b-c'.split(/-/).join()", "a,b,c");
    check("'abc'.split(/(?:)/).join()", "a,b,c");
    check("'a1b22c'.split(/(\\d)(\\d)?/).join('|')", "a|1||b|2|2|c");
    check("'x\u{1F600}y'.split(/(?:)/u).length", "3");
    check("'a,b,c'.split(/,/, 2).join()", "a,b");
    check("var r = /a/g; 'aXa'.replace(r, 'b') + r.lastIndex", "bXb0");
    check(
        "var r = /a/y; r.lastIndex = 2; 'aXa'.replace(r, 'b') + r.lastIndex",
        "aXb3",
    );
    check("'aaa'.replace(/a*?/g, '-')", "-a-a-a-");
    check("'abc'.replace(/(?<x>b)/, '[$<x>$1$&]')", "a[bbb]c");
    check("'abc'.replace(/b/, (m, i, s) => m + i + s.length)", "ab13c");
    check("'abab'.match(/b/g).length + ''", "2");
    check("var r = /b/g; r.test('abab') + ',' + r.lastIndex", "true,2");
    // A changed `exec`, `flags` getter or species is seen.
    check(
        "var r = /a/g; r.exec = function () { return null }; 'aaa'.replace(r, 'b')",
        "aaa",
    );
    check(
        "RegExp.prototype.exec = function () { return null }; /a/.test('a')",
        "false",
    );
    check(
        "Object.defineProperty(RegExp.prototype, 'flags', { get() { return '' } });
         'aaa'.replace(/a/g, 'b')",
        "baa",
    );
    check(
        "class R extends RegExp { exec(s) { return null } }; new R('a').test('a')",
        "false",
    );
    check(
        "var n = 0; var r = /a/g; r.lastIndex = { valueOf() { n++; return 0 } }; r.test('a'); n",
        "1",
    );
    check(
        "var seen = false;
         Object.defineProperty(RegExp, Symbol.species, { get() { seen = true; return RegExp } });
         'a-b'.split(/-/); seen",
        "true",
    );
    // Modifiers change the flags for their body only.
    check(
        "/(?i:a)b/.test('Ab') + ',' + /(?i:a)b/.test('AB')",
        "true,false",
    );
    check(
        "/a(?-i:b)/i.test('Ab') + ',' + /a(?-i:b)/i.test('aB')",
        "true,false",
    );
    check("/(?m:^b)/.exec('a\\nb').index", "2");
    check(
        "try { new RegExp('(?i-i:a)'); 'no' } catch (e) { e instanceof SyntaxError }",
        "true",
    );
    // Duplicate named groups in different alternatives.
    check(
        "var m = /(?<y>\\d{4})|(?<y>[a-z]+)/.exec('abc'); m.groups.y + ',' + m.length",
        "abc,3",
    );
}

#[test]
fn modules() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_module_loader(Box::new(|spec, _referrer| match spec {
        "./math.js" => Ok((
            "math.js".into(),
            "export let count = 0; export function inc() { count++ } export default 42;".into(),
        )),
        "./re.js" => Ok((
            "re.js".into(),
            "export * from './math.js'; export { default as answer } from './math.js';".into(),
        )),
        other => Err(format!("unknown module {other}")),
    }));
    rt.eval_module(
        "import answer, { count, inc } from './math.js'; import * as ns from './re.js';
         inc(); inc();
         globalThis.out = [answer, count, ns.count, ns.answer, Object.keys(ns).join()].join();",
        "main.js",
    )
    .unwrap();
    let v = rt.eval_script("out", "check.js").unwrap();
    assert_eq!(rt.display_value(&v), "42,2,2,42,answer,count,inc");
    let r = rt.eval_module("import { missing } from './math.js';", "bad.js");
    assert_eq!(r.map(|_| ()).unwrap_err().error_name(), "SyntaxError");
}

#[test]
fn runtime_names_and_shapes_are_collected() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    // No collection while the names are made (strings count toward the collection pace).
    rt.set_gc_interval(Some(1 << 40));
    let before = rt.name_counts();
    rt.eval_script(
        "var keep = { stays: 1 }; keep['dyn' + 1] = 2; \
         (function () { for (var i = 0; i < 5000; i++) { var o = {}; o['k' + i] = i; o['j' + i] = i; } })();",
        "t.js",
    )
    .unwrap();
    let grown = rt.name_counts();
    assert!(grown.0 >= before.0 + 10_000, "{before:?} {grown:?}");
    for _ in 0..4 {
        rt.collect_garbage();
    }
    let after = rt.name_counts();
    assert!(after.0 < before.0 + 100, "atoms {before:?} -> {after:?}");
    assert!(after.1 < grown.1 / 2, "shapes {grown:?} -> {after:?}");
    // Surviving objects keep working, and freed names intern afresh.
    let v = rt
        .eval_script(
            "keep.dyn1 + keep['dyn' + 1] + keep.stays + ({ ['k' + 7]: 3 })['k7']",
            "u.js",
        )
        .unwrap();
    assert_eq!(rt.display_value(&v), "8");
    let _ = Value::Undefined;
}

#[test]
fn string_chains_and_templates_keep_conversion_order() {
    // `'a' + x + y` converts each operand (ToPrimitive with no hint) right after evaluating it.
    check(
        r#"var log = [];
        function o(n) { return { valueOf() { log.push('v' + n); return n; }, toString() { log.push('s' + n); return 'S'; } }; }
        function e(n) { log.push('e' + n); return o(n); }
        var s = 'a' + e(1) + e(2) + '-' + e(3);
        s + '|' + log.join(',')"#,
        "a12-3|e1,v1,e2,v2,e3,v3",
    );
    // Templates use ToString (the string hint).
    check(
        r#"var log = [];
        function o(n) { return { valueOf() { log.push('v' + n); return n; }, toString() { log.push('s' + n); return 'S' + n; } }; }
        var t = `<${(log.push('e1'), o(1))}|${(log.push('e2'), o(2))}>`;
        t + ' ' + log.join(',')"#,
        "<S1|S2> e1,s1,e2,s2",
    );
    check(
        "var x = 1; 'n' + x + 2 + `${x}${'y'}` + null + undefined + true",
        "n121ynullundefinedtrue",
    );
    check(
        "try { 'a' + Symbol() + 'b' } catch (e) { e instanceof TypeError }",
        "true",
    );
    check(
        "var long = 'x'.repeat(300); ('<' + long + '>' + long).length",
        "602",
    );
}

#[test]
fn json_fast_paths_keep_semantics() {
    // Repeated shapes, duplicate keys (last wins, first position), index keys, __proto__.
    check(
        r#"JSON.stringify(JSON.parse('[{"x":1,"y":2},{"x":3,"y":4},{"x":5,"x":6,"y":7},{"y":1,"x":2},{"1":"i","x":0,"0":"j"},{"__proto__":5}]'))"#,
        r#"[{"x":1,"y":2},{"x":3,"y":4},{"x":6,"y":7},{"y":1,"x":2},{"0":"j","1":"i","x":0},{"__proto__":5}]"#,
    );
    check(
        r#"var o = JSON.parse('{"__proto__":5}'); Object.getPrototypeOf(o) === Object.prototype && o.__proto__ === 5 && Object.keys(o).join()"#,
        "__proto__",
    );
    // Escapes, one-byte and UTF-16 text, numbers.
    check(
        r#"var s = JSON.parse('["a\\"b\\\\c\\u00e9\\n", "\u00e9\u00ff", -0, 1e3, 123456789012345678, 0.1, -12]');
        [s[0].length, s[1].charCodeAt(1), 1 / s[2], s[3], s[4], s[5], s[6]].join()"#,
        "7,255,-Infinity,1000,123456789012345680,0.1,-12",
    );
    check(
        r#"JSON.parse('{"\u4e2d":"\u6587","k":["x"]}')['中'] + JSON.stringify('\u4e2d\ud800\t"\\x\u0001')"#,
        r#"文"中\ud800\t\"\\x\u0001""#,
    );
    check(
        "JSON.stringify({a:[1,-2.5,1e21,NaN,-0,null,true,undefined,function(){}],b:undefined,c:'x'})",
        r#"{"a":[1,-2.5,1e+21,null,0,null,true,null,null],"c":"x"}"#,
    );
    // Mutation during serialization: a toJSON deleting a later key, adding toJSON to a prototype.
    check(
        r#"var o = {a: {toJSON() { delete o.c; Object.prototype.toJSON = function () { return 'P'; }; return 1; }}, b: {}, c: 3};
        var r = JSON.stringify(o); delete Object.prototype.toJSON; r"#,
        r#"{"a":1,"b":"P"}"#,
    );
    check(
        r#"var o = {x: 1, get y() { return 2; }, z: 3}; Object.defineProperty(o, 'h', {value: 4, enumerable: false});
        JSON.stringify(o, null, 2)"#,
        "{\n  \"x\": 1,\n  \"y\": 2,\n  \"z\": 3\n}",
    );
    check(
        r#"JSON.stringify(JSON.parse('{"a":{"b":[1,{"c":2}]},"d":3}', function (k, v) { return typeof v === 'number' ? v * 10 : v; }))"#,
        r#"{"a":{"b":[10,{"c":20}]},"d":30}"#,
    );
    check(
        "try { JSON.parse('{\"a\":1,}') } catch (e) { e instanceof SyntaxError }",
        "true",
    );
    check(
        "try { JSON.parse('[1] x') } catch (e) { e instanceof SyntaxError }",
        "true",
    );
}

#[test]
fn lazy_builtin_methods_behave_like_eager_ones() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let v = rt
        .eval_script(
            "var d = Object.getOwnPropertyDescriptor(String.prototype, 'padEnd'); \
             var r = [d.value === String.prototype.padEnd, d.writable, d.enumerable, d.configurable, \
                      String.prototype.padEnd.name, String.prototype.padEnd.length, \
                      Object.getOwnPropertyNames(Math).indexOf('hypot') >= 0, \
                      delete Math.hypot, 'hypot' in Math, \
                      (Array.prototype.flat = 5, Array.prototype.flat), \
                      Object.isFrozen(Object.freeze(Object.create(null, {}))), \
                      Object.keys(Array.prototype).length]; r.join();",
            "lazy.js",
        )
        .unwrap();
    assert_eq!(
        rt.display_value(&v),
        "true,true,false,true,padEnd,1,true,true,false,5,true,0"
    );
}

#[test]
fn pow_and_to_precision_round_correctly() {
    check(
        "'x'.split(/\\k<x>/).length + ' ' + /\\k<x>/.test('k<x>')",
        "1 true",
    );
    check(
        "String(0.3 ** 10) + ' ' + String(364.13 ** -5)",
        "0.0000059048999999999975 1.5621318756005536e-13",
    );
    check("Math.pow(0.3, 10) === 0.3 ** 10", "true");
    check(
        "(9.999999999999999e-22).toPrecision(16)",
        "9.999999999999999e-22",
    );
    check(
        "(1e-21).toPrecision(16) + ' ' + (99.99).toPrecision(2) + ' ' + (0.000001).toPrecision(1)",
        "9.999999999999999e-22 1.0e+2 0.000001",
    );
}

/// Regressions found by the differential fuzzer (`bmux_web_api`'s `fuzz_differential`).
#[test]
fn fuzz_regressions() {
    // `flat(Infinity)` on a self-containing array stops with a RangeError (it recursed on the Rust
    // stack until the process aborted; found by the bytecode-mutation fuzzer).
    check(
        "var a = [1]; a.push(a); try { a.flat(Infinity); 'no' } catch (e) { e.constructor.name }",
        "RangeError",
    );
    // A huge exponent: only 0, 1 and -1 have a result.
    check("0n ** 2n ** 64n", "0");
    check("(-1n) ** (2n ** 64n + 1n)", "-1");
    check("1n ** 2n ** 100n", "1");
    check(
        "try { 2n ** 2n ** 64n } catch (e) { e.constructor.name }",
        "RangeError",
    );
    // Zero shifted by a huge amount is zero.
    check(
        "[0n << 2n ** 64n, 0n << 2n ** 31n, -5n >> 2n ** 64n].join()",
        "0,0,-1",
    );
    // A tie between two shortest digit strings takes the even one (946.74200439453125).
    check("String(Math.fround(946.742))", "946.7420043945312");
    check("String(Math.fround(-987.326))", "-987.3259887695312");
    // StringToBigInt on a string whose second character is multi-byte.
    check(
        "[\"0é\" == 0n, \"0é\" < 1n, BigInt.asIntN(8, 0n) == \"0\"].join()",
        "false,false,true",
    );
}

#[test]
fn super_base_is_taken_before_the_key_is_converted() {
    check(
        "var proto = { p: 1 }, proto2 = { p: -1 };
         var obj = { __proto__: proto, m() { return super[key] += 1; } };
         var key = { toString() { Object.setPrototypeOf(obj, proto2); return 'p'; } };
         obj.m()",
        "2",
    );
}

#[test]
fn eval_declarations() {
    // Every name is checked before any is declared.
    check(
        "try { eval('function shouldNotBeDefined() {} function NaN() {}'); } catch (e) {}
         Object.getOwnPropertyDescriptor(this, 'shouldNotBeDefined')",
        "undefined",
    );
    // An eval's top-level function is not a block function (no Annex B copy).
    check(
        "var initial, post;
         (function () {
           eval('initial = f; delete f; post = function () { return typeof f; }; function f() { return 33; }');
         })();
         [initial(), post()].join()",
        "33,undefined",
    );
}

#[test]
fn object_environments_and_completions() {
    check(
        "var log = [];
         var p = new Proxy({ p: 0 }, { has(t, k) { log.push('has:' + String(k)); return k in t; } });
         with (p) { p = 1; }
         log.join()",
        "has:p,has:p",
    );
    check(
        "var env = { b: 0, get [Symbol.unscopables]() { delete env.b; return null; } }, r;
         with (env) { try { (function () { 'use strict'; b; })(); r = 'no'; } catch (e) { r = e.name; } }
         r",
        "ReferenceError",
    );
    check(
        "[eval('99; do { -99; try { 39 } finally { 42; break; -2 } } while (false);'),
          eval('99; do { -99; try { 39 } finally { break; -2 } } while (false);')].join()",
        "42,",
    );
}

#[test]
fn async_yield_star_awaits_a_return_value_first() {
    let src = r#"
var actual = [];
var asyncIter = { [Symbol.asyncIterator]() { return this; }, next() { return { done: false }; },
  get return() { actual.push("get return"); } };
async function* f() { actual.push("start"); yield* asyncIter; actual.push("stop"); }
Promise.resolve(0).then(() => actual.push("tick 1")).then(() => actual.push("tick 2"))
  .then(() => actual.push("tick 3"));
var it = f(); it.next(); it.return({ get then() { actual.push("get then"); } });
"#;
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.eval_script(src, "t.js").unwrap();
    rt.run_jobs().unwrap();
    let v = rt.eval_script("actual.join()", "t2.js").unwrap();
    assert_eq!(
        rt.display_value(&v),
        "start,tick 1,get then,tick 2,get return,get then,tick 3"
    );
}

#[test]
fn dynamic_destructuring_targets_resolve_before_the_read() {
    check(
        "var log = [], source = { get p() { log.push('get'); } }, t;
         var env = new Proxy({}, { has(_, k) { if (k === 't') log.push('has t'); return false; } });
         with (env) { var { p: t = 1 } = source; }
         log.join()",
        "has t,get",
    );
}

#[test]
fn local_handles_keep_values_alive_until_their_scope_ends() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let roots = rt.root_table();
    let outer = roots.locals_mark();
    let v = rt.eval_script("({ name: 'kept' })", "t.js").unwrap();
    let kept = roots.local(v);
    let inner = roots.locals_mark();
    let s = rt.string_value("inner");
    let short = roots.local(s);
    // A turn later (pins released) and a collection: the locals still hold their values.
    rt.eval_script("1", "t.js").unwrap();
    rt.collect_garbage();
    let object = roots.local_value(kept).expect("live");
    assert!(object.is_object());
    assert!(roots.local_value(short).is_some());
    // Ending the inner scope invalidates its handle, even after the slot is reused.
    roots.release_locals(inner);
    let reused = roots.local(Value::Number(1.0));
    assert!(roots.local_value(short).is_none());
    assert!(matches!(roots.local_value(reused), Some(Value::Number(n)) if n == 1.0));
    roots.release_locals(outer);
    assert!(roots.local_value(kept).is_none());
    assert!(roots.locals_peak() >= 2);
}

#[test]
fn call_apply_and_bound_functions_run_their_bytecode_targets_in_place() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let v = rt
        .eval_script(
            r#"
            function f(a, b) { return [this === undefined ? 'u' : typeof this, a, b, arguments.length].join(); }
            function s(a) { 'use strict'; return this; }
            var log = [];
            var arrayLike = { length: 2, get 0() { log.push('get0'); return 1; }, 1: 2 };
            var out = [
                f.call(),
                f.call(1, 2),
                f.call({}, 1, 2, 3),
                s.call(5),
                f.apply(null, arrayLike),
                f.apply({}, undefined),
                f.bind('x')(9),
                f.bind('x', 1)(2),
            ];
            var thrown = '';
            try { f.apply(null, 1); } catch (e) { thrown = e.constructor.name; }
            function deep(n) { return n === 0 ? 'ok' : deep.call(null, n - 1); }
            out.join('|') + '|' + log.join() + '|' + thrown + '|' + deep(300);
            "#,
            "t.js",
        )
        .unwrap();
    let Value::String(s) = v else { panic!("{v:?}") };
    assert_eq!(
        rt.string_text(s),
        "object,,,0|object,2,,1|object,1,2,3|5|object,1,2,2|object,,,0|object,9,,1|object,1,2,2|get0|TypeError|ok"
    );
}

#[test]
fn object_keys_values_and_entries_keep_property_order_and_attributes() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let v = rt
        .eval_script(
            r#"
            var o = { b: 1, 2: 'two', a: 2, 1: 'one' };
            o[Symbol('s')] = 3;
            Object.defineProperty(o, 'hidden', { value: 4, enumerable: false });
            var g = { x: 1, get y() { delete this.z; return 2; }, z: 3 };
            var d = { p: 1, q: 2, r: 3 }; delete d.q;
            [
                Object.keys(o).join(),
                Object.values(o).join(),
                Object.entries(o).map(e => e.join(':')).join(),
                Object.values(g).join(),
                Object.entries(d).join(),
                Object.keys('ab').join(),
            ].join('|');
            "#,
            "t.js",
        )
        .unwrap();
    let Value::String(s) = v else { panic!("{v:?}") };
    assert_eq!(
        rt.string_text(s),
        "1,2,b,a|one,two,1,2|1:one,2:two,b:1,a:2|1,2|p,1,r,3|0,1"
    );
}

/// Operands read from locals' own registers keep their evaluation order: a local an
/// expression evaluated later assigns is copied first.
#[test]
fn register_operands_in_place() {
    // Callee and receiver read before the arguments reassign them.
    check(
        "(function () { var f = () => 1, g = () => 2; return f(f = g) + f() })()",
        "3",
    );
    check(
        "(function () { var o = {m() { return this.v }, v: 1}, p = {m: o.m, v: 2}; return o.m(o = p) + o.m() })()",
        "3",
    );
    check(
        "(function () { var C = function () { this.v = 1 }, D = function () { this.v = 2 }; return new C(C = D).v + new C().v })()",
        "3",
    );
    check(
        "(function () { var o = {k(){ return this === o }}; return o.k() })()",
        "true",
    );
    // Stores: the object and key are those before the right side ran.
    check(
        "(function () { var o = {}, p = {}, k = 'a'; o[k] = (k = 'b', o = p, 1); return Object.keys(p).length + ':' + Object.keys(o).join() })()",
        "0:",
    );
    check(
        "(function () { var a = {}, b = {}, o = a; o.x = (o = b, 1); return [a.x, b.x].join() })()",
        "1,",
    );
    check(
        "(function () { var o = {x: 1}, k = 'x'; o[k] += (k = 'y', 1); return JSON.stringify(o) })()",
        "{\"x\":2}",
    );
    // Returning a local copies it before `finally` runs.
    check(
        "(function () { var x = 1; try { return x } finally { x = 2 } })()",
        "1",
    );
    check(
        "(function () { let x = 1; for (const y of [1]) { return x } })()",
        "1",
    );
    // A `var` keeps its old value when a later part of its initializer throws.
    check(
        "(function () { var x = 1; try { var x = 2 || 0, y = x; x = x ? (() => { throw 0 })() : 3 } catch (e) {} return x })()",
        "2",
    );
    check(
        "(function () { var x = 1; try { x = true && (() => { throw 0 })() } catch (e) {} return x })()",
        "1",
    );
    check(
        "(function () { const c = 0 ? 1 : 2; let l = c > 1 ? 'a' : 'b'; return c + l })()",
        "2a",
    );
    // Object literals built in place.
    check(
        "(function () { let o = {a: 1, b: 2}; var p = {o}; return p.o.b })()",
        "2",
    );
    check(
        "(function () { var o = {a: 1}; o = {a: o.a + 1, b: o}; return o.a + o.b.a })()",
        "3",
    );
    // `for-in` keys go straight to a `var`, which keeps the last key.
    check(
        "(function () { var k = 'none', ks = ''; for (k in {a: 1, b: 2}) ks += k; for (k in {}) ; return ks + k })()",
        "abb",
    );
    // Destructuring straight into bindings; the source stays readable.
    check(
        "(function () { const {a, b: c = 5, d = a} = {a: 1, b: undefined}; return [a, c, d].join() })()",
        "1,5,1",
    );
    check(
        "(function () { var x = {a: {b: 2}, b: 3}, y; ({a: x, b: y} = x); return JSON.stringify(x) + y })()",
        "{\"b\":2}3",
    );
    check(
        "(function () { var a = 1; try { ({a = (() => { throw 0 })()} = {}) } catch (e) {} return a })()",
        "1",
    );
    check(
        "(function () { const {length, 0: z} = 'hi'; return length + z })()",
        "2h",
    );
}

/// Conditions jump on each operand of `&&` / `||`, nested either way: each agrees with the
/// operator's value.
#[test]
fn short_circuit_conditions() {
    let forms = [
        "a || (b || c)",
        "(a || b) || c",
        "a && (b && c)",
        "(a && b) && c",
        "a && (b || c)",
        "a || (b && c)",
        "(a || b) && (c || a)",
        "(a && b) || (c && !a)",
        "!(a || b && c)",
        "!(a && b) || !c",
    ];
    let mut body = String::new();
    for f in forms {
        body.push_str(&format!(
            "v = {f}; if ({f}) {{ if (!v) bad++ }} else if (v) bad++; \
             while ({f}) {{ if (!v) bad++; break }} n += ({f}) ? 1 : 0; "
        ));
    }
    let src = format!(
        "(function () {{ var bad = 0, n = 0, v; for (var i = 0; i < 8; i++) {{ \
         var a = i & 1, b = i & 2, c = i & 4; {body} }} return bad + ':' + n }})()"
    );
    let n: usize = (0..8)
        .map(|i| {
            let (a, b, c) = (i & 1 != 0, i & 2 != 0, i & 4 != 0);
            [
                a || b || c,
                a || b || c,
                a && b && c,
                a && b && c,
                a && (b || c),
                a || (b && c),
                (a || b) && (c || a),
                (a && b) || (c && !a),
                !(a || b && c),
                !(a && b) || !c,
            ]
            .iter()
            .filter(|x| **x)
            .count()
        })
        .sum();
    check(&src, &format!("0:{n}"));
}

/// A `break` out of a `try` nested in a `catch` pops the catch's environment and jumps out
/// while still inside the inner `try`'s handler range; the verifier (run on compiler output
/// in debug builds) accepts it, since a forward jump cannot throw.
#[test]
fn break_out_of_try_inside_catch_verifies() {
    let src = "var n = 0;
        for (var i = 0; i < 3; i++) {
            try { throw 1; } catch (e) {
                try { if (i === 1) break; n += eval('e'); } catch (f) { throw f; }
            }
        }
        n + ':' + i";
    assert_eq!(eval(src), "1:1");
}

/// Built-ins that call a function per element (array and typed-array iteration methods,
/// `Array.from`, `Map` / `Set` `forEach`, sort comparators) resolve a plain bytecode callback
/// once and push its frame directly; every other kind of callback, and every receiver that
/// needs binding per call, behaves as an ordinary call.
#[test]
fn builtin_callbacks_bind_and_call_like_ordinary_calls() {
    // A sloppy callback boxes a primitive receiver afresh for every call; a strict one sees
    // it unboxed; an arrow sees the enclosing `this`; a nullish receiver is the global object.
    check(
        "var seen = [];
         [1, 2].forEach(function () { seen.push(this); }, 'x');
         var boxed = typeof seen[0] === 'object' && seen[0] !== seen[1] && seen[0] == 'x';
         var strict = [];
         [1].forEach(function () { 'use strict'; strict.push(this); }, 7);
         var arrow = (function () { var r; [1].forEach(() => { r = this; }); return r; }).call('o');
         var global = [1].map(function () { return this === globalThis; })[0];
         [boxed, strict[0] === 7, arrow == 'o', global].join()",
        "true,true,true,true",
    );
    // Functions that need their actual arguments, generators, async functions, bound
    // functions, natives, proxies and class constructors.
    check(
        "var a = [5, 6].map(function () { return arguments.length + ':' + arguments[0]; });
         var g = [1].map(function* (x) { yield x * 2; })[0].next().value;
         var p = [1].map(async (x) => x)[0] instanceof Promise;
         var b = [1, 2].map(function (x) { return x + this.k; }.bind({ k: 10 }));
         var n = ['1', '2'].map(Number);
         var px = [3].map(new Proxy((x) => x + 1, {}));
         var c;
         try { [1].forEach(class {}); } catch (e) { c = e instanceof TypeError; }
         [a.join(), g, p, b.join(), n.join(), px[0], c].join('|')",
        "3:5,3:6|2|true|11,12|1,2|4|true",
    );
    // A callback that is compiled on its first call, throws, mutates the array, or recurses
    // through the same built-in.
    check(
        "var lazy = [1, 2, 3].filter(function (x) { return x % 2; }).join();
         var thrown;
         try { [1, 2].forEach((x) => { if (x === 2) throw new Error('at ' + x); }); }
         catch (e) { thrown = e.message; }
         var arr = [1, 2, 3], visited = [];
         arr.forEach((x) => { visited.push(x); if (x === 1) { arr.pop(); arr[5] = 9; } });
         function depth(n) { return n === 0 ? 0 : [n - 1].map(depth)[0] + 1; }
         [lazy, thrown, visited.join(), depth(5)].join('|')",
        "1,3|at 2|1,2|5",
    );
    // Reductions, sort comparators, typed arrays, collections and Array.from.
    check(
        "var r = [1, 2, 3, 4].reduce((acc, x, i, a) => acc + x * i + a.length, 0);
         var rr = ['a', 'b', 'c'].reduceRight((acc, x) => acc + x);
         var s = [3, 1, 2].sort((x, y) => x - y).join();
         var ta = new Int8Array([4, 2, 9]);
         var t = [ta.map((x) => x * 2).join(), ta.filter((x) => x > 3).join(),
                  ta.reduce((a, x) => a + x), ta.findIndex((x) => x === 9),
                  ta.slice().sort((x, y) => y - x).join(), Int8Array.from([1, 2], (x) => -x).join()];
         var m = [];
         new Map([[1, 'a'], [2, 'b']]).forEach(function (v, k, map) { m.push(k + v + map.size + this.q); }, { q: '!' });
         new Set(['z']).forEach((v, k, set) => m.push(v + k + set.size));
         var f = Array.from({ length: 3 }, (v, i) => i * i).join();
         var fi = Array.from(new Set([1, 2]), function (v) { return v + this.d; }, { d: 1 }).join();
         [r, rr, s, t.join('/'), m.join(), f, fi].join('|')",
        "36|cba|1,2,3|8,4,18/4,9/15/2/9,4,2/-1,-2|1a2!,2b2!,zz1|0,1,4|2,3",
    );
}

/// Private elements are named properties with a private attribute: no key enumeration sees
/// them, freezing and sealing leave them alone, and they can be added to an object that is
/// not extensible.
#[test]
fn private_elements_are_invisible_to_key_enumeration() {
    check(
        "class A {
           #f = 1; #g = 2; pub = 3;
           #m() { return 'm'; }
           get #acc() { return this.#f; } set #acc(v) { this.#f = v; }
           static #s = 's'; static #sm() { return 'sm'; }
           static get #sa() { return A.#s; } static set #sa(v) { A.#s = v; }
           static read() { A.#sa = A.#sa + '!'; return A.#sa + A.#sm(); }
           bump() { this.#acc = this.#acc + 10; return this.#f + this.#g + this.#m(); }
         }
         var a = new A();
         var forIn = []; for (var k in a) forIn.push(k);
         var spread = { ...a };
         var p = new Proxy(a, {});
         [Reflect.ownKeys(a).length, Object.getOwnPropertySymbols(a).length,
          Object.getOwnPropertyNames(a).join(), forIn.join(), JSON.stringify(a),
          Object.keys(spread).join(), Object.entries(Object.assign({}, a)).join(),
          Reflect.ownKeys(p).join(), Object.getOwnPropertySymbols(A).length,
          Reflect.ownKeys(A).filter((k) => typeof k === 'symbol').length,
          a.bump(), A.read()].join('|')",
        "1|0|pub|pub|{\"pub\":3}|pub|pub,3|pub|0|0|13m|s!sm",
    );
    // Frozen, sealed and non-extensible objects keep writable private fields, and gain new
    // ones through a constructor that returns them.
    check(
        "class B { #x = 1; set(v) { this.#x = v; return this.#x; } static has(o) { return #x in o; } }
         var b = new B();
         Object.freeze(b);
         var frozen = [Object.isFrozen(b), b.set(5), Reflect.ownKeys(b).length];
         class Base { constructor(o) { return o; } }
         class Stamp extends Base { #tag = 'stamped'; static tag(o) { return o.#tag; } }
         var target = Object.preventExtensions({ q: 1 });
         new Stamp(target);
         var sealed = Object.seal({ r: 2 });
         new Stamp(sealed);
         var twice;
         try { new Stamp(target); } catch (e) { twice = e instanceof TypeError; }
         [frozen.join(), Stamp.tag(target), Stamp.tag(sealed), Object.isSealed(sealed),
          Object.keys(target).join(), Reflect.ownKeys(sealed).join(), twice,
          B.has(b), B.has({})].join('|')",
        "true,5,0|stamped|stamped|true|q|r|true|true|false",
    );
    // Dictionary mode (after a delete), many private fields (a shape table), method and
    // accessor errors, and brand checks.
    check(
        "class C {
           #a = 1; #b = 2; #c = 3; #d = 4; #e = 5; #f = 6; #g = 7; #h = 8; #i = 9; #j = 10;
           x = 1; y = 2;
           sum() { return this.#a + this.#b + this.#c + this.#d + this.#e + this.#f + this.#g
             + this.#h + this.#i + this.#j; }
           #m() {}
           get #ro() { return 1; }
           tryWrite() { try { this.#m = 1; } catch (e) { return e.constructor.name; } }
           tryRo() { try { this.#ro = 1; } catch (e) { return e.constructor.name; } }
           static peek(o) { try { return o.#a; } catch (e) { return e.constructor.name; } }
         }
         var c = new C();
         delete c.x;
         c.z = 3;
         [c.sum(), Object.keys(c).join(), Reflect.ownKeys(c).length, JSON.stringify(c),
          c.tryWrite(), c.tryRo(), C.peek(c), C.peek({}), C.peek(new Proxy(c, {}))].join('|')",
        "55|y,z|2|{\"y\":2,\"z\":3}|TypeError|TypeError|1|TypeError|TypeError",
    );
}

/// Private element lookups and field additions are cached by shape and private name: each
/// evaluation of a class body has its own names, an object used as a prototype can hold
/// private elements, and they are never inherited through the prototype chain.
#[test]
fn private_element_caches_distinguish_names_and_objects() {
    check(
        "function make() { return class { #v = 1; static get(o) { return o.#v; }
                                           static set(o, x) { o.#v = x; } }; }
         var K1 = make(), K2 = make();
         var a = new K1(), b = new K1(), s = 0;
         for (var i = 0; i < 5; i++) { K1.set(a, i); s += K1.get(a) + K1.get(b); }
         var other;
         try { K2.get(a); } catch (e) { other = e instanceof TypeError; }
         class P { constructor(o) { return o; } }
         class Q extends P { #z = 5; static z(o) { return o.#z; } }
         var proto = { m: 1 };
         var child = Object.create(proto);
         new Q(proto);
         var inherited;
         try { Q.z(child); } catch (e) { inherited = e instanceof TypeError; }
         [s, other, Q.z(proto), inherited, child.m, Object.keys(proto).join()].join('|')",
        "15|true|5|true|1|m",
    );
}

/// `a op 12` with a small integer literal compiles to one instruction (`BinImm`); every kind
/// of left operand gets the operator's full semantics.
#[test]
fn binary_operators_with_an_integer_literal() {
    check(
        "var o = { valueOf() { return 7; } };
         var big;
         try { 1n + 1; } catch (e) { big = e instanceof TypeError; }
         var sym;
         try { Symbol() * 2; } catch (e) { sym = e instanceof TypeError; }
         [ 'a' + 1, null + 1, undefined + 1, true + 1, o * 2, o + 1, [5] - 1,
           2.5 + 1, -1 >>> 0, 1 << 33, -8 >> 1, -8 >>> 28, 255 & 0xff, 0x7fff | 1, 5 ^ 3,
           5 % -2, -5 % 2, Object.is(-0 + 0, 0), Object.is(-0 * 1, -0),
           1 === 1, '1' === 1, o === 7, NaN !== 1, '1' !== 1, 1 < 2, 'b' > 1, '3' >= 3,
           null <= 0, undefined < 1, 32767 + 32767, -32768 - 1, 1e308 * 10, big, sym
         ].join()",
        "a1,1,NaN,2,14,8,4,3.5,4294967295,2,-4,15,255,32767,6,1,-1,true,true,\
         true,false,false,true,true,true,false,true,true,false,65534,-32769,Infinity,true,true",
    );
    // A left operand in a register past the narrow range (a wide instruction).
    let mut src = String::from("(function () { ");
    for i in 0..300 {
        src.push_str(&format!("var v{i} = {i}; "));
    }
    src.push_str("return [v299 + 1, v299 * 3, v299 & 15, v299 === 299, v298 < 1].join(); })()");
    check(&src, "300,897,11,true,false");
}

/// `this.name` reads the frame's `this` directly (`GetThisProp`): own and inherited data
/// properties, getters, primitives as `this`, and the errors for a missing `this` object.
#[test]
fn this_property_reads() {
    check(
        "function P() { this.a = 1; }
         P.prototype.b = 2;
         Object.defineProperty(P.prototype, 'g', { get() { return this.a + 10; } });
         P.prototype.read = function () { return [this.a, this.b, this.g, this.missing]; };
         var p = new P();
         var r1 = p.read().join();
         var r2 = p.read().join();
         function sloppy() { return this.length; }
         function strict() { 'use strict'; return this.x; }
         var r3 = sloppy.call('abc');
         var r4;
         try { strict(); } catch (e) { r4 = e instanceof TypeError; }
         class A { constructor() { this.v = 3; } get w() { return this.v * 2; } }
         class B extends A { constructor() { super(); this.u = this.w + this.v; } }
         var arrow = (function () { return (() => this.q)(); }).call({ q: 'q' });
         [r1, r2, r3, r4, new B().u, arrow].join('|')",
        "1,2,11,|1,2,11,|3|true|9|q",
    );
}

/// `typeof x === "..."` in a condition is one test-and-jump on `x`'s value (`JmpTypeof`), for
/// every kind, both senses, either operand order and loose equality; an undeclared name, an
/// unknown type string and a binding in its TDZ keep their own semantics.
#[test]
fn typeof_tests_in_conditions() {
    check(
        "function kinds(v) {
           var r = '';
           if (typeof v === 'undefined') r += 'u';
           if (typeof v === 'object') r += 'o';
           if (typeof v === 'boolean') r += 'b';
           if (typeof v == 'number') r += 'n';
           if ('string' === typeof v) r += 's';
           if (typeof v === 'symbol') r += 'y';
           if (typeof v === 'bigint') r += 'g';
           if (typeof v !== 'function') {} else r += 'f';
           if (typeof v === 'array') r += '!';
           return r;
         }
         var vals = [undefined, null, true, 1.5, NaN, 'x', Symbol(), 10n, {}, [], function () {},
                     class {}, Math.max, (function () {}).bind(null), new Proxy(function () {}, {}),
                     new Proxy({}, {})];
         var out = vals.map(kinds).join(',');
         var g = typeof notDeclaredAnywhere === 'undefined';
         var tdz;
         try { (function () { if (typeof later === 'number') {} let later = 1; })(); }
         catch (e) { tdz = e instanceof ReferenceError; }
         var n = 0, x = 0;
         while (typeof x === 'number' && n < 5) { n++; if (n === 3) x = 's'; }
         [out, g, tdz, n].join('|')",
        "u,o,b,n,n,s,y,g,o,o,f,f,f,f,f,o|true|true|3",
    );
}

/// `Object.assign`'s fast paths (a shaped source copied whole onto an empty object, sources
/// read from their storage, cached property additions) keep the specification's order and
/// observable steps: setters and read-only properties on the target's prototypes, getters on
/// the source that change it, symbols after strings, non-enumerable properties skipped, the
/// same source shape assigned again after a prototype changed.
#[test]
fn object_assign_paths() {
    check(
        "var out = [];
         var src = { a: 1, b: 2, c: 3 };
         var r1 = Object.assign({}, src); r1.a = 9;
         out.push(JSON.stringify(r1), JSON.stringify(src), Object.keys(r1).join());
         var P = { set b(v) { out.push('setter ' + v); } };
         var r2 = Object.assign(Object.create(P), src);
         out.push(Object.keys(r2).join());
         var Q = {}; Object.defineProperty(Q, 'c', { value: 0, writable: false });
         try { Object.assign(Object.create(Q), src); } catch (e) { out.push(e instanceof TypeError); }
         var r3 = Object.assign({}, src);
         Object.defineProperty(Object.prototype, 'a', { set(v) { out.push('proto ' + v); }, configurable: true });
         var r4 = Object.assign({}, src);
         out.push(Object.keys(r3).join(), Object.keys(r4).join());
         delete Object.prototype.a;
         var s = Symbol('s');
         var g = { get x() { delete this.y; return 'x'; }, y: 'y', [s]: 'sym', z: 'z' };
         Object.defineProperty(g, 'h', { value: 'hidden', enumerable: false });
         var r5 = Object.assign({}, g);
         out.push(Object.keys(r5).join(), r5[s], 'h' in r5);
         var log = [];
         var t = { set q(v) { log.push(v); } };
         Object.assign(t, { q: 1 }, null, { q: 2 }, 'ab');
         out.push(log.join(), t[0] + t[1]);
         var frozen = Object.freeze({});
         try { Object.assign(frozen, { a: 1 }); } catch (e) { out.push(e instanceof TypeError); }
         function F() {} F.k = 1;
         out.push(JSON.stringify(Object.assign({}, F)));
         var r6 = Object.assign({ pre: 0 }, src);
         out.push(Object.keys(r6).join());
         var big = {}; for (var i = 0; i < 30; i++) big['k' + i] = i;
         var r7 = Object.assign({}, big);
         out.push(r7.k29, Object.keys(r7).length);
         out.join('|')",
        "{\"a\":9,\"b\":2,\"c\":3}|{\"a\":1,\"b\":2,\"c\":3}|a,b,c|setter 2|a,c|true|proto 1|a,b,c|b,c|x,z|sym|false|1,2|ab|true|{\"k\":1}|pre,a,b,c|29|30",
    );
}

#[test]
fn keyed_reads_share_the_lookup_cache_without_misleading_exotic_receivers() {
    // A null-prototype object and a proxy have the same (empty) shape and no prototype: a
    // cached "absent" lookup made on the first must not answer for the second.
    check(
        "var plain = Object.create(null);
         var p = new Proxy({}, { get: function (t, k) { return 'trap ' + String(k); } });
         function keyed(o, k) { return o[k]; }
         function named(o) { return o.axis; }
         var out = [];
         for (var i = 0; i < 300; i++) { keyed(plain, 'axis'); named(plain); }
         out.push(keyed(plain, 'axis'), keyed(p, 'axis'), named(p), named(plain));
         var q = { a: 1 }; var r = Object.create(q); r.b = 2;
         var names = ['a', 'b', 'c', 'length', 'toString'];
         for (var j = 0; j < 300; j++) for (var n of names) keyed(r, n);
         out.push(keyed(r, 'a'), keyed(r, 'b'), keyed(r, 'c'), typeof keyed(r, 'toString'));
         q.c = 3; out.push(keyed(r, 'c'));
         var arr = [1, 2, 3]; arr.x = 4;
         var objLike = Object.create(Array.prototype); objLike.x = 5;
         for (var k = 0; k < 300; k++) { keyed(objLike, 'length'); keyed(arr, 'length'); }
         out.push(keyed(arr, 'length'), keyed(objLike, 'length'), keyed(arr, 'x'));
         var g = { get v() { return this.w * 2; }, w: 21 };
         for (var m = 0; m < 300; m++) keyed(g, 'v');
         out.push(keyed(g, 'v'), keyed(Object.create(g), 'v'));
         out.join()",
        ",trap axis,trap axis,,1,2,,function,3,3,0,4,42,42",
    );
}

#[test]
fn cached_lookups_survive_prototypes_dying_and_their_cells_being_reused() {
    // Caches name prototypes by cell index: once a prototype is collected, an object that
    // takes its cell and becomes a prototype must not be read through entries made for the
    // old one.
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.eval_script(
        "var bad = 0;
         function keyed(o, k) { return o[k]; }
         function named(o) { return o.x; }
         function round(withX) {
           for (var i = 0; i < 2000; i++) {
             var p = {}; if (withX) p.x = i;
             var r = Object.create(p);
             var a = keyed(r, 'x'), b = named(r);
             if (withX && (a !== i || b !== i)) bad++;
           }
         }",
        "t.js",
    )
    .unwrap();
    for _ in 0..4 {
        rt.eval_script("round(false)", "u.js").unwrap();
        rt.collect_garbage();
        rt.eval_script("round(true)", "v.js").unwrap();
        rt.collect_garbage();
    }
    let v = rt.eval_script("bad", "w.js").unwrap();
    assert_eq!(rt.display_value(&v), "0");
}

#[test]
fn cached_writes_never_add_properties_to_exotic_receivers() {
    // A proxy has the shape and prototype of `Object.create(null)`, and an array those of
    // an array-like object made from `Array.prototype`: additions cached for the ordinary
    // objects must not apply to them (the proxy's `set` trap runs, `length` truncates).
    check(
        "var out = [];
         function setLen(o, v) { o.length = v; }
         for (var i = 0; i < 300; i++) setLen(Object.create(Array.prototype), 5);
         var arr = [1, 2, 3]; setLen(arr, 0);
         out.push(arr.length, arr[0], Object.keys(arr).join(':'));
         function setFoo(o, v) { o.foo = v; }
         var log = [];
         var p = new Proxy({}, { set: function (t, k, v) { log.push(String(k) + '=' + v); t[k] = v; return true; } });
         for (var j = 0; j < 300; j++) setFoo(Object.create(null), j);
         setFoo(p, 7);
         out.push(log.join());
         function setK(o, k, v) { o[k] = v; }
         var log2 = [];
         var p2 = new Proxy({}, { set: function (t, k, v) { log2.push(String(k) + '=' + v); t[k] = v; return true; } });
         for (var j = 0; j < 300; j++) setK(Object.create(null), 'bar', j);
         setK(p2, 'bar', 8);
         for (var i = 0; i < 300; i++) setK(Object.create(Array.prototype), 'length', 5);
         var arr2 = [1, 2, 3]; setK(arr2, 'length', 1);
         out.push(log2.join(), arr2.length, arr2[1]);
         out.join('|')",
        "0|||foo=7|bar=8|1|",
    );
}

/// A `for` loop tests at the bottom (one jump to the test before the first iteration, then
/// one conditional backward jump): `continue` still runs the update and the per-iteration copy
/// of `let` bindings, labelled `break` and `continue` leave or resume the right loop, a test
/// false before the first iteration runs no body, and closures capture each iteration's
/// binding.
#[test]
fn bottom_tested_for_loops() {
    check(
        "var r = [];
         for (var i = 0; i < 6; i++) { if (i % 2) continue; r.push(i); }
         for (var j = 9; j < 3; j++) r.push('never');
         var k = 0;
         for (; k < 3;) k++;
         outer: for (var a = 0; a < 4; a++) {
           for (var b = 0; b < 4; b++) {
             if (b === 2) continue outer;
             if (a === 3) break outer;
             r.push(a + '' + b);
           }
         }
         var c = 0;
         for (;;) { if (++c > 4) break; }
         [r.join(','), i, j, k, a, b, c].join('|')",
        "0,2,4,00,01,10,11,20,21|6|9|3|3|0|5",
    );
    check(
        "var fs = [];
         for (let i = 0; i < 5; i++) {
           if (i === 1) continue;
           fs.push(() => i);
           if (i === 3) { i++; continue; }
         }
         var gs = [];
         outer: for (let x = 0; x < 3; x++) {
           for (let y = 0; y < 3; y++) {
             gs.push(() => x * 10 + y);
             if (y === 1) continue outer;
             if (x === 2) break outer;
           }
         }
         var hs = [];
         for (let z = 0; z < 2; hs.push(() => z), z++) {}
         [fs.map(f => f()).join(','), gs.map(g => g()).join(','), hs.map(h => h()).join(',')]
           .join('|')",
        "0,2,4|0,1,10,11,20|1,2",
    );
}

/// The step budget is charged at checkpoints (back edges, calls, returns and, in long
/// straight-line code, a checkpoint every few hundred instructions), so a long straight-line
/// script and deep recursion are stopped soon after the budget runs out, not at their end.
#[test]
fn step_limit_stops_straight_line_code_and_recursion_promptly() {
    let limited = || {
        Runtime::new(RuntimeOptions {
            max_steps: Some(10_000),
            ..RuntimeOptions::default()
        })
    };
    // 200 000 statements with no loop or call: about four instructions each.
    let mut rt = limited();
    let src = format!("var x = 0;\n{}", "x = x + 1;\n".repeat(200_000));
    assert!(matches!(
        rt.eval_script(&src, "straight.js"),
        Err(bmux_js::JsError::Terminated(_))
    ));
    rt.set_step_budget(None);
    let x = rt.eval_script("x", "x.js").map(|v| rt.display_value(&v));
    let x: u32 = x.as_deref().unwrap_or("").parse().unwrap_or(u32::MAX);
    assert!(
        x < 10_000,
        "straight-line code ran {x} statements past a 10 000-step budget"
    );
    // Deep recursion that catches its own stack overflow and recurses again (exponential
    // work, so it would not end) is stopped by the calls it makes.
    let mut rt = limited();
    assert!(matches!(
        rt.eval_script(
            "var calls = 0; function f() { calls++; try { f(); } catch (e) { f(); } } f()",
            "deep.js"
        ),
        Err(bmux_js::JsError::Terminated(_))
    ));
    rt.set_step_budget(None);
    let calls = rt
        .eval_script("calls", "c.js")
        .map(|v| rt.display_value(&v));
    let calls: u32 = calls.as_deref().unwrap_or("").parse().unwrap_or(u32::MAX);
    assert!(
        calls < 20_000,
        "recursion made {calls} calls on a 10 000-step budget"
    );
    // A loop still stops (and so does one whose body is all straight-line code).
    let mut rt = limited();
    assert!(matches!(
        rt.eval_script("var n = 0; for (;;) { n++; }", "loop.js"),
        Err(bmux_js::JsError::Terminated(_))
    ));
    rt.set_step_budget(None);
    let n = rt.eval_script("n", "n.js").map(|v| rt.display_value(&v));
    let n: u32 = n.as_deref().unwrap_or("").parse().unwrap_or(u32::MAX);
    assert!(
        n < 10_000,
        "a loop ran {n} iterations on a 10 000-step budget"
    );
}

/// Receivers for the prototype-chain tests below: a shaped one and a dictionary-mode one
/// (a deleted property that was not the last added turns an object into a dictionary).
const CHAIN_HELPERS: &str = "
    function shaped(p) { return p === undefined ? {} : Object.create(p); }
    function dict(p) {
      var o = p === undefined ? {} : Object.create(p);
      o.a = 1; o.b = 2; delete o.a;
      return o;
    }
    function addK(o, k, v) { o[k] = v; }
    function addN(o, v) { o.zz = v; }
    function warm(p) {
      for (var i = 0; i < 300; i++) {
        addK(shaped(p), 'zz', i); addN(shaped(p), i);
        addK(dict(p), 'zz', i); addN(dict(p), i);
      }
    }
    function own(o) { return Object.prototype.hasOwnProperty.call(o, 'zz'); }
    function each(p, f) {
      var out = [];
      [shaped, dict].forEach(function (make) {
        var o = make(p); addK(o, 'zz', 'k'); out.push(f(o));
        var n = make(p); addN(n, 'n'); out.push(f(n));
      });
      return out.join(',');
    }
";

#[test]
fn cached_additions_see_a_setter_added_to_object_prototype_later() {
    check(
        &format!(
            "{CHAIN_HELPERS}
             warm();
             var log = [];
             Object.defineProperty(Object.prototype, 'zz',
               {{ set(v) {{ log.push(v); }}, configurable: true }});
             var r = each(undefined, own);
             delete Object.prototype.zz;
             warm();
             [r, log.join(':'), each(undefined, own)].join('|')"
        ),
        "false,false,false,false|k:n:k:n|true,true,true,true",
    );
}

#[test]
fn cached_additions_see_read_only_and_accessor_names_deeper_in_the_chain() {
    check(
        &format!(
            "{CHAIN_HELPERS}
             var mid = {{}}, p = Object.create(mid);
             warm(p);
             Object.defineProperty(mid, 'zz', {{ value: 0, writable: false, configurable: true }});
             var ro = each(p, own);
             var strict = (function () {{
               'use strict';
               try {{ var o = Object.create(p); o.zz = 1; return 'added'; }}
               catch (e) {{ return e instanceof TypeError; }}
             }})();
             delete mid.zz;
             warm(p);
             var hits = 0;
             Object.defineProperty(mid, 'zz', {{ get() {{}}, set(v) {{ hits++; }}, configurable: true }});
             var acc = each(p, own);
             [ro, strict, acc, hits].join('|')"
        ),
        "false,false,false,false|true|false,false,false,false|4",
    );
}

#[test]
fn cached_additions_see_a_prototype_change_on_the_chain() {
    // A proxy put on the chain after the additions were cached must see every later one.
    check(
        &format!(
            "{CHAIN_HELPERS}
             var mid = {{}}, p = Object.create(mid);
             warm(p);
             var log = [];
             Object.setPrototypeOf(mid, new Proxy({{}}, {{
               set(t, k, v, r) {{ log.push(String(k) + '=' + v); return true; }}
             }}));
             var viaProxy = each(p, own);
             Object.setPrototypeOf(mid, Object.prototype);
             warm(p);
             [viaProxy, log.join(':'), each(p, own)].join('|')"
        ),
        // (`dict` receivers' own `a` and `b` go to the trap too.)
        "false,false,false,false|zz=k:zz=n:a=1:b=2:zz=k:a=1:b=2:zz=n|true,true,true,true",
    );
}

#[test]
fn cached_additions_hold_through_frozen_and_non_extensible_prototypes() {
    // Freezing or sealing a prototype that lacks the name changes nothing for receivers;
    // one that has it read-only (after freezing) stops the additions.
    check(
        &format!(
            "{CHAIN_HELPERS}
             var p = {{}};
             warm(p);
             Object.freeze(p);
             var frozenLacks = each(p, own);
             var q = {{ zz: 1 }};
             warm(q);
             Object.freeze(q);
             var frozenHas = each(q, own);
             Object.preventExtensions(Object.prototype);
             warm();
             var sealedRoot = each(undefined, own);
             [frozenLacks, frozenHas, sealedRoot].join('|')"
        ),
        "true,true,true,true|false,false,false,false|true,true,true,true",
    );
}

#[test]
fn cached_additions_never_answer_for_reused_prototype_cells() {
    // Prototypes die young and their cells take new objects: an addition cached while a
    // prototype lacked the name must not apply to a later prototype in the same cell
    // that has a setter for it.
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.eval_script(
        &format!(
            "{CHAIN_HELPERS}
             var bad = 0, hits = 0, expect = 0;
             function round(withSetter) {{
               for (var i = 0; i < 2000; i++) {{
                 var p = {{}};
                 if (withSetter) Object.defineProperty(p, 'zz', {{ set(v) {{ hits++; }} }});
                 var a = shaped(p), b = dict(p), c = shaped(p), d = dict(p);
                 addK(a, 'zz', 1); addK(b, 'zz', 1); addN(c, 1); addN(d, 1);
                 var owned = [a, b, c, d].filter(own).length;
                 if (owned !== (withSetter ? 0 : 4)) bad++;
                 if (withSetter) expect += 4;
               }}
             }}"
        ),
        "t.js",
    )
    .unwrap();
    for _ in 0..4 {
        rt.eval_script("round(false)", "u.js").unwrap();
        rt.collect_garbage();
        rt.eval_script("round(true)", "v.js").unwrap();
        rt.collect_garbage();
    }
    let v = rt
        .eval_script("[bad, hits === expect].join()", "w.js")
        .unwrap();
    assert_eq!(rt.display_value(&v), "0,true");
}

#[test]
fn cached_proxy_traps_follow_their_handlers() {
    // Traps are cached by handler shape only when they are own data properties: a new
    // value, a getter, an inherited trap, a proxy handler and a deleted trap all show.
    check(
        "var out = [];
         function read(p) { return p.x; }
         function warm(p) { for (var i = 0; i < 200; i++) read(p); return read(p); }
         var h = { get(t, k) { return 'a'; } };
         var p = new Proxy({}, h);
         out.push(warm(p));
         h.get = function (t, k) { return 'b'; };
         out.push(warm(p));
         var reads = 0;
         var h2 = { get get() { reads++; return function () { return 'c'; }; } };
         out.push(warm(new Proxy({}, h2)), reads);
         class H { get(t, k) { return 'd'; } }
         var p3 = new Proxy({}, new H());
         out.push(warm(p3));
         H.prototype.get = function () { return 'e'; };
         out.push(warm(p3));
         var asked = [];
         var meta = new Proxy({ get(t, k) { return 'f'; } }, {
           get(t, k, r) { asked.push(String(k)); return t[k]; }
         });
         out.push(warm(new Proxy({}, meta)), asked.length);
         var h4 = { get(t, k) { return 'g'; } };
         var p4 = new Proxy({ x: 'target' }, h4);
         out.push(warm(p4));
         delete h4.get;
         out.push(warm(p4));
         // Handlers of other shapes keep their traps in other slots.
         var p5 = new Proxy({}, { get(t, k) { return 'h'; } });
         var p6 = new Proxy({}, { x: function () { return 'wrong'; }, get(t, k) { return 'i'; } });
         for (var i = 0; i < 200; i++) { read(p5); read(p6); }
         out.push(read(p5), read(p6));
         out.join()",
        "a,b,c,201,d,e,f,201,g,target,h,i",
    );
}

#[test]
fn cached_proxy_target_checks_follow_their_targets() {
    // The invariant checks are skipped by target shape only while the target's property
    // is absent or configurable: making it non-configurable, freezing the target or
    // turning it into a dictionary must bring the checks back.
    check(
        "var out = [];
         function read(p) { return p.x; }
         function has(p) { return 'x' in p; }
         function attempt(f, p) {
           try { for (var i = 0; i < 200; i++) f(p); return String(f(p)); }
           catch (e) { return e instanceof TypeError ? 'TypeError' : 'other'; }
         }
         var lie = { get() { return 'lie'; }, has() { return false; } };
         var t1 = { x: 1 };
         var p1 = new Proxy(t1, lie);
         out.push(attempt(read, p1), attempt(has, p1));
         Object.defineProperty(t1, 'x', { configurable: false });
         out.push(attempt(read, p1), attempt(has, p1));
         var t2 = { x: 1, y: 2 };
         var p2 = new Proxy(t2, lie);
         out.push(attempt(read, p2));
         Object.freeze(t2);
         out.push(attempt(read, p2));
         var t3 = { x: 1 };
         var p3 = new Proxy(t3, lie);
         out.push(attempt(has, p3));
         Object.preventExtensions(t3);
         out.push(attempt(has, p3));
         var t4 = { a: 0, x: 1 };
         var p4 = new Proxy(t4, lie);
         out.push(attempt(read, p4));
         delete t4.a;
         Object.defineProperty(t4, 'x', { writable: false, configurable: false });
         out.push(attempt(read, p4));
         // Shaped targets of other shapes: one configurable, one fixed from the start.
         var t5 = { x: 1 };
         var t6 = Object.defineProperty({}, 'x', { value: 1 });
         var p5 = new Proxy(t5, lie), p6 = new Proxy(t6, lie);
         out.push(attempt(has, p5), attempt(has, p6), attempt(read, p6));
         out.join()",
        "lie,false,lie,TypeError,lie,TypeError,false,TypeError,lie,TypeError,false,TypeError,TypeError",
    );
}

#[test]
fn regexp_flags_read_internal_flags_only_while_the_getters_are_original() {
    // A pristine RegExp's `flags` (and what `match` / `replace` / `split` read through it)
    // comes from its internal flags; a replaced flag getter or an own `flags` must be seen.
    check(
        "var out = [];
         var re = /a/gimsuy;
         out.push(re.flags, 'aAa'.match(/a/gi).length, 'xax'.replace(/a/, 'b'));
         var reads = [];
         var d = Object.getOwnPropertyDescriptor(RegExp.prototype, 'global');
         Object.defineProperty(RegExp.prototype, 'global', {
           get() { reads.push('global'); return d.get.call(this); }, configurable: true
         });
         out.push(/a/g.flags, reads.join(), 'aa'.match(/a/g).length, reads.length);
         Object.defineProperty(RegExp.prototype, 'global', d);
         var own = /a/g;
         Object.defineProperty(own, 'flags', { value: '' });
         out.push('aa'.match(own).length, /a/dy.flags);
         out.join()",
        "gimsuy,3,xbx,g,global,2,2,1,dy",
    );
}

#[test]
fn match_without_g_gives_what_exec_gives() {
    // A pristine RegExp's `match` skips the calls to `exec` and `flags`, not their results.
    check(
        r"var m = 'xaab'.match(/(?<as>a+)(z)?(b)/d);
          JSON.stringify([m, m.index, m.input, m.groups, m.indices, m.indices.groups,
            Object.getOwnPropertyNames(m).join()])",
        r#"[["aab","aa",null,"b"],1,"xaab",{"as":"aa"},[[1,4],[1,3],null,[3,4]],{"as":[1,3]},"0,1,2,3,length,index,input,groups,indices"]"#,
    );
    check("'abc'.match(/z/)", "null");
    // `lastIndex` is read and written only by `g` and `y`.
    check(
        "var r = /a/; r.lastIndex = 7; var m = 'ba'.match(r); [m.index, r.lastIndex].join()",
        "1,7",
    );
    check(
        "var r = /a/y, out = []; for (var i = 0; i < 4; i++) {
           var m = 'aab'.match(r); out.push(m && m.index, r.lastIndex); } out.join()",
        "0,1,1,2,,0,0,1",
    );
    check(
        "var n = 0, r = /a/; r.lastIndex = { valueOf() { n++; return 5 } };
         'ba'.match(r).index + ',' + n",
        "1,1",
    );
    check(
        "var r = Object.freeze(/a/y); try { 'a'.match(r) } catch (e) { e.constructor.name }",
        "TypeError",
    );
}

#[test]
fn match_without_g_stays_observable() {
    check(
        "var log = []; var exec = RegExp.prototype.exec; 'a'.match(/a/);
         RegExp.prototype.exec = function (s) { log.push(s); return exec.call(this, s) };
         log.push('ab'.match(/b/).index); RegExp.prototype.exec = exec;
         log.push('ab'.match(/b/).index); log.join()",
        "ab,1,1",
    );
    check(
        "var r = /a/; r.exec = () => ({ mine: 1 }); 'a'.match(r).mine",
        "1",
    );
    check(
        "var log = []; 'a'.match(/a/);
         Object.defineProperty(RegExp.prototype, 'flags', { get() { log.push('f'); return 'g' } });
         var n = 0, r = /a/; r.exec = function () { return n++ ? null : ['q'] };
         log.push('aa'.match(r)); log.join()",
        "f,q",
    );
}

/// A text without `$` in place of matches is put there as the general way would.
#[test]
fn plain_replacements_are_those_of_a_function() {
    check(
        r"const texts = ['', 'a', 'aXbXc', 'XX', '/a//b///c', 'caf\u00e9 \u00ff-\u00ff', 'a\u{1F600}b\u4e2d', 'no'.repeat(300)];
          const patterns = ['X', 'X*', '^', '$', '', '\\/+', '[^a]', '\\b', '(a)|(b)', '(?<=a)', '\u00ff', 'z', '(?:)'];
          const bad = []; let count = 0;
          for (const pattern of patterns) for (const flags of ['', 'g', 'y', 'gy', 'gu', 'gi', 'gm'])
            for (const text of texts) for (const by of ['', '-', 'XY', '\u00e9', '\u4e2d']) for (const at of [0, 2]) {
              const [one, other] = [new RegExp(pattern, flags), new RegExp(pattern, flags)];
              one.lastIndex = other.lastIndex = at;
              const [is, was] = [text.replace(one, by), text.replace(other, () => by)];
              count++;
              if (is !== was || one.lastIndex !== other.lastIndex) bad.push([pattern, flags, text, by, at]);
            }
          count + ' ' + JSON.stringify(bad.slice(0, 5))",
        "7280 []",
    );
}

#[test]
fn replace_without_a_match_gives_the_string_back() {
    check("'abc'.replace(/z/, 'y') === 'abc'", "true");
    check(
        "var r = /z/g; r.lastIndex = 2; 'abc'.replace(r, 'y') + r.lastIndex",
        "abc0",
    );
    check(
        "var r = /c/y; r.lastIndex = 1; 'abc'.replace(r, 'y') + r.lastIndex",
        "abc0",
    );
    check(
        r"'\u{1F600}'.replace(/\uDE00$/u, '') === '\u{1F600}'",
        "true",
    );
}

#[test]
fn a_literal_makes_a_new_object_each_time() {
    check(
        "function f(i) { var r = i ? /a/g : /a/gi; r.exec('xaa'); return r }
         var a = f(1), b = f(1), c = f(0); a.lastIndex = 9;
         [a !== b, b.lastIndex, c.lastIndex, a.source === b.source, c.flags, b.flags,
          Object.getOwnPropertyNames(b).join('|')].join()",
        "true,2,2,true,gi,g,lastIndex",
    );
    // Changing one object's pattern leaves the literal's others alone.
    check(
        "function f() { return /ab+/ } f().test('ab'); var r = f(); r.compile('c', 'i');
         [r.test('C'), r.source, f().test('abb'), f().source].join()",
        "true,c,true,ab+",
    );
    check(
        "function f() { return /x(?<n>y)/ } var out = [];
         for (var i = 0; i < 300; i++) out = f().exec('xy').groups.n + new Function('return /q' + i + '/')().test('q' + i); out",
        "ytrue",
    );
}

#[test]
fn catastrophic_patterns_throw_or_finish() {
    // Beyond the automata, the matcher's steps are limited.
    check(
        "try { /^(?=a)(?:a|a)*b/.test('a'.repeat(64)) } catch (e) { e.constructor.name + ': ' + e.message }",
        "RangeError: regular expression is too complex",
    );
    check("/^(?:a|a)*b/.test('a'.repeat(5000))", "false");
    check(
        "'x'.repeat(200000).match(/(?:(?!y)[^])*/)[0].length",
        "200000",
    );
}

#[test]
fn iterators_keep_their_place_when_deleted_entries_are_dropped() {
    // Deleting while iterating, with enough churn to drop the deleted entries many times.
    check(
        "const m = new Map(); for (let i = 0; i < 40; i++) m.set(i, i);
         const it = m.keys(); const seen = [];
         for (let i = 0; i < 10; i++) seen.push(it.next().value);
         for (let i = 0; i < 35; i++) m.delete(i);
         for (let i = 100; i < 1100; i++) { m.set(i, i); m.delete(i); }
         m.set('last', 1);
         for (const k of it) seen.push(k);
         seen.join()",
        "0,1,2,3,4,5,6,7,8,9,35,36,37,38,39,last",
    );
    // An iterator that is behind, one at the end that has not seen it yet, and a new one.
    check(
        "const s = new Set([1, 2, 3]); const a = s.values(), b = s.values();
         b.next(); b.next(); b.next();
         s.clear(); for (let i = 10; i < 200; i++) { s.add(i); if (i < 198) s.delete(i); }
         [[...a], [...b], [...s], a.next().done, s.size].join('|')",
        "198,199|198,199|198,199|true|2",
    );
    // `forEach` visits what its callback adds, once each, and not what it deletes.
    check(
        "const m = new Map([[0, 0]]); const seen = [];
         m.forEach((v, k) => { seen.push(k); m.delete(k); if (k < 500) m.set(k + 1, 0); });
         [seen.length, seen.at(-1), m.size].join()",
        "501,500,0",
    );
    // A deleted key set again goes to the end; the others keep their order and values.
    check(
        "const m = new Map(); for (let i = 0; i < 100; i++) m.set(i, 'v' + i);
         for (let i = 0; i < 97; i++) m.delete(i);
         for (let i = 0; i < 300; i++) { m.delete(98); m.set(98, 'n' + i); }
         [...m].join(';') + '/' + [97, 98, 99].map((k) => m.get(k)).join() + '/' + m.has(5)",
        "97,v97;99,v99;98,n299/v97,n299,v99/false",
    );
}

#[test]
fn chains_of_bound_functions_call_and_construct_the_innermost() {
    check(
        "'use strict'; const f = function (...a) { return [this, ...a].join(); };
         f.bind('t', 1).bind('u', 2).bind('v', 3)(4, 5)",
        "t,1,2,3,4,5",
    );
    // `new.target` is the innermost target whichever function of the chain it named, and
    // stays a function outside the chain.
    check(
        "function F(...a) { this.t = new.target; this.a = a; } class O {}
         const b1 = F.bind(null, 1), b2 = b1.bind(null, 2), b3 = b2.bind(null, 3);
         const same = [new b3(4), Reflect.construct(b3, [4], b3), Reflect.construct(b3, [4], b1),
             Reflect.construct(b3, [4], F)].every((o) => o.t === F && o.a.join() === '1,2,3,4');
         const other = Reflect.construct(b3, [], O), above = Reflect.construct(b1, [], b3);
         [same, other.t === O, other instanceof O, above.t === b3].join()",
        "true,true,true,true",
    );
}

/// Each function runs often before its array changes, so what the loop remembers is tested.
#[test]
fn typed_arrays_are_filled_and_sliced_at_once() {
    for buffer in ["ArrayBuffer", "SharedArrayBuffer"] {
        for (code, expected) in [
            ("new Int32Array(new B(24)).fill(-2, 1, -1)", "0,-2,-2,-2,-2,0"),
            ("new Uint8Array(new B(8), 2, 5).fill(300)", "44,44,44,44,44"),
            ("new Uint8Array((new Float64Array(new B(16)).fill(1.5, 1), new B(3))).fill(1, 2, 1)", "0,0,0"),
            ("new BigInt64Array(new B(24)).fill(-1n, 1)", "0,-1,-1"),
            ("new Uint16Array(new B(8)).fill(7, 9)", "0,0,0,0"),
            // Longer than what is written at once to shared memory.
            (
                "(() => { const a = new Uint32Array(new B(12000), 4).fill(9, 1, 2998); return [a[0], a.indexOf(0, 1), a.lastIndexOf(9), a.length]; })()",
                "0,2998,2997,2999",
            ),
            // Its buffer becomes shorter meanwhile.
            (
                "(() => { if (B !== ArrayBuffer) return '1,1,0,0'; const b = new B(4, { maxByteLength: 8 }), a = new Uint8Array(b);
                   a.fill(1, { valueOf() { b.resize(2); return 0; } }); b.resize(4); return a; })()",
                "1,1,0,0",
            ),
            ("(() => { const a = new Int16Array(new B(10), 2); a.set([1, 2, 3, 4]); return a.slice(1, -1); })()", "2,3"),
            ("new Uint8Array(new B(4)).slice(3, 1).length", "0"),
            // Into another part of the same memory: front to back.
            (
                "(() => { const b = new B(8), a = new Uint8Array(b); a.set([1, 2, 3, 4]);
                   a.constructor = { [Symbol.species]: function () { return new Uint8Array(b, 1); } };
                   a.slice(0, 4); return a; })()",
                "1,1,1,1,1,0,0,0",
            ),
        ] {
            check(&format!("{{ const B = {buffer}; String({code}) }}"), expected);
        }
    }
}

#[test]
fn typed_arrays_that_change_in_a_loop() {
    // The lengths it saw, and what it read from three turns before the change on.
    let tools = "const seen = (all) => all.filter((x, i) => x !== all[i - 1]).join('>');
         const read = (a, change) => {
             const lengths = [], values = [];
             for (let i = 0; i < 40; i++) {
                 if (i === 20) change();
                 lengths.push(a.length); values.push(a[3]); a[3] = i % 5;
             }
             return seen(lengths) + '/' + values.slice(17).join();
         };";
    for (code, expected) in [
        // Too short for the view: nothing is there.
        (
            "const b = new ArrayBuffer(8, { maxByteLength: 16 }); read(new Uint8Array(b, 0, 8), () => b.resize(4))",
            "8>0/".to_string() + "1,2,3" + &",".repeat(20),
        ),
        // It follows the length of its buffer.
        (
            "const b = new ArrayBuffer(8, { maxByteLength: 16 }); read(new Uint8Array(b), () => b.resize(3))",
            "8>3/".to_string() + "1,2,3" + &",".repeat(20),
        ),
        (
            "const b = new ArrayBuffer(8, { maxByteLength: 16 }); read(new Uint16Array(b), () => b.resize(15))",
            "4>7/1,2,3,4,0,1,2,3,4,0,1,2,3,4,0,1,2,3,4,0,1,2,3".to_string(),
        ),
        (
            "const b = new ArrayBuffer(8); read(new Uint8Array(b), () => b.transfer())",
            "8>0/".to_string() + "1,2,3" + &",".repeat(20),
        ),
        // Still long enough.
        (
            "const b = new ArrayBuffer(16, { maxByteLength: 16 }); read(new Uint8Array(b, 4, 4), () => b.resize(8))",
            "4/1,2,3,4,0,1,2,3,4,0,1,2,3,4,0,1,2,3,4,0,1,2,3".to_string(),
        ),
    ] {
        check(&format!("{tools} {code}"), &expected);
    }
}

#[test]
fn typed_arrays_in_loops() {
    // Every kind, with numbers that it does not hold as they are.
    let all = "const values = [0, -0, 1, -1, 1.5, 2.5, 127, 128, 254.5, 255.5, 300, -129, 65535, 65537, 2 ** 31, 2 ** 32 + 5, -(2 ** 33) - 7, 0.1, 1e300, NaN, Infinity, -Infinity];
         const show = (x) => Object.is(x, -0) ? '-0' : String(x);
         let out = [];
         for (const C of [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, Float16Array, Float32Array, Float64Array]) {
             const fast = new C(1), slow = new C(1);
             for (const v of values) {
                 fast[0] = v; slow.set([v]);
                 if (show(fast[0]) !== show(slow.at(0))) out.push(C.name + ' ' + v + ' ' + fast[0] + ' ' + slow.at(0));
             }
         } out.join() || 'same'";
    check(all, "same");
    // What is no element, and what is no number.
    check(
        "const a = new Uint8Array(3); const at = [0, -0, 2, 3, -1, 1.5, 2 ** 32, 2 ** 32 - 1, NaN, '1', '-0'];
         for (const i of at) a[i] = 7;
         [at.map((i) => a[i]).join(), a.join(), Object.keys(a).join()].join('/')",
        "7,7,7,,,,,,,7,/7,7,7/0,1,2",
    );
    check(
        "const a = new Uint8Array(2), values = [true, '12', null, undefined, { valueOf: () => 9 }, 3], got = [];
         for (const v of values) { a[1] = v; got.push(a[1]); } got.join()",
        "1,12,0,0,9,3",
    );
    check(
        "const a = new Uint8Array(1); let e; for (const v of [1, 2n]) try { a[0] = v } catch (x) { e = x.name } e + a[0]",
        "TypeError1",
    );
    check(
        "const a = new BigInt64Array(2); let e = ''; for (const v of [1n, -2n, 3]) try { a[1] = v } catch (x) { e = x.name }
         let s = 0n; for (let i = 0; i < a.length; i++) s += a[i]; e + s",
        "TypeError-2",
    );
    // The value is asked for first, and what that does to the array counts.
    check(
        "const b = new ArrayBuffer(4); const a = new Uint8Array(b);
         for (const v of [1, 2, { valueOf() { b.transfer(); return 3; } }, 4]) a[0] = v; [a.length, a[0]].join()",
        "0,",
    );
    // A view of the middle of a buffer reads and writes nothing else of it.
    check(
        "const all = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]), a = new Uint16Array(all.buffer, 2, 2), got = [];
         for (let i = 0; i < 4; i++) { got.push(a[i]); a[i] = 0x0909; } got.join() + '/' + all.join()",
        "1027,1541,,/1,2,9,9,9,9,7,8",
    );
    // One place for arrays of all kinds.
    check(
        "const sum = (x) => { let s = 0; for (let i = 0; i < x.length; i++) { x[i] += 1; s += x[i]; } return s; };
         const all = [[1, 2], new Uint8Array([255, 1]), new Float64Array([0.5]), { length: 1, 0: 4 }, new Uint8Array(0)];
         let out; for (let i = 0; i < 5; i++) out = all.map(sum); out.join()",
        "13,10,5.5,9,0",
    );
}

#[test]
fn the_length_of_typed_arrays_is_that_of_its_getter() {
    let tools = "const lengths = (x) => { let n = []; for (let i = 0; i < 6; i++) { if (i === 3) change(x); n.push(x.length); } return n.join(); };";
    for (change, expected) in [
        (
            "Object.defineProperty(x, 'length', { value: 9 })",
            "2,2,2,9,9,9",
        ),
        (
            "Object.defineProperty(Object.getPrototypeOf(Uint8Array).prototype, 'length', { get() { return 5; } })",
            "2,2,2,5,5,5",
        ),
        (
            "Object.defineProperty(Uint8Array.prototype, 'length', { value: 7 })",
            "2,2,2,7,7,7",
        ),
        // Another getter of the engine's own.
        (
            "const inherited = Object.getPrototypeOf(Uint8Array).prototype; Object.defineProperty(inherited, 'length', Object.getOwnPropertyDescriptor(inherited, 'byteOffset'))",
            "2,2,2,0,0,0",
        ),
        ("Object.setPrototypeOf(x, null)", "2,2,2,,,"),
        ("Object.setPrototypeOf(x, { length: 1 })", "2,2,2,1,1,1"),
        ("0", "2,2,2,2,2,2"),
    ] {
        check(
            &format!("{tools} function change(x) {{ {change} }} lengths(new Uint8Array(2))"),
            expected,
        );
    }
    check(
        "class Bytes extends Uint8Array { count() { let n = 0; for (let i = 0; i < 5; i++) n += this.length; return n; } }
         let e = ''; const get = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array).prototype, 'length').get;
         const other = Object.defineProperty({}, 'length', { get });
         for (const x of [new Bytes(3), other]) for (let i = 0; i < 3; i++) try { e += x.length } catch (x) { e += x.name }
         new Bytes(3).count() + e",
        "15333TypeErrorTypeErrorTypeError",
    );
}

#[test]
fn typed_arrays_inherit_no_names_that_are_numbers() {
    // The other object has the same shape and prototype.
    let tools = "const proto = Uint8Array.prototype;
         proto['1.5'] = 'x'; proto.NaN = 'y'; proto.more = 'm'; proto.Index = 'i';
         Object.defineProperty(proto, 'Infinity', { get() { return 'z'; } });
         const get = (x) => [x['1.5'], x.NaN, x.Infinity, x['-0'], x.more, x.Index, x.none].join();
         const name = (x, names) => names.map((n) => x[n]).join();
         const names = ['1.5', 'NaN', 'Infinity', '-0', 'more', 'Index', 'none'];
         const bytes = new Uint8Array(1), other = Object.create(proto);
         const seen = new Set();
         const look = (x) => { for (let i = 0; i < 4; i++) seen.add(get(x)).add(name(x, names)); };";
    for (order, expected) in [
        ("look(bytes); look(other);", ",,,,m,i,/x,y,z,,m,i,"),
        ("look(other); look(bytes);", "x,y,z,,m,i,/,,,,m,i,"),
        (
            "for (let i = 0; i < 4; i++) { look(other); look(bytes); }",
            "x,y,z,,m,i,/,,,,m,i,",
        ),
    ] {
        check(&format!("{tools} {order} [...seen].join('/')"), expected);
    }
    // What is not there may come later, and methods may change.
    check(
        "const a = new Uint8Array([3, 1, 2]), out = [];
         for (let i = 0; i < 9; i++) {
             if (i === 3) a.sum = () => 'own';
             if (i === 6) { delete a.sum; Uint8Array.prototype.sum = function () { return this.length; }; }
             out.push(a.sum ? a.sum() : a.sum);
         } out.join()",
        ",,,own,own,own,3,3,3",
    );
}

#[test]
fn properties_are_added_in_a_loop() {
    // The same assignment for many objects, and something else about the last ones.
    let tools = "function Point(x) { this.x = x; this.y = 1; }
         const add = (o, v) => { 'use strict'; try { o.z = v; } catch (e) { return e.name; } return Object.keys(o).join('') + o.z; };
         const run = (change, make = () => new Point(1)) => {
             let out = [];
             for (let i = 0; i < 40; i++) {
                 if (i === 30) change();
                 const o = make(i);
                 out.push(add(o, i));
             }
             return out[29] + '>' + out[30] + '>' + out[39];
         };";
    for (code, expected) in [
        ("run(() => {})", "xyz29>xyz30>xyz39"),
        // The prototype gets a setter, or a property that cannot be written.
        (
            "let got = 0; run(() => Object.defineProperty(Point.prototype, 'z', { get: () => 7, set(v) { got += v; } })) + got",
            "xyz29>xy7>xy7345",
        ),
        (
            "run(() => Object.defineProperty(Object.prototype, 'z', { get: () => 7, set() {}, configurable: true }))",
            "xyz29>xy7>xy7",
        ),
        (
            "run(() => Object.defineProperty(Point.prototype, 'z', { value: 8 }))",
            "xyz29>TypeError>TypeError",
        ),
        (
            "run(() => { Point.prototype.z = 3; })",
            "xyz29>xyz30>xyz39",
        ),
        // Another prototype, that of all or of one.
        (
            "run(() => Object.setPrototypeOf(Point.prototype, { set z(v) {}, get z() { return 5; } }))",
            "xyz29>xy5>xy5",
        ),
        (
            "run(() => {}, (i) => i < 30 ? new Point(1) : Object.setPrototypeOf(new Point(1), { set z(v) {}, get z() { return 5; } }))",
            "xyz29>xy5>xy5",
        ),
        // Objects that take no more.
        (
            "run(() => {}, (i) => i < 30 ? new Point(1) : Object.preventExtensions(new Point(1)))",
            "xyz29>TypeError>TypeError",
        ),
        (
            "run(() => {}, (i) => i < 30 ? new Point(1) : Object.freeze(new Point(1)))",
            "xyz29>TypeError>TypeError",
        ),
        // One that is a prototype itself: those that inherit from it see what it got.
        (
            "let all = []; const kids = [];
             run(() => {}, (i) => { const o = new Point(1); if (i > 30) { const kid = Object.create(o); all.push(kid.z); kids.push(kid); } return o; });
             all.join('') + kids.map((k) => k.z).join()",
            "31,32,33,34,35,36,37,38,39",
        ),
        (
            "let names = ''; run(() => {}, (i) => i < 30 ? new Point(1) : new Proxy(new Point(1), { set(o, k, v) { names += k; return Reflect.set(o, k, v + 1); } })) + names",
            "xyz29>xyz31>xyz40zzzzzzzzzz",
        ),
    ] {
        check(&format!("{tools} {code}"), expected);
    }
    // Objects of the same shape that differ in something else, with any number of properties: some
    // have room for one more.
    check(
        "const wrong = [], proto = { set z(v) { this.got = v; }, get z() { return 5; } };
         const add = () => Function('o', 'v', '\"use strict\"; try { o.z = v; } catch (e) { return e.name; } return Object.keys(o).length + \"/\" + o.z;');
         const nan = () => Function('o', 'o.NaN = 1; return Object.keys(o).length;');
         for (let n = 0; n < 12; n++) {
             const fill = (o) => { for (let i = 0; i < n; i++) o['p' + i] = i; return o; };
             const see = (of, make, name, expected, base = () => ({})) => {
                 const set = of();
                 for (let i = 0; i < 9; i++) set(fill(base()), i);
                 const got = set(make(), 1);
                 if (got !== expected) wrong.push([n, name, got]);
             };
             see(add, () => fill(Object.create(proto)), 'prototype', n + 1 + '/5');
             see(add, () => Object.preventExtensions(fill({})), 'not extensible', 'TypeError');
             see(add, () => Object.freeze(fill({})), 'frozen', 'TypeError');
             see(nan, () => fill(new Uint8Array(1)), 'number', n + 1, () => Object.create(Uint8Array.prototype));
             // One that inherits from it learns what it got.
             const parent = fill({}), kid = Object.create(parent), read = Function('o', 'return o.z');
             for (let i = 0; i < 9; i++) read(kid);
             see(add, () => parent, 'parent', n + 1 + '/1');
             if (read(kid) !== 1) wrong.push([n, 'kid', read(kid)]);
         }
         wrong.join(' ') || 'right'",
        "right",
    );
    // Objects that look like ordinary ones and do something else with the name.
    check(
        "const wrong = [], ordinary = [], put = (o, v) => { o.a = 1; o.Infinity = v; return Object.keys(o).join(); }, size = (o, v) => { o.a = 1; try { o.length = v; } catch (e) { return e.name; } return o.length; };
         const strict = (o, v) => { 'use strict'; o.a = 1; try { o.length = v; } catch (e) { return e.name; } return o.length; };
         const as = (o) => Object.setPrototypeOf(o, Object.prototype);
         for (let i = 0; i < 6; i++) {
             if (put({}, i) !== 'a,Infinity') wrong.push('object');
             if (put(as(new Uint8Array(1)), i) !== '0,a') wrong.push('typed array');
             if (size({}, 2) !== 2 || strict({}, 2) !== 2) wrong.push('length');
             if (strict(as(new String('abc')), 1) !== 'TypeError') wrong.push('string');
             const list = as([1, 2, 3]); if (strict(list, 1) !== 1 || 1 in list) wrong.push('array');
         }
         wrong.join(' ') || 'right'",
        "right",
    );
}

#[test]
fn arrays_and_the_like_keep_their_own_names() {
    // They can have the shape of an ordinary object, for which the caches know something else.
    check(
        "const wrong = [], P = {}, own = (o) => Object.getOwnPropertyNames(o).join();
         const put = (o) => { o.a = 1; o.length = 1; }, other = (o) => { o.a = 1; o.length = 1; }, by = (o, k) => { o.a = 1; o[k] = 1; };
         class Q {}
         for (const proto of [Array.prototype, P, null, Q.prototype, Object.prototype]) for (const [n, site] of [put, other, by].entries()) for (let i = 0; i < 6; i++) {
             if (n !== 1) site(Object.create(proto), 'length');
             const list = Object.setPrototypeOf([1, 2, 3], proto); site(list, 'length');
             if (list.length !== 1 || own(list) !== '0,length,a') wrong.push('added ' + n);
         }
         // Accessors that a prototype has, as names that some kinds of objects have or refuse themselves.
         let asked = []; const kind = (o) => Array.isArray(o) ? 'array' : typeof o?.valueOf?.() === 'string' ? 'string' : ArrayBuffer.isView(o) ? 'typed' : 'object';
         const accessors = { get length() { asked.push(kind(this)); return 'get'; }, set length(v) { asked.push(kind(this)); }, get NaN() { asked.push(kind(this)); return 'get'; }, set NaN(v) { asked.push(kind(this)); }, valueOf: Object.prototype.valueOf };
         const length = (o) => { o.length = 1; return o.length; }, nan = (o) => { o.NaN = 1; return o.NaN; }, only = (o) => o.length, ask = (o) => o.NaN;
         for (let i = 0; i < 6; i++) for (const [use, make, value, calls] of [[length, () => ({}), 'get', 2], [length, () => [1, 2, 3], 1, 0], [length, () => new String('abc'), 3, 0], [only, () => ({}), 'get', 1], [only, () => [1, 2], 2, 0], [only, () => new String('ab'), 2, 0],
             [nan, () => ({}), 'get', 2], [nan, () => [1], 'get', 2], [nan, () => new Uint8Array(1), undefined, 0], [ask, () => ({}), 'get', 1], [ask, () => new Uint8Array(1), undefined, 0]]) {
             const o = Object.setPrototypeOf(make(), accessors); o.a = 1; asked = [];
             const got = use(o); if (got !== value || asked.length !== calls) wrong.push([kind(o), use.name, got, asked.join()].join(':'));
         }
         // Fields of classes.
         class Base { constructor(o) { return o; } }
         class Field extends Base { a = 1; length = 1; }
         for (let i = 0; i < 6; i++) {
             const plain = {}, list = Object.setPrototypeOf([1, 2, 3], Object.prototype); new Field(plain);
             try { new Field(list); wrong.push('no error'); } catch (e) { if (e.name !== 'TypeError') wrong.push(e.name); }
             if (own(plain) !== 'a,length' || own(list) !== '0,1,2,length,a') wrong.push('fields ' + own(list));
         }
         [...new Set(wrong)].join(' ') || 'right'",
        "right",
    );
    // Values that a prototype has as such names.
    check(
        "const seen = [], values = { length: 5, NaN: 7 }, calls = { NaN: () => 'called' }, by = (o, k) => o[k];
         const len = (o) => o.length, nan = (o) => o.NaN, call = (o) => { try { return o.NaN(); } catch (e) { return e.name; } };
         function self() { return this.length; } function selfNaN() { return this.NaN; }
         const make = [() => ({}), () => new String('abc'), () => new Uint8Array(2), () => [1, 2, 3]];
         for (let i = 0; i < 6; i++) for (const m of make) {
             const o = Object.setPrototypeOf(m(), values); o.a = 1;
             seen.push([len(o), nan(o), self.call(o), selfNaN.call(o), by(o, 'length'), by(o, 'NaN'), call(Object.setPrototypeOf(m(), calls))].join());
         }
         [...new Set(seen)].join(' ')",
        "5,7,5,7,5,7,called 3,7,3,7,3,7,called 5,,5,,5,,TypeError",
    );
    check(
        "const seen = [], len = (o) => o.length; function self() { return this.length; }
         const make = [() => ({}), () => [1, 2], () => new String('abc'), () => (function () { return arguments; })(1), () => function (a, b, c, d) {}, () => new Uint8Array(3)];
         for (const proto of [{}, { get length() { return 'g'; } }, { length: 9 }]) for (let i = 0; i < 6; i++) seen.push(make.map((m) => {
             const o = Object.setPrototypeOf(m(), proto); o.a = 1;
             const all = [self.call(o), len(o), Reflect.get(o, 'length')]; return all.every((x) => x === all[0]) ? String(all[0]) : 'not one: ' + all;
         }).join());
         [...new Set(seen)].join(' ')",
        "undefined,2,3,1,4,undefined g,2,3,1,4,g 9,2,3,1,4,9",
    );
}

#[test]
fn comparisons_that_jump_agree_with_those_that_do_not() {
    // Every pair of values, by all four operators, jumping if it holds and if it does not.
    check(
        "const object = {}, symbol = Symbol('s'), text = 'some text';
         const values = [undefined, null, true, false, 0, -0, 1, NaN, '', '0', '1', text, ['some', 'text'].join(' '), 'other', 1n, 10n ** 30n, 10n ** 30n, object, {}, [], [1], symbol, Symbol('s'),
             { valueOf: () => 1 }, () => 1];
         const wrong = [];
         const strict = (a, b) => a === undefined || a === null || typeof a !== 'object' && typeof a !== 'function' && typeof a !== 'symbol'
             ? typeof a === typeof b && (a === null) === (b === null) && (typeof a === 'number' ? a <= b && a >= b : String(a) + '|' + 1 / Number(typeof a === 'string') === String(b) + '|' + 1 / Number(typeof b === 'string'))
             : new Set([a]).has(b);
         for (let turn = 0; turn < 3; turn++) for (const a of values) for (const b of values) {
             const is = strict(a, b), all = [];
             if (a === b) all.push(true); else all.push(false);
             if (a !== b) all.push(false); else all.push(true);
             if (!(a === b)) all.push(false); else all.push(true);
             if (!(a !== b)) all.push(true); else all.push(false);
             all.push(a === b, !(a !== b));
             if (all.some((x) => x !== is)) wrong.push(String(a) + '===' + String(b) + all);
             const same = a == b, loose = [];
             if (a == b) loose.push(true); else loose.push(false);
             if (a != b) loose.push(false); else loose.push(true);
             if (!(a == b)) loose.push(false); else loose.push(true);
             if (!(a != b)) loose.push(true); else loose.push(false);
             if (loose.some((x) => x !== same) || is && !same) wrong.push(String(a) + '==' + String(b) + loose);
         } wrong.join() || 'right'",
        "right",
    );
    check(
        "let calls = 0; const one = { valueOf() { calls++; return 1; } }; let equal = 0;
         for (let i = 0; i < 5; i++) { if (one == 1) equal++; if (one != 1) equal--; if (one === 1) equal = NaN; } [calls, equal].join()",
        "10,5",
    );
}

#[test]
fn names_are_found_wherever_they_are_asked_for() {
    // In one place, by name and by key: objects that differ in where they have it, and that change.
    check(
        "const symbol = Symbol('n'), wrong = [], proto = { n: 'p', [symbol]: 'ps' };
         const read = (o) => [o.n, o['' + 'n'], o[symbol]].join();
         const own = (x) => ({ n: x, [symbol]: x + 's' });
         class Other { get n() { return 'get'; } get [symbol]() { return 'gets'; } }
         const list = Object.assign(['x'], own('a')), bag = {}; for (let i = 0; i < 2000; i++) bag['k' + i] = i;
         const all = () => [
             [own('1'), '1,1,1s'], [{ m: 1, ...own('2') }, '2,2,2s'], [Object.create(proto), 'p,p,ps'], [Object.create(Object.create(proto)), 'p,p,ps'],
             [{}, ',,'], [{ m: 1 }, ',,'], [Object.create(null), ',,'], [new Other(), 'get,get,gets'], [Object.create(new Other()), 'get,get,gets'], [list, 'a,a,as'],
             [bag, ',,'], [Object.create(bag), ',,'], [new Uint8Array(1), ',,'], ['text', ',,'], [5, ',,'],
             [new Proxy({}, { get: (o, k) => typeof k }), 'string,string,symbol'], [Object.assign(() => 1, own('f')), 'f,f,fs'],
         ];
         const look = (when) => { for (let i = 0; i < 4; i++) for (const [o, expected] of all()) { const got = read(o); if (got !== expected) wrong.push([when, i, expected, got].join(' ')); } };
         look('first');
         proto.n = 'q'; proto[symbol] = 'qs';
         for (const [o, expected] of all().filter(([, x]) => x[0] === 'p')) if (read(o) !== 'q,q,qs') wrong.push('changed');
         proto.n = 'p'; proto[symbol] = 'ps'; look('back');
         // What nobody had is there for all.
         const plain = all().filter(([o, x]) => x === ',,' && Object(o) instanceof Object);
         for (const [o] of plain) read(o);
         Object.prototype.n = 'all'; Object.defineProperty(Object.prototype, symbol, { get: () => 'alls', configurable: true });
         for (const [o] of plain) if (read(o) !== 'all,all,alls') wrong.push('all ' + read(o));
         delete Object.prototype.n; delete Object.prototype[symbol]; look('last');
         wrong.join(' | ') || 'right'",
        "right",
    );
    // Lengths, indexes as text, and keys that are asked.
    check(
        "const get = (o, k) => o[k], out = [];
         let asked = 0; const key = { toString() { asked++; return 'n'; } };
         for (let i = 0; i < 4; i++) out.push([get([7, 8], 'length'), get([7, 8], '1'), get({ 1: 'one' }, '1'), get({ length: 5 }, 'length'), get('abc', 'length'), get({ n: 3 }, key), get({ null: 0 }, null)].join());
         new Set(out).size + out[0] + asked",
        "12,8,one,5,3,3,04",
    );
    check(
        "const set = (o, k, v) => { 'use strict'; try { o[k] = v; } catch (e) { return e.name; } return Object.keys(o).join('') + o[k]; };
         const symbol = Symbol(), out = []; let got = 0;
         for (let i = 0; i < 4; i++) out.push([set({}, 'n', 1), set({ n: 1 }, 'n', 2), set({ m: 1 }, 'n', 3), set({}, symbol, 4), set({ [symbol]: 1 }, symbol, 5),
             set(Object.freeze({ n: 1 }), 'n', 2), set(Object.preventExtensions({}), 'n', 2), set({ set n(v) { got += v; }, get n() { return got; } }, 'n', 1), set({ get n() { return 1; } }, 'n', 1),
             set([1, 2, 3], 'length', 1), set([], '1', 1), set(Object.create({ get n() { return 1; } }), 'n', 2)].join());
         out.join(' ') + got",
        &([1, 2, 3, 4]
            .map(|i| format!("n1,n2,mn3,4,5,TypeError,TypeError,n{i},TypeError,01,11,TypeError"))
            .join(" ")
            + "4"),
    );
    // A prototype in between that gets the name, or another prototype.
    check(
        "const read = (o) => o.n, get = (o, k) => o[k], top = { n: 't', z: 1 }, wrong = [];
         const make = () => { const middle = Object.create(top); return [middle, Object.create(middle), Object.assign(Object.create(middle), { m: 1 }), Object.assign(Object.create(middle), { l: 1 })]; };
         for (const [name, change, after] of [['shadowed', (m) => { m.n = 'm'; }, 'm'], ['by a getter', (m) => Object.defineProperty(m, 'n', { get: () => 'g' }), 'g'],
             ['another prototype', (m) => Object.setPrototypeOf(m, { x: 0, n: 'o' }), 'o'], ['none', (m) => Object.setPrototypeOf(m, null), undefined], ['deleted', () => { delete top.n; top.y = 'y'; }, undefined]]) {
             const [middle, ...all] = make();
             for (let i = 0; i < 4; i++) for (const o of all) if (read(o) !== 't' || get(o, 'n') !== 't') wrong.push(name + ' before');
             change(middle);
             for (let i = 0; i < 2; i++) for (const o of all) if (read(o) !== after || get(o, 'n') !== after) wrong.push(name + ' ' + read(o) + get(o, 'n'));
         }
         wrong.join(' ') || 'right'",
        "right",
    );
    // Strings have the methods of their prototype, whatever becomes of it.
    check(
        "const wrong = [], own = String.prototype.trim, read = (s) => [typeof s.trim, s.length, s.nothing, s.extra, s.trim === own].join();
         const expect = (when, expected) => { for (let i = 0; i < 4; i++) for (const s of ['a', 'bcd', Object('e'), 'f']) { const got = read(s).replace(/,3,/, ',1,'); if (got !== expected) wrong.push(when + ' ' + got); } };
         expect('first', 'function,1,,,true');
         String.prototype.extra = 'x'; expect('added', 'function,1,,x,true');
         Object.defineProperty(String.prototype, 'extra', { get() { return typeof this.valueOf() + 'g'; }, configurable: true }); expect('getter', 'function,1,,stringg,true');
         delete String.prototype.extra; expect('deleted', 'function,1,,,true');
         String.prototype.trim = 5; expect('replaced', 'number,1,,,false');
         delete String.prototype.trim; expect('gone', 'undefined,1,,,false');
         Object.prototype.trim = own; expect('inherited', 'function,1,,,true');
         wrong.join(' ') || 'right'",
        "right",
    );
    check(
        "function strict() { 'use strict'; return this.length; } function sloppy() { return this.length; }
         const seen = []; for (let i = 0; i < 4; i++) for (const f of [strict, sloppy]) seen.push([f.call('abc'), f.call([1]), f.call({ length: 7 }), f.call({}), f.call('')].join());
         [...new Set(seen)].join(' ')",
        "3,1,7,,0",
    );
}

#[test]
fn properties_that_a_prototype_has_as_values_are_added() {
    // What becomes of the prototype's one afterwards counts, in places that have added it before.
    check(
        "const wrong = [], add = (o, v) => { 'use strict'; try { o.n = v; } catch (e) { return e.name; } return Object.keys(o).join() + o.n; }, by = (o, k, v) => { 'use strict'; try { o[k] = v; } catch (e) { return e.name; } return Object.keys(o).join() + o.n; };
         const both = (when, make, expected) => { for (let i = 0; i < 4; i++) for (const f of [(o) => add(o, i), (o) => by(o, 'n', i), (o) => { Reflect.set(o, 'n', i); return Object.keys(o).join() + o.n; }]) { const got = f(make()); const want = typeof expected === 'function' ? expected(i, f) : expected + i; if (got !== want && !(got === 'NaN' || want === 'TypeError' && got === 'd')) wrong.push(when + ':' + got); } };
         const make = [(P) => () => new P(), (P) => () => { const o = new P(); o.a = 1; return o; }, (P) => () => Object.create(new P())];
         for (const [k, of] of make.entries()) {
             const pre = k === 1 ? 'a,n' : 'n';
             const changes = {
                 'read only': [(p) => Object.defineProperty(p, 'n', { writable: false }), 'refused'], 'frozen': [(p) => Object.freeze(p), 'refused'],
                 'a getter': [(p) => Object.defineProperty(p, 'n', { get: () => 'd', configurable: true }), 'refused'], 'deleted': [(p) => { delete p.n; }, 'added'], 'another value': [(p) => { p.n = 'e'; }, 'added'],
                 'a setter': [(p) => Object.defineProperty(p, 'n', { set(v) { this.m = v; }, configurable: true }), 'set'],
                 'nearer': [(p, P) => { const near = Object.create(p, { n: { value: 'd', writable: false } }); P.prototype = near; }, 'refused'],
                 'a proxy': [(p) => Object.setPrototypeOf(p, new Proxy({}, { set(t, k, v, r) { return Reflect.defineProperty(r, 'by', { value: v, enumerable: true, configurable: true, writable: true }); } })) && delete p.n, 'proxy'],
             };
             for (const [name, [change, result]] of Object.entries(changes)) {
                 const P = function () {}; P.prototype.n = 'd'; const o = of(P); both(k + name + ' before', o, pre); change(P.prototype, P);
                 const got = [], seen = () => { const x = o(); got.push(add(x, 7)); const y = o(); got.push(by(y, 'n', 7)); };
                 seen(); seen();
                 const want = result === 'added' ? pre + 7 : result === 'refused' ? 'TypeError' : (result === 'proxy' ? 'by' : k === 1 ? 'a,m' : 'm') + 'undefined';
                 if (got.some((x) => x !== want)) wrong.push([k, name, want, got].join(':'));
             }
         }
         wrong.slice(0, 5).join(' ') || 'right'",
        "right",
    );
}

/// Texts of one byte a unit and of two are found in each other, from the end and at a place.
#[test]
fn searches_agree_with_slices() {
    let code = r"
const wrong = [], texts = ['', 'a', 'ab', 'aab', 'abaabaab', 'b\u00e9b\u00e9', 'x'.repeat(30) + 'ab'];
const wide = (text) => ('\u4e00' + text).slice(1);
const hays = [...texts, ...texts.map(wide), ...texts.map((t) => t + '\u4e00' + t), 'r'.concat('ope'.repeat(9), 'ab')];
const needles = [...texts, ...texts.map(wide), '\u4e00', 'a\u4e00', 'b\u4e00a', '\u0161', 'e'];
for (const hay of hays) for (const needle of needles) {
  const at = (i) => i + needle.length <= hay.length && hay.slice(i, i + needle.length) === needle;
  for (const from of [undefined, -1, 0, 1, 2, 5, 31, 99, Infinity, NaN]) {
    let last = -1;
    const end = from === undefined || Number.isNaN(from) ? Infinity : Math.max(from, 0);
    for (let i = 0; i <= hay.length && i <= end; i++) if (at(i)) last = i;
    const start = Math.min(Math.max(from || 0, 0), hay.length);
    const stop = from === undefined ? hay.length : start;
    const got = [hay.lastIndexOf(needle, from), hay.startsWith(needle, from), hay.endsWith(needle, from)];
    const want = [last, at(start), stop >= needle.length && at(stop - needle.length)];
    if (got.join() !== want.join()) wrong.push(JSON.stringify([hay, needle, String(from), got, want]));
  }
}
wrong.slice(0, 3).join(' ') || 'right'";
    check(code, "right");
}

/// What a `for`-`in` loop gives: what is inherited after what is the object's own, nothing twice,
/// nothing that is hidden or went meanwhile.
#[test]
fn for_in_loops() {
    let keys = |object: &str, body: &str| {
        format!(
            "(() => {{ const o = {object}, seen = []; for (const k in o) {{ seen.push(k); {body} }} return seen.join(); }})()"
        )
    };
    let cases = [
        ("({ b: 1, a: 2, 1: 0, [Symbol.iterator]: 3 })", "", "1,b,a"),
        ("({})", "", ""),
        ("[]", "", ""),
        ("[4, , 5]", "", "0,2"),
        ("Object.assign([4], { x: 1 })", "", "0,x"),
        ("'ab'", "", "0,1"),
        ("new Uint8Array(2)", "", "0,1"),
        (
            "Object.create({ a: 1, b: 2 }, { c: { enumerable: true }, a: { value: 1 } })",
            "",
            "c,b",
        ),
        (
            "Object.create(Object.create({ a: 1, b: 2 }, { a: { value: 1 } }))",
            "",
            "b",
        ),
        (
            "Object.create({ a: 1, b: 2, c: 3 })",
            "delete Object.getPrototypeOf(o).b;",
            "a,c",
        ),
        ("({ a: 1, b: 2, c: 3 })", "delete o.b; o.d = 1;", "a,c"),
        (
            "({ a: 1, b: 2, c: 3 })",
            "Object.defineProperty(o, 'b', { enumerable: false });",
            "a,c",
        ),
        (
            "({ a: 1, b: 2, __proto__: { b: 1, c: 1 } })",
            "delete o.b;",
            "a,c",
        ),
        ("new (class { x = 1; get y() {} #z = 1 })", "", "x"),
        (
            "new (function F() { this.x = 1; F.prototype.y = 1; })",
            "",
            "x,y",
        ),
        (
            "Object.create(new Proxy({ a: 1, b: 2 }, { ownKeys: () => ['b', 'a'] }), { a: {} })",
            "",
            "b",
        ),
        ("Object.freeze({ a: 1, b: 2 })", "", "a,b"),
        ("null", "", ""),
    ];
    for (object, body, expected) in cases {
        check(&keys(object, body), expected);
    }
    check(
        "(() => { Object.prototype.q = 1; const seen = []; for (const k in { a: 1 }) seen.push(k);
            delete Object.prototype.q; for (const k in { a: 1 }) seen.push(k); return seen.join(); })()",
        "a,q,a",
    );
}
