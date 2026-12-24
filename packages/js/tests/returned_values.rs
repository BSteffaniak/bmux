//! What scripts return to native code stays alive while that code runs more script.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]

use bmux_js::{Runtime, RuntimeOptions, Value};

/// `text(tag)` returns a string that only the returning function's register holds, after
/// collections; `T` is what it returns for tag `t`. Each script gives a string to compare.
const HELPERS: &str = "
const garbage = () => { let keep = []; for (let i = 0; i < 6e4; i++) { keep.push('g' + i + '-' + i); if (keep.length > 50) keep = [] } };
const text = tag => { const s = (tag + '-').repeat(40) + tag.length; garbage(); return s };
const T = 't-'.repeat(40) + 1;
const o = { toString: () => text('t'), toLocaleString: () => text('t'), toJSON: () => text('t') };
";

const CASES: &[(&str, &str)] = &[
    ("o + o", "T + T"),
    ("`${o}${o}`", "T + T"),
    (
        "(() => { const m = new Map([[0, text('t')]]); const a = { toString: Map.prototype.get.bind(m, 0) }; return a + { toString: () => { m.clear(); garbage(); return 'u'.repeat(300) } } })()",
        "T + 'u'.repeat(300)",
    ),
    ("''.concat(o, o, o)", "T + T + T"),
    ("[o, o, o].join(o)", "[T, T, T].join(T)"),
    ("[o, o, o].toLocaleString()", "[T, T, T].join(',')"),
    ("JSON.stringify([o, o, o])", "JSON.stringify([T, T, T])"),
    ("[1, 2, 3].map(() => text('t')).join()", "[T, T, T].join()"),
    (
        "Array.from([1, 2, 3], () => text('t')).join()",
        "[T, T, T].join()",
    ),
    ("'abc'.replace(/./g, () => text('t'))", "T + T + T"),
    ("'abc'.replaceAll('b', () => text('t'))", "'a' + T + 'c'"),
    ("String.raw({ raw: [o, o, o] }, o, o)", "[T, T, T].join(T)"),
    (
        "Object.keys(Object.fromEntries([[o, 1], [{ toString: () => text('u') }, 2]]))[0]",
        "T",
    ),
    ("o < { toString: () => { garbage(); return 'u' } }", "true"),
    (
        "[1, 2, 3].reduce((a, b) => { const s = a.slice(0, 9) + b + 'reduced'.repeat(9); garbage(); return s }, 'start of it')",
        "[1, 2, 3].reduce((a, b) => a.slice(0, 9) + b + 'reduced'.repeat(9), 'start of it')",
    ),
];

#[test]
fn strings_scripts_return_stay_alive() {
    let mut failed = Vec::new();
    for (script, wanted) in CASES {
        let mut rt = Runtime::new(RuntimeOptions::default());
        rt.eval_script(HELPERS, "helpers.js").expect("helpers");
        let same = rt.eval_script(
            &format!("const got = {script}; const wanted = {wanted}; garbage(); got === wanted"),
            "case.js",
        );
        if !matches!(same, Ok(Value::Bool(true))) {
            failed.push(*script);
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}
