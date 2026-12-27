//! Runs the scripts of `corpus/` and compares what they print with what Node printed (the
//! `.out` file next to each), and those of `golden/`, whose output is this host's own.
#![allow(clippy::disallowed_methods)] // The files of tests.

mod support;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn directory(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(name)
}

/// Runs `file` and compares its standard output with `FILE.out`.
fn check(file: &Path) -> Result<(), String> {
    let run = support::run(file, &["one", "two three"]);
    let mut recorded = file.as_os_str().to_owned();
    recorded.push(".out");
    let expected = support::recording(recorded.as_ref()).unwrap_or_default();
    // Paths and what goes to standard error are not in the recording.
    let output = support::relative(&run.out, &directory("").to_string_lossy());
    if output == expected {
        return Ok(());
    }
    Err(format!(
        "{} differs from its recording:\n{}stderr: {}",
        file.display(),
        differences(&output, &expected),
        run.err,
    ))
}

/// Where two texts differ, up to a number of places: other systems are seldom at hand, so one run
/// there has to tell all it can.
fn differences(printed: &str, recorded: &str) -> String {
    const PLACES: usize = 20;
    /// Lines that one text can have more than the other.
    const MORE: usize = 40;
    let printed: Vec<_> = printed.lines().collect();
    let recorded: Vec<_> = recorded.lines().collect();
    let (mut at, mut from) = (0, 0);
    let mut out = String::new();
    for _ in 0..PLACES {
        let rest = printed[at..].iter().zip(&recorded[from..]);
        let same = rest.take_while(|(a, b)| a == b).count();
        (at, from) = (at + same, from + same);
        if at == printed.len() && from == recorded.len() {
            return out;
        }
        // On to where both go on alike, with as little between as there can be.
        let alike = |&(a, b): &(usize, usize)| match (printed.get(at + a), recorded.get(from + b)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        let (a, b) = (1..=2 * MORE)
            .flat_map(|both| (0..=both).map(move |a| (a, both - a)))
            .find(alike)
            .unwrap_or((printed.len() - at, recorded.len() - from));
        let _ = writeln!(out, "  line {} of the recording:", from + 1);
        for (what, lines) in [
            ("printed ", &printed[at..at + a]),
            ("recorded", &recorded[from..from + b]),
        ] {
            for line in lines.iter().take(MORE) {
                let _ = writeln!(out, "    {what} {line:?}");
            }
        }
        (at, from) = (at + a, from + b);
    }
    out.push_str("  and maybe more\n");
    out
}

#[test]
fn differences_are_all_told() {
    let told = differences("a\nB\nc\nnew\nd\ne\n", "a\nb\nc\nd\nold\ne\nend\n");
    let expected = [
        "  line 2 of the recording:",
        "    printed  \"B\"",
        "    recorded \"b\"",
        "  line 4 of the recording:",
        "    printed  \"new\"",
        "  line 5 of the recording:",
        "    recorded \"old\"",
        "  line 7 of the recording:",
        "    recorded \"end\"",
        "",
    ];
    assert_eq!(told, expected.join("\n"));
}

/// Whether `script` prints what differs between systems, and this is not one like the recorded.
fn is_of_other_systems(script: &Path) -> bool {
    // Links, rights, users, null devices and what comes with them, and the colors of terminals.
    let of_unix = [
        "node-fs.js",
        "node-fs-later.js",
        "node-fs-streams.js",
        "node-fs-trees.js",
        "node-os.js",
        "node-process.js",
        "node-tty-colors.js",
    ];
    // The numbers and names of errors and signals, what is told of changes, and file names whose
    // case counts.
    let of_linux = [
        "node-fs-linux.js",
        "node-fs-watch.js",
        "node-util-system.js",
    ];
    let is_one = |names: &[&str]| names.iter().any(|name| script.ends_with(name));
    !cfg!(unix) && is_one(&of_unix) || !cfg!(target_os = "linux") && is_one(&of_linux)
}

fn check_directory(directory: &Path) {
    let mut scripts: Vec<PathBuf> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|e| e == "js" || e == "mjs" || e == "ts")
        })
        .filter(|path| !is_of_other_systems(path))
        .collect();
    scripts.sort();
    assert!(!scripts.is_empty());
    let failures: Vec<String> = scripts.iter().filter_map(|s| check(s).err()).collect();
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn scripts_print_what_node_prints() {
    check_directory(&directory("corpus"));
}

#[test]
fn modules_print_what_node_prints() {
    for script in [
        "commonjs/main.js",
        "commonjs/typed.cts",
        "modules/main.mjs",
        "modules/plain/script.js",
        "packages/main.mjs",
        "typescript-modules/disposed.mts",
        "typescript-modules/main.mts",
    ] {
        check(&directory("corpus").join(script)).unwrap();
    }
}

#[test]
fn inspected_values_print_as_recorded() {
    check_directory(&directory("golden"));
    for entry in std::fs::read_dir(directory("golden")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "out") {
            let text = support::recording(&path).unwrap();
            let control = text.chars().find(|c| c.is_control() && *c != '\n');
            assert_eq!(control, None, "{}", path.display());
        }
    }
}
