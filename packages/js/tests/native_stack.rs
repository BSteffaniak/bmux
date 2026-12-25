//! Input that nests far deeper than the native stack throws instead of overflowing it, which
//! would abort the process (`bmux_js::stack`).

use bmux_js::{Runtime, RuntimeOptions};

/// The stack of the thread the scripts run on, which the engine is told about.
const STACK: usize = 16 * 1024 * 1024;

/// `[name, code]`: code building source (or a pattern, or a value) nested `n` deep and using
/// it, for every form the parser or the compiler recurses on.
const NESTED: &[(&str, &str)] = &[
    (
        "parentheses",
        "Function('return ' + R('(', n) + 1 + R(')', n))()",
    ),
    ("unary", "Function('return ' + R('!', n) + 1)()"),
    (
        "new",
        "try { Function(R('new ', n) + 'Object')() } catch (e) { if (e.name !== 'TypeError') throw e }",
    ),
    (
        "ternary",
        "Function('a', 'return ' + R('a ? 1 : ', n) + 1)()",
    ),
    ("assignment", "Function('a', R('a = ', n) + 1)()"),
    ("exponent", "Function('return ' + R('1 ** ', n) + 1)()"),
    ("arrow", "Function('return ' + R('a => ', n) + 1)()"),
    ("block", "Function(R('{', n) + R('}', n))()"),
    ("else if", "Function('a', R('if (a) {} else ', n) + ';')()"),
    ("array", "Function('return ' + R('[', n) + R(']', n))()"),
    (
        "object",
        "Function('return ' + R('{ a: ', n) + 1 + R('}', n))()",
    ),
    (
        "spread",
        "Function('return ' + R('[...', n) + '[]' + R(']', n))()",
    ),
    (
        "binding pattern",
        "try { Function('var ' + R('[', n) + 'a' + R(']', n) + ' = []')() } catch (e) { if (e.name !== 'TypeError') throw e }",
    ),
    (
        "assignment pattern",
        "try { Function('var a;' + R('[', n) + 'a' + R(']', n) + ' = []')() } catch (e) { if (e.name !== 'TypeError') throw e }",
    ),
    (
        "template",
        "Function('return ' + R('`${', n) + 1 + R('}`', n))()",
    ),
    (
        "class",
        "try { Function('return ' + R('class extends ', n) + 'Object' + R('{}', n))() } catch (e) { if (e.name !== 'TypeError') throw e }",
    ),
    (
        "await",
        "Function('return async () => ' + R('await ', n) + 1)()()",
    ),
    (
        "label",
        "{ let s = ''; for (let i = 0; i < n; i++) s += 'l' + i + ':'; Function(s + ';')() }",
    ),
    (
        "function",
        "Function(R('return function () {', n) + R('}', n))()",
    ),
    // Parsed in a loop into a tree as deep as the chain.
    (
        "member chain",
        "try { Function('a', 'return a' + R('.b', n))(1) } catch (e) { if (e.name !== 'TypeError') throw e }",
    ),
    (
        "call chain",
        "try { Function('a', 'return a' + R('()', n))(1) } catch (e) { if (e.name !== 'TypeError') throw e }",
    ),
    ("sum", "Function('a', 'return a' + R(' + a', n))(1)"),
    ("logical", "Function('a', 'return a' + R(' && a', n))(1)"),
    (
        "condition",
        "Function('a', 'if (a' + R(' && a', n) + ') return 1')(1)",
    ),
    ("eval", "(0, eval)(R('(', n) + 1 + R(')', n))"),
    ("direct eval", "eval(R('(', n) + 1 + R(')', n))"),
    // Not source: a chain of objects the engine sees through.
    (
        "proxied call",
        "{ let p = () => 1; for (let i = 0; i < n; i++) p = new Proxy(p, {}); p() }",
    ),
    (
        "proxied construct",
        "{ let p = function () {}; for (let i = 0; i < n; i++) p = new Proxy(p, {}); new p() }",
    ),
    (
        "proxied keys",
        "{ let p = {}; for (let i = 0; i < n; i++) p = new Proxy(p, {}); Object.keys(p) }",
    ),
    (
        "proxied prototype",
        "{ let p = {}; for (let i = 0; i < n; i++) p = new Proxy(p, {}); Object.getPrototypeOf(p) }",
    ),
    (
        "bound call",
        "{ let f = () => 1; for (let i = 0; i < n; i++) f = f.bind(null, 1); f() }",
    ),
    // Script the interpreter itself calls, with no built-in between two levels.
    (
        "to string",
        "{ let d = 0; const o = { toString: () => ++d < n ? `${o}` : '' }; `${o}` }",
    ),
    (
        "to number",
        "{ let d = 0; const o = { valueOf: () => ++d < n ? o * 1 : 1 }; o * 1 }",
    ),
    (
        "iterator",
        "{ let d = 0; const o = { [Symbol.iterator]() { if (++d < n) [...o]; return [].values() } }; [...o] }",
    ),
    (
        "instanceof",
        "{ let d = 0; const o = { [Symbol.hasInstance]: () => ++d < n && 1 instanceof o }; 1 instanceof o }",
    ),
    (
        "field",
        "{ let d = 0; const f = () => ++d < n && new (class { x = f(); })(); f() }",
    ),
];

