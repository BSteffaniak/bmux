//! `bmux js install`.

use std::ffi::OsString;
use std::io::IsTerminal as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use bmux_cli_args::{Args as _, Command, Error as ArgsError, Parser};
use bmux_cli_output::printable;
use bmux_config_composition::{AppDirs, Platform};
use bmux_js_install::{
    Approval, Around, Environment, Error, Http, KEPT, Omit, Options, Repaired, Report, install,
};

use crate::Signals;
use crate::settings::{Settings, wrong};

/// Exit code of what a person broke off.
const INTERRUPTED: u8 = 130;
/// Longer lists of packages that nobody has to do something about are only counted.
const FEW: usize = 3;

bmux_cli_args::args! {
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools, reason = "one for each flag")]
struct Cli {
    /// Leave out these packages: dev, optional or peer. Can be repeated.
    omit: Vec<String> [.long().value_name("KIND")],
    /// Take packages for which the lock file has only a SHA-1 hash, which can be forged.
    allow_sha1: bool [.long()],
    /// Replace a `node_modules` that has packages nobody installed; it is kept as `node_modules.old`.
    replace: bool [.long()],
    /// Allow packages of ten times the usual size: 2.5 GB, 10 GB unpacked, 1,000,000 files.
    raise_limits: bool [.long()],
    /// Run the install scripts of this package, which may do whatever you may. Can be repeated.
    allow_scripts: Vec<String> [.long().value_name("NAME[@VERSION]")],
    /// Run no install scripts, also of packages that your bmux.toml allows.
    ignore_scripts: bool [.long().conflicts_with("allow_scripts")],
}
}

impl Parser for Cli {
    fn command() -> Command {
        Self::augment_args(
            Command::new("bmux js install")
                .version(env!("CARGO_PKG_VERSION"))
                .about("Install the npm packages that package-lock.json lists into node_modules. Install scripts do not run unless you allow it."),
        )
    }
}

/// Installs in `directory`; returns the exit code. `arguments` begin with the program's name.
pub fn run(
    arguments: Vec<OsString>,
    settings: &Settings,
    directory: &Path,
    watch: impl FnOnce(Arc<AtomicBool>, Signals),
) -> u8 {
    let cli = match Cli::try_parse_from(arguments) {
        Ok(cli) => cli,
        Err(error) => return shown(&error),
    };
    let omit = Omit::from_words(cli.omit.iter().map(String::as_str));
    let omit = match omit {
        Ok(omit) => (!cli.omit.is_empty()).then_some(omit),
        Err(error) => {
            eprintln!("error: --{}", printable(&error.to_string()));
            return crate::USAGE;
        }
    };
    let now = approvals(&cli.allow_scripts, false).map_err(|why| format!("--allow-scripts: {why}"));
    let always = if cli.ignore_scripts {
        Ok(Vec::new())
    } else {
        approvals(&settings.install.allow_scripts, true)
            .map_err(|why| wrong(&format!("install_allow_scripts: {why}")))
    };
    let (allow_scripts, always_allow_scripts) = match (now, always) {
        (Ok(now), Ok(always)) => (now, always),
        (Err(why), _) | (_, Err(why)) => {
            eprintln!("error: {}", printable(&why));
            return crate::USAGE;
        }
    };
    let options = Options {
        omit,
        allow_sha1: cli.allow_sha1 || settings.install.allow_sha1,
        replace: cli.replace,
        raise_limits: cli.raise_limits,
        allow_scripts,
        always_allow_scripts,
    };
    let interrupted = Arc::new(AtomicBool::new(false));
    // No script listens.
    watch(Arc::clone(&interrupted), Signals::default());
    let is_terminal = std::io::stderr().is_terminal();
    let progress = |done: usize, all: usize| {
        if is_terminal && all > 0 {
            eprint!("\r{done} of {all} packages");
        }
    };
    let result =
        around(interrupted).and_then(|around| install(directory, &options, &around, &progress));
    if is_terminal {
        eprint!("\r\x1b[K");
    }
    match result {
        Ok(report) => {
            for line in lines(&report) {
                println!("{}", printable(&line));
            }
            0
        }
        Err(error) => {
            eprintln!("error: {}", printable(&error.to_string()));
            if error == Error::Interrupted {
                INTERRUPTED
            } else {
                1
            }
        }
    }
}

/// What `texts` allow; with `always`, each has to name a version.
fn approvals(texts: &[String], always: bool) -> Result<Vec<Approval>, String> {
    let parse = |text: &String| match Approval::parse(text) {
        Ok(approval) if always && !approval.has_version() => {
            Err(format!("'{text}' has no version, as in {text}@1.2.3"))
        }
        Ok(approval) => Ok(approval),
        Err(error) => Err(error.to_string()),
    };
    texts.iter().map(parse).collect()
}

/// Shows a line that a script of the package `label` printed.
fn say(label: &str, line: &str) {
    // What is there of the progress goes.
    let start = if std::io::stderr().is_terminal() {
        "\r\x1b[K"
    } else {
        ""
    };
    eprintln!("{start}{}", printable(&format!("{label}: {line}")));
}

fn shown(error: &ArgsError) -> u8 {
    let _ = error.print();
    error.exit_code()
}

