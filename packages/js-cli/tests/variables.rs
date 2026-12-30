//! `process.env` where names of variables have a case (see `windows.rs` for the other).
#![cfg(unix)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The processes of tests.

use std::process::{Command, Stdio};

/// `variables_cases.txt` holds a script and what Node 24 prints for it.
#[test]
fn variables_are_text() {
    let (code, expected) = include_str!("variables_cases.txt")
        .split_once("---\n")
        .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .args(["-e", code])
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let texts = [&output.stdout, &output.stderr].map(|text| String::from_utf8_lossy(text));
    assert_eq!(texts.concat(), expected);
}
