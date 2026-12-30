//! `stripTypeScriptTypes` of Node's `module`.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The processes of tests.

use std::process::{Command, Stdio};

/// `stripping_cases.txt` holds a script, `stripping_cases.out` what Node 24 prints for it.
#[test]
fn types_are_stripped_as_in_node() {
    let output = Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .args(["--as-node", "-e"])
        .arg(include_str!("stripping_cases.txt"))
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let texts = [&output.stdout, &output.stderr].map(|text| String::from_utf8_lossy(text));
    assert_eq!(texts.concat(), include_str!("stripping_cases.out"));
}
