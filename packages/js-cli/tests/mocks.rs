//! `mock.module` of `node:test`. The programs are in `mocks`, with what Node 24 prints for them.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The processes of tests.

use std::path::Path;
use std::process::{Command, Stdio};

const OPTION: &str = "--experimental-test-module-mocks";

fn run(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .arg("--as-node")
        .args(args)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mocks"))
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    [output.stdout, output.stderr]
        .map(|text| String::from_utf8(text).unwrap())
        .concat()
}

#[test]
fn mocks_are_as_in_node() {
    let expected = include_str!("mocks/cases.out").replace("\r\n", "\n");
    let output = run(&[OPTION, "cases.mjs"]);
    for (at, (line, expected)) in output.lines().zip(expected.lines()).enumerate() {
        assert_eq!(line, expected, "line {}", at + 1);
    }
    assert_eq!(output.lines().count(), expected.lines().count(), "{output}");
}

/// Node 24 mocks neither with such names.
#[test]
fn names_of_modules_and_exports_may_be_any() {
    let code = r#"
        import { mock } from "node:test";
        mock.module("./m.mjs?x", { exports: { "a-b": 7 } });
        console.log((await import("./m.mjs?x"))["a-b"], (await import("./m.mjs")).a);
    "#;
    let output = run(&[OPTION, "--input-type=module", "--eval", code]);
    assert_eq!(output, "7 1\n");
}

/// The mocks of a test go with it, those of a file do not reach another, and they work with hooks.
#[test]
fn mocks_end_with_their_test() {
    let code = r#"
        const { test, mock } = require("node:test");
        const { registerHooks } = require("module");
        const names = [];
        test("mocked", (t) => {
            t.mock.module("./c.cjs", { exports: { a: 2 } });
            const hooks = registerHooks({ resolve(name, context, next) { names.push(name); return next(name, context); } });
            console.log(require("./c.cjs").a, names.join());
            hooks.deregister();
            console.log(require("./c.cjs").a, Object.keys(require.cache).length);
        });
        test("not mocked", () => { console.log(require("./c.cjs").a); });
    "#;
    let output = run(&[OPTION, "--test-reporter=dot", "--eval", code]);
    let lines: Vec<_> = output.lines().take(3).collect();
    assert_eq!(lines.concat().replace('.', ""), "2 /ccjs2 01", "{output}");
    let output = run(&["--print", "typeof require('node:test').mock.module"]);
    assert_eq!(output, "undefined\n");
}
