//! Pins what `bmux-env` command lines produce: help for every command, the
//! version, usage errors with their exit codes, and decoded values. The
//! parser must reproduce `tests/fixtures/cli-pin.txt` byte for byte; set
//! `BMUX_UPDATE_CLI_PIN=1` to rewrite it after an intended change.

use std::fmt::Write as _;
use std::path::PathBuf;

use super::parse_outcome;

fn outcome(args: &[&str]) -> String {
    let argv = std::iter::once("bmux-env").chain(args.iter().copied());
    match parse_outcome(argv) {
        Ok(cli) => format!("parsed\n{cli:#?}\n"),
        Err((code, text)) => format!("exit {code}\n{text}"),
    }
}

const COMMANDS: &[&str] = &[
    "",
    "shell",
    "exec",
    "print",
    "list",
    "show",
    "paths",
    "doctor",
    "install",
    "uninstall",
    "help",
];

const INVOCATIONS: &[&[&str]] = &[
    &[],
    &["--version"],
    &["-V"],
    &["shell"],
    &["shell", "--shell", "zsh"],
    &["shell", "--shell", "csh"],
    &["exec", "dev"],
    &["exec", "dev", "--", "bmux", "--version"],
    &["exec", "dev", "bmux", "-x"],
    &["print", "--format", "nix"],
    &["list", "--format", "yaml"],
    &["show"],
    &["show", "main", "--format", "json"],
    &["paths", "main"],
    &["doctor", "extra"],
    &["install"],
    &[
        "install",
        "dev",
        "/usr/bin/bmux",
        "--mode",
        "copy",
        "-y",
        "--dry-run",
        "--bin-dir",
        "/tmp/bin",
    ],
    &["install", "dev", "/usr/bin/bmux", "--yes", "--yes"],
    &["uninstall", "dev", "--purge"],
    &["instal"],
    &["--bogus"],
    &["list", "--formt", "json"],
    &["help", "install"],
    &["help", "nosuch"],
];

#[test]
fn bmux_env_command_lines_match_fixture() {
    let mut out = String::new();
    for command in COMMANDS {
        for flag in ["--help", "-h"] {
            let args = command
                .split_whitespace()
                .chain(std::iter::once(flag))
                .collect::<Vec<_>>();
            let _ = writeln!(out, "$ bmux-env {}\n{}", args.join(" "), outcome(&args));
        }
    }
    for args in INVOCATIONS {
        let _ = writeln!(out, "$ bmux-env {}\n{}", args.join(" "), outcome(args));
    }
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cli-pin.txt");
    if std::env::var_os("BMUX_UPDATE_CLI_PIN").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &out).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap();
    if expected != out {
        let line = expected
            .lines()
            .zip(out.lines())
            .position(|(left, right)| left != right)
            .unwrap_or_default();
        panic!(
            "{} differs at line {}:\nexpected: {:?}\nactual:   {:?}",
            path.display(),
            line + 1,
            expected.lines().nth(line),
            out.lines().nth(line)
        );
    }
}
