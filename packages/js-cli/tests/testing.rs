//! `node:test`, `node:test/reporters` and `node --test`, compared with what Node 24 does:
//! `testing_cases.txt` holds files and the commands for them, `testing_cases.out` what Node
//! printed, and `testing_coverage_cases.*` the same for `--experimental-test-coverage`. The
//! ignored test runs the same with the `node` of `PATH`; with `BMUX_JS_RECORD=1` it writes the
//! files.
#![cfg(unix)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use bmux_test_tmp::FixtureDir;

const OWN: &str = env!("CARGO_BIN_EXE_bmux-js");
/// The names of files with cases, what is in them, and what Node printed.
const CASES: [(&str, &str, &str); 2] = [
    (
        "testing_cases",
        include_str!("testing_cases.txt"),
        include_str!("testing_cases.out"),
    ),
    (
        "testing_coverage_cases",
        include_str!("testing_coverage_cases.txt"),
        include_str!("testing_coverage_cases.out"),
    ),
];

/// The case whose files cannot be together where the case of names does not count, as on most
/// disks of macOS.
const NEEDS_CASE: &str = "names that differ only in case";

/// Files in a directory of their own.
struct Place {
    dir: FixtureDir,
    root: PathBuf,
}

impl Place {
    fn new(name: &str) -> Self {
        // Others may run the same test at the same time.
        let dir = FixtureDir::create(&format!("js-testing-{name}-{}", std::process::id())).unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        // Its own name for the program of this package.
        std::fs::create_dir_all(root.join("bin")).unwrap();
        symlink(OWN, root.join("bin/node")).unwrap();
        Self { dir, root }
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn command(&self, program: &Path, arguments: &str, dir: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .args(arguments.split(' ').filter(|word| !word.is_empty()))
            .current_dir(dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.dir.path())
            .env("NO_COLOR", "1")
            // (Tests print days.)
            .env("TZ", "UTC")
            .stdin(Stdio::null());
        command
    }

    fn own(&self) -> PathBuf {
        self.root.join("bin/node")
    }

    /// Whether files whose names differ only in case are two here.
    fn has_case(&self) -> bool {
        !self.root.join("BIN").exists()
    }
}

/// Runs all cases, each with files in a directory of its own.
fn all_cases(place: &Place, program: &Path, cases: &str) -> String {
    let mut all = String::new();
    for (at, case) in cases.split("### ").skip(1).enumerate() {
        let (title, rest) = case.split_once('\n').unwrap();
        if title == NEEDS_CASE && !place.has_case() {
            continue;
        }
        let mut parts = rest.split("\n=== ");
        let commands = parts.next().unwrap();
        for part in parts {
            let (name, text) = part.split_once('\n').unwrap_or((part, ""));
            place.write(&format!("{at}/{name}"), text);
        }
        let dir = place.root.join(at.to_string());
        writeln!(all, "### {title}").unwrap();
        for arguments in commands.lines() {
            let output = place.command(program, arguments, &dir).output().unwrap();
            let code = output.status.code().unwrap_or(-1);
            let [out, err] = [&output.stdout, &output.stderr]
                .map(|bytes| tidy(&String::from_utf8_lossy(bytes), &dir));
            writeln!(all, "$ {arguments}\n{out}[{code}]").unwrap();
            // What it prints for errors of its own is not the same.
            if code <= 1 && !err.contains("at ") {
                all.push_str(&err);
            }
        }
    }
    all
}

/// `text` without what differs from run to run, and of the calls in stacks the first one in a
/// file, without the name of its function.
fn tidy(text: &str, dir: &Path) -> String {
    let text = text.replace(dir.to_str().unwrap(), "DIR");
    let mut all = String::new();
    let mut was_call = false;
    for line in text.lines() {
        let bare = line.trim_start();
        let is_call = bare.starts_with("at ")
            || bare.contains(" (node:")
            || bare.starts_with("node:")
            || (bare.contains(" (DIR/") && bare.ends_with(')'))
            || (bare.starts_with("DIR/") && bare.ends_with(|c: char| c.is_ascii_digit()))
            || bare.starts_with("... ")
            || bare.starts_with("new Promise ")
            || bare.starts_with("async Promise");
        if is_call {
            let Some(start) = line.find("DIR/") else {
                continue;
            };
            if !was_call {
                let end = line[start..]
                    .find([')', ',', ' '])
                    .map_or(line.len(), |end| start + end);
                let margin = &line[..line.len() - bare.len()];
                writeln!(all, "{margin}at {}", &line[start..end]).unwrap();
            }
            was_call = true;
            continue;
        }
        was_call = false;
        // An error whose stack has no calls is in brackets; which have one is not the same.
        let is_end = bare == "] {" || bare.is_empty();
        if is_end {
            continue;
        }
        let mut line = line.replace("  [", "  ").replace("] {", "");
        // Errors of the program's own have their code after the name, those of Node's modules
        // only here not.
        if let Some((start, rest)) = line.split_once(" [ERR_")
            && let Some((_, rest)) = rest.split_once("]:")
        {
            line = format!("{start}:{rest}");
        }
        line = line.replace("[Error: ", "Error: ");
        for (before, after) in [
            ("(", "ms)"),
            ("duration_ms ", ""),
            ("duration_ms: ", ""),
            ("time=\"", "\""),
        ] {
            line = without_number(&line, before, after);
        }
        if let Some((start, rest)) = line.split_once("hostname=\"") {
            line = format!("{start}hostname=\"{}", &rest[rest.find('"').unwrap()..]);
        }
        writeln!(all, "{line}").unwrap();
    }
    all
}

/// `N` for the numbers between `before` and `after`.
fn without_number(line: &str, before: &str, after: &str) -> String {
    let mut parts = line.split(before);
    let mut all = parts.next().unwrap().to_string();
    for part in parts {
        let end = part
            .find(|c: char| !c.is_ascii_digit() && !".e-".contains(c))
            .unwrap_or(part.len());
        all.push_str(before);
        if end > 0 && part[end..].starts_with(after) {
            all.push('N');
            all.push_str(&part[end..]);
        } else {
            all.push_str(part);
        }
    }
    all
}

#[test]
fn tests_run_as_with_node() {
    let (name, cases, recorded) = CASES[0];
    compare(name, cases, recorded);
}

#[test]
fn coverage_is_told_as_with_node() {
    let (name, cases, recorded) = CASES[1];
    compare(name, cases, recorded);
}

fn compare(name: &str, cases: &str, recorded: &str) {
    assert!(!recorded.is_empty(), "nothing is recorded of Node");
    let place = Place::new(name);
    let found = all_cases(&place, &place.own(), cases);
    let split = |text: &str| -> Vec<String> { text.split("### ").map(str::to_string).collect() };
    let (found, mut expected) = (split(&found), split(recorded));
    if !place.has_case() {
        let count = expected.len();
        expected.retain(|case| !case.starts_with(NEEDS_CASE));
        if expected.len() < count {
            eprintln!("skipped {NEEDS_CASE:?}: this disk takes them for one name");
        }
    }
    assert_eq!(found.len(), expected.len());
    let mut failed = String::new();
    for (found, expected) in found.iter().zip(&expected) {
        if found != expected {
            writeln!(failed, "expected:\n{expected}\nfound:\n{found}").unwrap();
        }
    }
    assert!(failed.is_empty(), "{failed}");
}

#[test]
#[ignore = "needs Node in the version of the recording"]
fn node_does_what_is_recorded() {
    for (name, cases, recorded) in CASES {
        let place = Place::new(&format!("node-{name}"));
        let found = all_cases(&place, Path::new("node"), cases);
        if std::env::var_os("BMUX_JS_RECORD").is_some() {
            let file = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join(name);
            std::fs::write(file.with_extension("out"), &found).unwrap();
        } else {
            assert_eq!(found, recorded);
        }
    }
}

#[test]
fn an_interrupt_tells_what_ran() {
    const WAITS: &str = "const { test } = require('node:test');
        test('quick', () => {});
        test('slow', () => { console.log('waits'); return new Promise(() => {}); });";
    for (isolation, running) in [
        ("process", "slow.test.js (slow.test.js:1:1)"),
        ("none", "slow (slow.test.js:3:9)"),
    ] {
        let place = Place::new(&format!("interrupt-{isolation}"));
        place.write("slow.test.js", WAITS);
        let arguments = format!("--test --test-isolation={isolation} slow.test.js");
        let mut child = place
            .command(&place.own(), &arguments, &place.root)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains("waits") {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "it ended early");
        }
        let pid = child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-INT", &pid])
                .status()
                .unwrap()
                .success()
        );
        let mut rest = String::new();
        out.read_to_string(&mut rest).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(1), "{rest}");
        let told = format!("Interrupted while running:\n\n\u{26a0} {running}\n");
        assert!(rest.contains(&told), "{isolation}: {rest}");
    }
}

