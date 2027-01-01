//! Source maps: `module.SourceMap`, `module.findSourceMap`, and stacks that show where code comes
//! from with `--enable-source-maps` or `process.setSourceMapsEnabled`. The programs are in
//! `source_maps`, with what Node 24 prints for them. (For the coverage see `testing.rs`.)
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The processes of tests.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const OPTION: &str = "--enable-source-maps";

fn directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("source_maps")
}

fn run(args: &[&str], node_options: &str) -> String {
    run_own(&[&["--as-node"], args].concat(), node_options)
}

fn run_own(args: &[&str], node_options: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .args(args)
        .current_dir(directory())
        .stdin(Stdio::null())
        .env("NODE_OPTIONS", node_options)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    [output.stdout, output.stderr]
        .map(|text| String::from_utf8(text).unwrap())
        .concat()
}

#[track_caller]
fn check(file: &str, expected: &str) {
    let (output, expected) = (run(&[file], ""), expected.replace("\r\n", "\n"));
    for (at, (line, expected)) in output.lines().zip(expected.lines()).enumerate() {
        assert_eq!(line, expected, "line {}", at + 1);
    }
    assert_eq!(output.lines().count(), expected.lines().count(), "{output}");
}

#[test]
fn stacks_show_the_source_as_in_node() {
    check("stacks.js", include_str!("source_maps/stacks.out"));
}

#[test]
fn the_class_is_as_in_node() {
    check("class.js", include_str!("source_maps/class.out"));
}

#[test]
fn the_option_is_for_all_threads_and_programs() {
    let without = "false\nthread false\nprogram false\n";
    let with = "true\nthread true\nprogram true\n";
    assert_eq!(run(&["threads.js"], ""), without);
    assert_eq!(run(&[OPTION, "threads.js"], ""), with);
    assert_eq!(run(&["threads.js"], OPTION), with);
    assert_eq!(run_own(&["threads.js"], ""), without);
    assert_eq!(run_own(&[OPTION, "threads.js"], ""), with);
}

/// Of modules, too, whose map is in another file.
#[test]
fn an_uncaught_error_is_told_with_its_source() {
    let source = directory().join("src").join("u.ts");
    let places = ["5:7", "9:13"].map(|at| format!("{}:{at}", source.display()));
    let told = run(&[OPTION, "uncaught.mjs"], "");
    assert!(places.iter().all(|place| told.contains(place)), "{told}");
    let told = run(&["uncaught.mjs"], "");
    assert!(told.contains("uncaught.mjs:1:29"), "{told}");
    assert!(!told.contains("u.ts"), "{told}");
}

/// `util.getCallSites` tells of the source without being asked. (For the rest see the corpus of
/// `bmux_js_host`.)
#[test]
fn running_calls_are_told_with_their_source() {
    let file = "../../../js-host/tests/corpus/node-calls-in-sources.js";
    let output = run(&[OPTION, file], "");
    let keys = "functionName,scriptName,lineNumber,column,columnNumber";
    let expected = format!("before {keys}  src.ts 6 19 19\nbefore {keys}  src.ts 3 10 10\n");
    assert!(output.starts_with(&expected), "{output}");
}
