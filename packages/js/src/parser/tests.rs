use super::{ParseOptions, parse as parse_in};

fn parse(
    src: &str,
    options: ParseOptions,
) -> Result<crate::ast::Program<'static>, crate::lexer::SyntaxError> {
    let src: &'static str = Box::leak(src.to_string().into_boxed_str());
    let arena: &'static crate::arena::Arena = Box::leak(Box::default());
    parse_in(src, arena, options)
}

fn ok(src: &str) {
    if let Err(e) = parse(src, ParseOptions::default()) {
        panic!("{src:?} should parse: {e}");
    }
}

fn ok_module(src: &str) {
    if let Err(e) = parse(
        src,
        ParseOptions {
            module: true,
            ..ParseOptions::default()
        },
    ) {
        panic!("{src:?} should parse as module: {e}");
    }
}

fn err(src: &str) {
    assert!(
        parse(src, ParseOptions::default()).is_err(),
        "{src:?} should fail"
    );
}

#[test]
fn statements() {
    ok("var a = 1, b; let c = 2; const d = 3;");
    ok("if (a) b(); else { c() }");
    ok("for (var i = 0; i < 10; i++) {} for (let x of y) {} for (const k in o) {}");
    ok("for (;;) break; while (1) continue; do x(); while (y) z()");
    ok("a: for (;;) { b: for (;;) continue a; }");
    ok("switch (x) { case 1: f(); break; default: g() }");
    ok("try { a() } catch (e) { b() } finally { c() } try {} catch {}");
    ok("with (o) x;");
    ok("function f(a, b = 1, ...c) { return a }");
    ok("label: function f() {}");
    ok("if (x) function f() {}");
    ok("let \n x = 1");
    ok("var let = 1; let;");
    ok("for (let in o);");
    ok("for (x of y);");
    ok("for ([a, b] of c);");
    ok("for (var x = 1 in o);");
}

#[test]
fn expressions() {
    ok("a = b ? c : d, e");
    ok("a ** b ** c; (-a) ** b");
    ok("a ?? b; (a || b) ?? c");
    ok("a?.b?.[c]?.(d)");
    ok("new a.b.c(); new new X()();");
    ok("x = function () { new.target }");
    ok("`a${b}c${`d${e}`}`; tag`x${y}`");
    ok("/[/]/g.test(s); a / b / c");
    ok(
        "({ a, b: c, [d]: e, get f() {}, set f(v) {}, async g() {}, *h() {}, async *i() {}, ...j })",
    );
    ok("[a, , b, ...c]");
    ok("(a, b) => a + b; async (a) => await a; x => x; async x => x; () => {}");
    ok("({ a, b } = c); [a, [b], { c }] = d; ({ a = 1 } = b)");
    ok("a ||= b; a &&= b; a ??= b");
    ok(
        "class A extends B { #x = 1; static #y; constructor() { super(); } get #z() { return this.#x } static { this.q = 1 } m() { return #x in this } }",
    );
    ok("async function f() { for await (const x of y) {} await z }");
    ok("function* g() { yield; yield* x; yield a, b }");
    ok("typeof x; void 0; delete o.p; !a; ~b; -c; +d; ++e; f--");
    ok("a\n++b");
    ok("import('x');");
}

#[test]
fn modules() {
    ok_module(
        "import a, { b as c, d } from 'm'; import * as ns from 'n'; export { a, c as e }; export default 1;",
    );
    ok_module(
        "export const x = 1; export function f() {} export class C {} export * from 'm'; export * as y from 'n';",
    );
    ok_module("await 1; export { x as 'string name' }; var x;");
    ok_module("import.meta.url");
}

#[test]
fn early_errors() {
    err("let a; let a;");
    err("let a; var a;");
    err("const a;");
    err("break;");
    err("continue;");
    err("a: a: ;");
    err("x: while (1) { (function () { break x; }) }");
    err("'use strict'; with (a) b;");
    err("'use strict'; var eval;");
    err("'use strict'; 010");
    err("'use strict'; '\\07'");
    err("function f(a, a) { 'use strict' }");
    err("function f(a = 1) { 'use strict' }");
    err("(a, a) => 1");
    err("return 1");
    err("a ?? b || c");
    err("-a ** b");
    err("({ a = 1 })");
    err("1 = 2");
    err("a++ = 1");
    err("new.target");
    err("super.x");
    err("class A { constructor() {} constructor() {} }");
    err("class A { constructor() { super() } }");
    err("class A { #x; #x; }");
    err("class A { m() { this.#y } }");
    err("this.#x");
    err("function* g() { yield = 1 }");
    err("async function f() { var await; }");
    err("a?.b = 1");
    err("a?.b`c`");
    err("import a from 'b'");
    err("for (let of x);");
    err("for (let x of y, z);");
    err("let [a, a] = b;");
    err("(...a, b) => 1");
    err("({ get a(x) {} })");
    err("`\\u{` ");
    err("/a/gg");
    err("({a: 1} = 1)");
    err("({a}) => { 'use strict'; }");
}

/// Whether the function named `name` in `src` is left to compile lazily.
fn is_lazy(src: &str, name: &str) -> bool {
    let program = parse(
        src,
        ParseOptions {
            lazy: true,
            ..ParseOptions::default()
        },
    )
    .unwrap();
    let tree = format!("{program:?}");
    let at = tree
        .find(&format!("Function {{ name: Some(\"{name}\")"))
        .unwrap_or_else(|| panic!("no function {name}"));
    // A lazy function has no parameters or body, and its own `lazy` field comes next.
    let rest = &tree[at..];
    rest.starts_with(&format!(
        "Function {{ name: Some(\"{name}\"), params: [], body: [], kind"
    )) && rest[rest.find("lazy: ").unwrap() + 6..].starts_with("Some")
}

#[test]
fn functions_called_at_once_compile_with_their_caller() {
    // Called at once: parenthesized, `!function`, a factory passed to one, `.call`.
    let umd = "(function wrapper(a, b) { b() })(this, function factory() { \
               var x = function later() {}; (function inner() {})(); })";
    assert!(!is_lazy(umd, "wrapper"));
    assert!(!is_lazy(umd, "factory"));
    assert!(is_lazy(umd, "later"));
    assert!(!is_lazy(umd, "inner"));
    let bang = "!function bang(t, e) { e() }(this, function made() {})";
    assert!(!is_lazy(bang, "bang"));
    assert!(!is_lazy(bang, "made"));
    assert!(!is_lazy("var Vue = function vue(e) {}({})", "vue"));
    assert!(!is_lazy("(function called() {}).call(this)", "called"));
    // Not called at once.
    assert!(is_lazy("var f = function kept() {}; f()", "kept"));
    assert!(is_lazy("g(function callback() {})", "callback"));
    assert!(is_lazy("(function held() {}); h()", "held"));
    assert!(is_lazy("function declared() {} (1)", "declared"));
}
