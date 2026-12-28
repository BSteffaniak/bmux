//! Pins the bytes printed when a plugin command's arguments ask for help or
//! are refused on the path that writes them itself: plain when colour is
//! off, and with its terminal styling when colour is on. Set
//! `BMUX_UPDATE_CLI_PIN=1` to rewrite the fixture after an intended change.

use std::fmt::Write as _;
use std::path::PathBuf;

use bmux_plugin_sdk::{PluginCommand, PluginCommandArgument, PluginCommandArgumentKind};

use super::plugin_runtime::plugin_argument_output;

fn fixture_command() -> PluginCommand {
    let mut mode = PluginCommandArgument::option("mode", PluginCommandArgumentKind::Choice)
        .choice_values(["normal", "quick"])
        .summary("How to inspect");
    mode.short = Some('m');
    let mut lines = PluginCommandArgument::option("lines", PluginCommandArgumentKind::Integer)
        .summary("Lines to show");
    lines.default_value = Some("50".to_owned());
    let mut target = PluginCommandArgument::positional("target", PluginCommandArgumentKind::String)
        .summary("What to inspect");
    target.required = true;
    PluginCommand::new("inspect", "Inspect fixture data")
        .description("Inspect fixture data.\n\nShows every field of the target.")
        .argument(target)
        .argument(mode)
        .argument(lines)
        .argument(PluginCommandArgument::flag("json").summary("Print JSON"))
}

/// Shows escape characters so the fixture stays readable text.
fn visible(text: &str) -> String {
    text.replace('\x1b', "\\x1b")
}

#[test]
fn plugin_argument_output_matches_fixture() {
    let command = fixture_command();
    let mut out = String::new();
    for args in [
        &["--help"][..],
        &["-h"],
        &["--mode", "slow", "x"],
        &["--mod", "quick", "x"],
        &["--json"],
        &["x", "--lines", "many"],
        &["x", "--json", "--json"],
        &["x", "extra"],
    ] {
        let arguments = args.iter().map(ToString::to_string).collect::<Vec<_>>();
        let (code, stderr, plain, styled) =
            plugin_argument_output(&command, &arguments).expect("arguments are refused");
        let stream = if stderr { "stderr" } else { "stdout" };
        let _ = write!(
            out,
            "$ inspect {}\nexit {code} {stream}\n--- plain\n{}--- styled\n{}\n",
            args.join(" "),
            visible(&plain),
            visible(&styled)
        );
    }
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cli-pin/styled.txt");
    if switchy_env::var_os("BMUX_UPDATE_CLI_PIN").is_some() {
        switchy_fs::sync::write(&path, &out).unwrap();
        return;
    }
    let expected = switchy_fs::sync::read_to_string(&path).unwrap();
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