#[test]
fn what_cannot_be_done_is_said() {
    let place = Place::new("cannot");
    place.write("a.js", "require('node:test').test('a', () => {});");
    for (arguments, code, text) in [
        (
            "--test --test-rerun-failures=x a.js",
            9,
            "--test-rerun-failures",
        ),
        (
            "--test --experimental-test-coverage --test-coverage-lines=101 a.js",
            1,
            "--test-coverage-lines",
        ),
        ("--test --test-isolation=x a.js", 9, "--test-isolation"),
        ("--test -e 1", 9, "either --test or --eval"),
    ] {
        let output = place
            .command(&place.own(), arguments, &place.root)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{arguments}: {err}");
        assert!(err.contains(text), "{arguments}: {err}");
    }
}

/// Node ends with 0 there, unless it runs with `--test`.
#[test]
fn a_failure_after_all_tests_is_one_of_the_run() {
    let place = Place::new("after");
    place.write(
        "a.js",
        "const { after, test } = require('node:test');
        after(() => { throw new Error('left over'); });
        test('fine', () => {});",
    );
    let output = place
        .command(&place.own(), "a.js", &place.root)
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("fail 0") && out.contains("Error: left over"),
        "{out}"
    );
}

/// Others may write to the same output, in the middle of what a file tells of its tests.
#[test]
fn rubbish_among_what_files_tell_ends_no_run() {
    let place = Place::new("rubbish");
    place.write(
        "prints.js",
        r"const { test } = require('node:test');
        test('prints', () => {
            process.stdout.write('\x1b_bmux-test:rubbish\x1b\\');
            process.stdout.write('\x1b_bmux-test:12:[');
        });
        test('goes on', () => {});",
    );
    place.write(
        "leaves.js",
        r"const { test } = require('node:test');
        process.removeAllListeners('exit');
        test('leaves', () => {
            process.removeAllListeners('exit');
            process.exit(0);
        });",
    );
    place.write("other.js", "require('node:test').test('other', () => {});");
    let output = place
        .command(
            &place.own(),
            "--test --test-reporter=tap prints.js other.js leaves.js",
            &place.root,
        )
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&output.stdout);
    // The files are told of in the order of their names.
    assert_eq!(output.status.code(), Some(1), "{out}");
    for text in [
        "not ok 1 - leaves.js",
        "a result may be missing",
        "ok 2 - other",
        "ok 3 - prints",
        "ok 4 - goes on",
        "bmux-test:rubbish",
        "# tests 4",
        "# fail 1",
    ] {
        assert!(out.contains(text), "{text}: {out}");
    }
}
