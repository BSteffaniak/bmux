//! Pins the exact bytes `bmux` writes for help, version and usage errors
//! under each colour setting a terminal user might have: forced colour
//! (`CLICOLOR_FORCE`), `NO_COLOR`, `CLICOLOR=0` and none. Set
//! `BMUX_UPDATE_CLI_PIN=1` to rewrite the fixture after an intended change.
//!
//! The pinned help is the default build's (as the CLI tree pins are): other
//! feature sets declare other flags and lay their help out differently.
#![cfg(all(
    feature = "bundled-plugins",
    feature = "web",
    feature = "device-seal",
    not(feature = "bench")
))]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

const SETTINGS: &[(&str, &[(&str, &str)])] = &[
    ("none", &[]),
    ("CLICOLOR_FORCE=1", &[("CLICOLOR_FORCE", "1")]),
    (
        "CLICOLOR_FORCE=1 NO_COLOR=1",
        &[("CLICOLOR_FORCE", "1"), ("NO_COLOR", "1")],
    ),
    ("CLICOLOR=0", &[("CLICOLOR", "0")]),
];

const INVOCATIONS: &[&[&str]] = &[
    &["--bogus"],
    &["attach", "--help"],
    &["server", "start", "-h"],
    &["--version"],
    &["--log-level", "loud"],
];

fn visible(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace('\x1b', "\\x1b")
        // The usage names the program as it was started.
        .replace(&format!("bmux{}", std::env::consts::EXE_SUFFIX), "bmux")
}

fn run(home: &Path, settings: &[(&str, &str)], args: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bmux"));
    command
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env("TERM", "xterm-256color")
        .envs(settings.iter().copied());
    let output = command.output().expect("run bmux");
    format!(
        "exit {}\n--- stdout\n{}--- stderr\n{}",
        output.status.code().unwrap_or(-1),
        visible(&output.stdout),
        visible(&output.stderr)
    )
}

#[test]
fn printed_bytes_match_fixture_under_every_colour_setting() {
    let home = bmux_test_tmp::root().join(format!("bmux-cli-colour-{}", std::process::id()));
    std::fs::create_dir_all(home.join("run")).unwrap();
    let mut out = String::new();
    for args in INVOCATIONS {
        for (name, settings) in SETTINGS {
            let _ = writeln!(
                out,
                "$ {name} bmux {}\n{}",
                args.join(" "),
                run(&home, settings, args)
            );
        }
    }
    let _ = std::fs::remove_dir_all(&home);
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cli-pin/colour.txt");
    if std::env::var_os("BMUX_UPDATE_CLI_PIN").is_some() {
        std::fs::write(&path, &out).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap();
    if let Some(line) = expected
        .lines()
        .zip(out.lines())
        .position(|(left, right)| left != right)
    {
        panic!(
            "{} differs at line {}:\nexpected: {:?}\nactual:   {:?}",
            path.display(),
            line + 1,
            expected.lines().nth(line),
            out.lines().nth(line)
        );
    }
    assert_eq!(expected, out);
}
