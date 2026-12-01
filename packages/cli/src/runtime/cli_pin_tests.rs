//! Pins the command line users see: every command's help, the version, the
//! errors and exit codes of invalid invocations, and how valid invocations
//! decode. The fixtures under `tests/fixtures/cli-pin` are the reference; the
//! parser behind [`parse_runtime_cli_with_registry`] must reproduce them byte
//! for byte. Set `BMUX_UPDATE_CLI_PIN=1` to rewrite them after an intended
//! change, then review the diff.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::PathBuf;

use bmux_config::{BmuxConfig, ConfigLoadOverrides};
use bmux_plugin::PluginRegistry;

use super::cli_parse::{ParsedRuntimeCli, parse_runtime_cli_with_registry};
use super::plugin_runtime::bundled_command_inputs;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/cli-pin")
        .join(name)
}

struct Harness {
    config: BmuxConfig,
    registry: PluginRegistry,
}

impl Harness {
    fn new() -> Self {
        let (config, registry) = bundled_command_inputs().expect("bundled command inputs");
        Self { config, registry }
    }

    fn run(&self, args: &[String]) -> String {
        let argv = std::iter::once("bmux")
            .chain(args.iter().map(String::as_str))
            .map(OsString::from)
            .collect::<Vec<_>>();
        let outcome = parse_runtime_cli_with_registry(
            &argv,
            &self.config,
            &self.registry,
            None,
            ConfigLoadOverrides::default(),
        );
        match outcome {
            Ok(ParsedRuntimeCli::ImmediateExit {
                code,
                output,
                stderr,
            }) => {
                let stream = if stderr { "stderr" } else { "stdout" };
                format!("exit {code} {stream}\n{output}")
            }
            Ok(ParsedRuntimeCli::BuiltIn { cli, verbose, .. }) => {
                format!("builtin verbose={verbose}\n{cli:#?}\n")
            }
            Ok(ParsedRuntimeCli::Plugin {
                target,
                plugin_id,
                command_name,
                arguments,
                ..
            }) => format!("plugin {plugin_id} {command_name} target={target:?}\n{arguments:?}\n"),
            Err(error) => format!("error\n{error:#}\n"),
        }
    }

    fn record(&self, out: &mut String, args: &[String]) -> String {
        let shown = args
            .iter()
            .map(|arg| quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        let result = self.run(args);
        let _ = writeln!(out, "$ bmux {shown}\n{result}");
        result
    }
}

fn quote(arg: &str) -> String {
    if arg.is_empty() || arg.contains(char::is_whitespace) || arg.contains('\'') {
        format!("'{}'", arg.replace('\'', "'\\''"))
    } else {
        arg.to_string()
    }
}

/// Names listed in a help text's `Commands:` section.
fn listed_commands(help: &str) -> Vec<String> {
    help.lines()
        .skip_while(|line| *line != "Commands:")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            let name = line.strip_prefix("  ")?;
            (!name.starts_with(' ')).then(|| {
                name.split(|ch: char| ch == ' ' || ch == ',')
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
        })
        .collect()
}

fn compare_with_fixture(name: &str, actual: &str) {
    let path = fixture_path(name);
    if std::env::var_os("BMUX_UPDATE_CLI_PIN").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    if expected == actual {
        return;
    }
    let line = expected
        .lines()
        .zip(actual.lines())
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
    panic!(
        "{} differs at line {}:\nexpected: {:?}\nactual:   {:?}",
        path.display(),
        line + 1,
        expected.lines().nth(line),
        actual.lines().nth(line),
    );
}

fn walk_help(
    harness: &Harness,
    path: &mut Vec<String>,
    seen: &mut BTreeSet<Vec<String>>,
    out: &mut String,
) {
    if !seen.insert(path.clone()) {
        return;
    }
    let mut long = path.clone();
    long.push("--help".into());
    let help = harness.record(out, &long);
    let mut short = path.clone();
    short.push("-h".into());
    harness.record(out, &short);
    let mut via_help = vec!["help".to_string()];
    via_help.extend(path.iter().cloned());
    harness.record(out, &via_help);
    for name in listed_commands(&help) {
        if name == "help" {
            continue;
        }
        path.push(name);
        walk_help(harness, path, seen, out);
        path.pop();
    }
}

#[test]
fn every_command_help_matches_fixture() {
    let harness = Harness::new();
    let mut out = String::new();
    walk_help(&harness, &mut Vec::new(), &mut BTreeSet::new(), &mut out);
    for args in [
        &["help", "help"][..],
        &["help", "--help"],
        &["help", "-h"],
        &["--version"],
        &["-V"],
        &[],
    ] {
        harness.record(
            &mut out,
            &args.iter().map(ToString::to_string).collect::<Vec<_>>(),
        );
    }
    compare_with_fixture("help.txt", &out);
}

/// Splits a corpus line into arguments: whitespace separates, and single
/// quotes keep whitespace or an empty argument.
fn split_corpus_line(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut started = false;
    for ch in line.chars() {
        match ch {
            '\'' => {
                quoted = !quoted;
                started = true;
            }
            ch if ch.is_whitespace() && !quoted => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            ch => {
                current.push(ch);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    args
}

#[test]
fn invocation_corpus_matches_fixture() {
    let harness = Harness::new();
    let corpus = std::fs::read_to_string(fixture_path("invocations.txt")).unwrap();
    let mut out = String::new();
    for line in corpus.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        harness.record(&mut out, &split_corpus_line(line));
    }
    compare_with_fixture("invocations.out", &out);
}