/// Patterns nested `n` deep: the regular expression engine has a bound of its own.
const PATTERNS: &[(&str, &str)] = &[
    (
        "groups",
        "new RegExp(R('(?:', n) + 'a' + R(')', n)).test('a')",
    ),
    (
        "captures",
        "new RegExp(R('(', n) + 'a' + R(')*', n)).test('a')",
    ),
    (
        "lookahead",
        "new RegExp(R('(?=', n) + 'a' + R(')', n)).test('a')",
    ),
    (
        "classes",
        "new RegExp(R('[', n) + 'a' + R(']', n), 'v').test('a')",
    ),
];

/// The error each case ends in (`ok` without one), at nesting `n`.
fn outcomes(
    cases: &'static [(&'static str, &'static str)],
    n: usize,
) -> Vec<(&'static str, String)> {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            bmux_js::stack::set_thread_stack(STACK);
            let mut rt = Runtime::new(RuntimeOptions::default());
            rt.eval_script("var R = (s, n) => s.repeat(n);", "setup.js")
                .expect("setup");
            cases
                .iter()
                .map(|(name, code)| {
                    let source = format!(
                        "(() => {{ const n = {n}; try {{ {code}; return 'ok'; }}\
                         catch (e) {{ return e.name; }} }})()"
                    );
                    let value = rt.eval_script(&source, "case.js").expect(name);
                    (*name, rt.display_value(&value))
                })
                .collect()
        })
        .expect("thread")
        .join()
        .expect("the script thread")
}

fn unexpected(
    outcomes: Vec<(&'static str, String)>,
    allowed: &[&str],
) -> Vec<(&'static str, String)> {
    outcomes
        .into_iter()
        .filter(|(_, outcome)| !allowed.contains(&outcome.as_str()))
        .collect()
}

#[test]
fn ordinary_nesting_works() {
    assert_eq!(unexpected(outcomes(NESTED, 60), &["ok"]), []);
    assert_eq!(unexpected(outcomes(PATTERNS, 200), &["ok"]), []);
}

#[test]
fn nesting_past_the_stack_throws_a_range_error() {
    // Some forms are read without recursion and just work.
    assert_eq!(
        unexpected(outcomes(NESTED, 100_000), &["RangeError", "ok"]),
        []
    );
    let failed = outcomes(NESTED, 100_000);
    assert!(
        failed
            .iter()
            .any(|(name, o)| *name == "parentheses" && o == "RangeError")
    );
}

#[test]
fn patterns_nested_past_the_bound_are_syntax_errors() {
    assert_eq!(unexpected(outcomes(PATTERNS, 1000), &["ok"]), []);
    assert_eq!(
        unexpected(outcomes(PATTERNS, 100_000), &["SyntaxError"]),
        []
    );
    // Parentheses and brackets that do not nest do not count.
    assert_eq!(
        outcomes(
            &[("flat", "new RegExp(R('[(]\\\\((a)', n)).test('')")],
            3000
        ),
        [("flat", "ok".to_string())]
    );
}

/// The reserve under the limit holds what runs without a check of its own: here the deepest
/// pattern allowed, met at every depth up to where the parser gives up.
#[test]
fn a_nested_pattern_fits_where_the_stack_runs_low() {
    let outcome = outcomes(
        &[(
            "pattern at depth",
            "const pattern = '/' + R('(?:', 999) + 'a' + R(')', 999) + '/';
             let depth = 0;
             try { for (;; depth += 50) eval(R('(', depth) + pattern + R(')', depth)); }
             catch (e) { if (e.name !== 'RangeError' || depth < 100) throw e; }",
        )],
        1,
    );
    assert_eq!(outcome, [("pattern at depth", "ok".to_string())]);
}

/// Callbacks of built-ins nest as deep as the stack allows, and no deeper.
#[test]
fn callbacks_of_built_ins_nest_to_the_end_of_the_stack() {
    const CALLBACKS: &[(&str, &str)] = &[
        (
            "map",
            "{ let d = 0; const f = () => ++d < n ? [1].map(f) : 1; f() }",
        ),
        (
            "sort",
            "{ let d = 0; const f = () => ++d < n ? ([2, 1].sort(f), 1) : 1; f() }",
        ),
        (
            "replace",
            "{ let d = 0; const f = () => ++d < n ? 'a'.replace('a', f) : ''; f() }",
        ),
        (
            "toJSON",
            "{ let d = 0; const o = { toJSON: () => ++d < n ? (JSON.stringify(o), 1) : 1 }; JSON.stringify(o) }",
        ),
        (
            "construct",
            "{ let d = 0; class C { constructor() { if (++d < n) Reflect.construct(C, []) } } new C() }",
        ),
        (
            "apply",
            "{ let d = 0; const f = () => ++d < n ? Reflect.apply(f, null, []) : 1; f() }",
        ),
    ];
    // (An unoptimized level takes over 100 KB.)
    let deep = if cfg!(debug_assertions) { 60 } else { 1000 };
    assert_eq!(unexpected(outcomes(CALLBACKS, deep), &["ok"]), []);
    assert_eq!(
        unexpected(outcomes(CALLBACKS, 1_000_000), &["RangeError"]),
        []
    );
}
