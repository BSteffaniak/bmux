//! Runs the scripts of `corpus/` and compares what they print with what Node printed (the
//! `.out` file next to each), and those of `golden/`, whose output is this host's own.
#![allow(clippy::disallowed_methods)] // The files of tests.

mod support;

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
    let line = output
        .lines()
        .zip(expected.lines())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| output.lines().count().min(expected.lines().count()));
    Err(format!(
        "{} differs from its recording at line {}:\n  printed  {:?}\n  recorded {:?}\nstderr: {}",
        file.display(),
        line + 1,
        output.lines().nth(line),
        expected.lines().nth(line),
        run.err,
    ))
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
    // The numbers and names of errors and signals, and what is told of changes.
    let of_linux = ["node-fs-watch.js", "node-util-system.js"];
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
