//! `NODE_V8_COVERAGE`: which files come, and what they say.
//!
//! `coverage_cases.txt` holds a program that starts others with it, and what Node 24 prints. In
//! one place that is not so: Node counts a line that it adds to TypeScript, so that a file seems
//! longer than it is (245 instead of 128).
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use bmux_test_tmp::FixtureDir;

/// A directory that is gone after the test.
struct Directory(FixtureDir);

impl Directory {
    fn new(name: &str) -> Self {
        let name = format!("bmux-js-{name}-{}", std::process::id());
        Self(FixtureDir::create(&name).unwrap())
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = self.0.remove();
    }
}

fn run(directory: &Path, options: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .args(options)
        .current_dir(directory)
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .env("NODE_V8_COVERAGE", "cov")
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
#[cfg(unix)]
fn files_are_those_of_node() {
    let (code, expected) = include_str!("coverage_cases.txt")
        .split_once("\n---\n")
        .unwrap();
    let own = Directory::new("coverage");
    std::fs::write(own.path().join("cases.js"), code).unwrap();
    let programs = own.path().join("programs");
    std::fs::create_dir(&programs).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bmux-js"))
        .arg(own.path().join("cases.js"))
        .arg(programs)
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert_eq!(text(&output.stderr), "");
    assert_eq!(text(&output.stdout), expected);
}

/// Also when several are written in a millisecond.
#[test]
fn no_file_replaces_another() {
    let own = Directory::new("coverage-often");
    let code = "const v8 = require('v8'); for (let i = 0; i < 20; i++) v8.takeCoverage();";
    std::fs::write(own.path().join("a.js"), code).unwrap();
    let output = run(own.path(), &["a.js"]);
    assert_eq!(text(&output.stderr), "");
    let files = std::fs::read_dir(own.path().join("cov")).unwrap();
    let names: Vec<_> = files.map(|file| file.unwrap().file_name()).collect();
    assert_eq!(names.len(), 21, "{names:?}");
    let is_whole = |name: &str| Path::new(name).extension().is_some_and(|end| end == "json");
    assert!(names.iter().all(|name| is_whole(&name.to_string_lossy())));
}

/// A run that may not write there says so before the script begins.
#[test]
fn a_restricted_run_needs_the_directory() {
    let own = Directory::new("coverage-access");
    std::fs::write(own.path().join("a.js"), "console.log(1);").unwrap();
    let output = run(own.path(), &["--permission", "--allow-fs-read=*", "a.js"]);
    let error = text(&output.stderr);
    assert_eq!(
        (output.status.code(), text(&output.stdout).as_str()),
        (Some(1), "")
    );
    assert!(
        error.starts_with("NODE_V8_COVERAGE: the coverage cannot be written."),
        "{error}"
    );
    assert_eq!(error.matches("cannot").count(), 1, "{error}");
    assert!(!own.path().join("cov").exists());
    let options = [
        "--permission",
        "--allow-fs-read=*",
        "--allow-fs-write=cov",
        "a.js",
    ];
    let output = run(own.path(), &options);
    assert_eq!(
        (text(&output.stderr).as_str(), text(&output.stdout).as_str()),
        ("", "1\n")
    );
    assert_eq!(
        std::fs::read_dir(own.path().join("cov")).unwrap().count(),
        1
    );
}
