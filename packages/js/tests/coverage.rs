//! Which parts of a program ran ([`Runtime::count_coverage`]).
//!
//! `coverage_cases.txt` holds programs and what `NODE_V8_COVERAGE` wrote for them with Node 24:
//! `### name`, the program, `---`, and for each function its name and its ranges.

use bmux_js::coverage::ScriptCoverage;
use bmux_js::{Runtime, RuntimeOptions, Value};
use std::fmt::Write as _;

/// What programs have in Node besides the language, as far as the cases use it.
const GLOBALS: &str = "var module = { exports: {} }, exports = module.exports,
    setImmediate = (f) => Promise.resolve().then(f);";

fn counting() -> Runtime {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.count_coverage(|name| name.starts_with("case"));
    rt
}

/// The functions of a script, as the cases have them.
fn told(script: &ScriptCoverage) -> String {
    let mut told = String::new();
    for function in &script.functions {
        let name = match function.name.as_str() {
            "" => "-",
            name => name,
        };
        let ranges: Vec<String> = function
            .ranges
            .iter()
            .map(|range| format!("{} {}-{}", range.count, range.start, range.end))
            .collect();
        let _ = writeln!(told, "{name}: {}", ranges.join(", "));
    }
    told
}

fn told_of(rt: &Runtime, name: &str) -> String {
    let scripts = rt.coverage();
    let script = scripts.iter().find(|script| &*script.name == name);
    script.map_or_else(|| "nothing".to_string(), told)
}

#[test]
fn ranges_are_those_of_node() {
    let cases = include_str!("coverage_cases.txt").replace("\r\n", "\n");
    let mut failed = Vec::new();
    let mut count = 0;
    for case in cases.split("### ").skip(1) {
        let (name, rest) = case.split_once('\n').expect("a name");
        let (program, expected) = rest.split_once("---\n").expect("a result");
        // (Those that never ran, except some that V8 compiles for other reasons.)
        let expected = expected.replace(" (whole)", "");
        let mut rt = counting();
        // (As Node has them: each file is the body of a function.)
        let ran = rt
            .eval_script(GLOBALS, "globals.js")
            .and_then(|_| rt.compile_function(program, &[], "case.js"))
            .and_then(|f| rt.call_function(&f, &Value::Undefined, &[]));
        // Some end with an error, and are counted up to there.
        drop(ran);
        let _ = rt.run_jobs();
        let got = told_of(&rt, "case.js");
        count += 1;
        if got != expected {
            failed.push(format!("{name}\n{program}ours:\n{got}node:\n{expected}"));
        }
    }
    assert!(count > 90, "{count} cases");
    assert!(
        failed.is_empty(),
        "{} of {count} differ:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

#[test]
fn scripts_and_modules_are_counted_in_utf16() {
    let program = "var a = 'é𝄞'; function f(x) { if (x) { return 1; } return 2; } f(0);";
    let mut rt = counting();
    rt.eval_script(program, "case.js").expect("it runs");
    rt.eval_module(program, "case.mjs").expect("it runs");
    let units = program.encode_utf16().count();
    let expected = format!("-: 1 0-{units}\nf: 1 15-63, 0 38-51\n");
    assert_eq!(told_of(&rt, "case.js"), expected);
    assert_eq!(told_of(&rt, "case.mjs"), expected);
}

/// As Node tells it, too.
#[test]
fn a_function_may_be_all_of_a_script() {
    let mut rt = counting();
    rt.eval_script("function a() { return 1; }", "case.js")
        .expect("it runs");
    assert_eq!(told_of(&rt, "case.js"), "-: 1 0-26\na: 0 0-26\n");
    // (So files of CommonJS are compiled.)
    let program = "function b() { return 1; }";
    let script = rt.compile_function(program, &[], "case.cjs");
    rt.call_function(&script.expect("it compiles"), &Value::Undefined, &[])
        .expect("it runs");
    assert_eq!(told_of(&rt, "case.cjs"), "-: 1 0-26\nb: 0 0-26\n");
}

#[test]
fn a_script_that_comes_again_counts_on() {
    let mut rt = counting();
    for _ in 0..3 {
        rt.eval_script("(function f() { return 1; })();", "case.js")
            .expect("it runs");
    }
    assert_eq!(rt.coverage().len(), 1);
    assert_eq!(told_of(&rt, "case.js"), "-: 3 0-31\nf: 3 1-27\n");
    rt.reset_coverage();
    assert_eq!(told_of(&rt, "case.js"), "");
    rt.eval_script("(function f() { return 1; })();", "case.js")
        .expect("it runs");
    assert_eq!(told_of(&rt, "case.js"), "-: 1 0-31\nf: 1 1-27\n");
}

#[test]
fn only_what_is_wanted_is_counted() {
    let mut rt = counting();
    rt.eval_script("var g = () => 1; g();", "other.js")
        .expect("it runs");
    let program = "for (let i = 0; i < 50; i++) { eval('(() => ' + i + ')()'); new Function('return ' + i)(); }";
    rt.eval_script(program, "case.js").expect("it runs");
    let scripts = rt.coverage();
    assert_eq!(scripts.len(), 1);
    assert_eq!(scripts[0].functions.len(), 1);
}

#[test]
fn the_counters_count_against_the_heap() {
    let mut rt = Runtime::new(RuntimeOptions {
        max_heap_bytes: Some(24 << 20),
        ..RuntimeOptions::default()
    });
    rt.count_coverage(|_| true);
    let failed = (0..200).any(|n| {
        let program = format!("var a{n} = 1;\n{}", "if (a0) { a0; }\n".repeat(20_000));
        rt.eval_script(&program, &format!("{n}.js")).is_err()
    });
    assert!(failed, "nothing stopped it");
}