fn around(interrupted: Arc<AtomicBool>) -> Result<Around, Error> {
    let environment: Environment = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let directories = AppDirs::resolve("bmux", &environment, Platform::current())
        .map_err(|_| Error::Message("There is no home directory for the cache".to_string()))?;
    Ok(Around {
        home: std::env::home_dir().filter(|home| home.is_absolute()),
        cache: directories.cache,
        environment,
        network: Arc::new(Http::new()?),
        interrupted,
        say: Arc::new(say),
    })
}

/// What there is to say of an install.
fn lines(report: &Report) -> Vec<String> {
    let packages = |count: usize| match count {
        1 => "1 package".to_string(),
        count => format!("{count} packages"),
    };
    let listed = |names: &[String]| names.join(", ");
    let mut lines = Vec::new();
    match report.repaired {
        Repaired::Nothing => {}
        Repaired::Finished => lines.push("Finished an install that broke off".to_string()),
        Repaired::Undone => lines.push("Undid an install that broke off".to_string()),
    }
    let hosts: Vec<String> = report.hosts.iter().cloned().collect();
    let from = if hosts.is_empty() {
        String::new()
    } else {
        format!(" from {}", listed(&hosts))
    };
    lines.push(format!("Installed {}{from}", packages(report.installed)));
    if !report.project_registries.is_empty() {
        let registries = listed(&report.project_registries);
        lines.push(format!(
            "The project's .npmrc names the registry {registries}"
        ));
    }
    if report.ignored_token {
        lines.push("The token in the project's .npmrc is not used; ~/.npmrc is".to_string());
    }
    if report.omitted > 0 {
        lines.push(format!("Omitted {}", packages(report.omitted)));
    }
    if !report.other_systems.is_empty() {
        let what = if report.other_systems.len() > FEW {
            packages(report.other_systems.len())
        } else {
            listed(&report.other_systems)
        };
        lines.push(format!("Left out, as they are for other systems: {what}"));
    }
    if report.sha1 > 0 {
        let count = packages(report.sha1);
        lines.push(format!("Checked with SHA-1 only: {count}"));
    }
    if !report.ran.is_empty() {
        let names = listed(&report.ran);
        lines.push(format!("Ran the install scripts of {names}"));
    }
    for why in &report.failed {
        lines.push(format!("{why}. It is optional, so it was removed"));
    }
    if !report.with_scripts.is_empty() {
        let names = listed(&report.with_scripts);
        lines.push(format!("Have install scripts, which did not run: {names}"));
    }
    if !report.suggested.is_empty() {
        let options: Vec<String> = report
            .suggested
            .iter()
            .map(|name| format!("--allow-scripts={name}"))
            .collect();
        lines.push(format!(
            "The project suggests to run some of these. If you trust them: {}",
            options.join(" ")
        ));
    }
    if !report.lost.is_empty() {
        let names = listed(&report.lost);
        lines.push(format!(
            "Install scripts made new ones of these in node_modules, and the old ones are deleted: \
             {names}"
        ));
    }
    if report.kept_old {
        lines.push(format!("The old directory is {KEPT}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::{approvals, lines};
    use bmux_js_install::{Repaired, Report};

    #[test]
    fn a_report_says_only_what_there_is() {
        let mut report = Report {
            installed: 1,
            hosts: ["registry.npmjs.org".to_string()].into(),
            ..Report::default()
        };
        assert_eq!(
            lines(&report),
            ["Installed 1 package from registry.npmjs.org"]
        );
        report.repaired = Repaired::Undone;
        report.with_scripts = vec!["a@1".to_string(), "b@2".to_string()];
        report.omitted = 2;
        assert_eq!(
            lines(&report),
            [
                "Undid an install that broke off",
                "Installed 1 package from registry.npmjs.org",
                "Omitted 2 packages",
                "Have install scripts, which did not run: a@1, b@2",
            ]
        );
    }

    #[test]
    fn many_packages_for_other_systems_are_counted() {
        let last = |count: usize| {
            let names = (1..=count).map(|i| format!("a@{i}"));
            let report = Report {
                other_systems: names.collect(),
                ..Report::default()
            };
            lines(&report).pop().unwrap()
        };
        let start = "Left out, as they are for other systems:";
        assert_eq!(last(3), format!("{start} a@1, a@2, a@3"));
        assert_eq!(last(4), format!("{start} 4 packages"));
    }

    #[test]
    fn what_scripts_did_is_told() {
        let names = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        let report = Report {
            ran: names(&["a@1", "b@1"]),
            failed: names(&["The install script of b@1 failed (exit code 1)"]),
            with_scripts: names(&["c@1", "d@1"]),
            suggested: names(&["c@1"]),
            lost: names(&[".cache"]),
            ..Report::default()
        };
        assert_eq!(
            lines(&report)[1..],
            [
                "Ran the install scripts of a@1, b@1",
                "The install script of b@1 failed (exit code 1). It is optional, so it was removed",
                "Have install scripts, which did not run: c@1, d@1",
                "The project suggests to run some of these. If you trust them: --allow-scripts=c@1",
                "Install scripts made new ones of these in node_modules, and the old ones are \
                 deleted: .cache",
            ]
        );
    }

    #[test]
    fn what_is_always_allowed_has_a_version() {
        let texts = ["a".to_string()];
        assert_eq!(approvals(&texts, false).map(|all| all.len()), Ok(1));
        let error = approvals(&texts, true).unwrap_err();
        assert_eq!(error, "'a' has no version, as in a@1.2.3");
    }
}
