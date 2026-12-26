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
    Around, Environment, Error, Http, KEPT, Omit, Options, Repaired, Report, install,
};

use crate::settings::Settings;

/// Exit code of what a person broke off.
const INTERRUPTED: u8 = 130;

bmux_cli_args::args! {
#[derive(Debug)]
struct Cli {
    /// Leave out these packages: dev, optional or peer. Can be repeated.
    omit: Vec<String> [.long().value_name("KIND")],
    /// Take packages for which the lock file has only a SHA-1 hash, which can be forged.
    allow_sha1: bool [.long()],
    /// Replace a node_modules that has packages nobody installed; it is kept as node_modules.old.
    replace: bool [.long()],
    /// Allow packages of ten times the usual size: 2.5 GB, 10 GB unpacked, 1,000,000 files.
    raise_limits: bool [.long()],
}
}

impl Parser for Cli {
    fn command() -> Command {
        Self::augment_args(
            Command::new("bmux js install")
                .version(env!("CARGO_PKG_VERSION"))
                .about("Install the npm packages that package-lock.json lists into node_modules. Install scripts do not run."),
        )
    }
}

/// Installs in `directory`; returns the exit code. `arguments` begin with the program's name.
pub fn run(
    arguments: Vec<OsString>,
    settings: &Settings,
    directory: &Path,
    watch: impl FnOnce(Arc<AtomicBool>),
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
    let options = Options {
        omit,
        allow_sha1: cli.allow_sha1 || settings.install.allow_sha1,
        replace: cli.replace,
        raise_limits: cli.raise_limits,
    };
    let interrupted = Arc::new(AtomicBool::new(false));
    watch(Arc::clone(&interrupted));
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
        let names = listed(&report.other_systems);
        lines.push(format!("Left out, as they are for other systems: {names}"));
    }
    if report.sha1 > 0 {
        let count = packages(report.sha1);
        lines.push(format!("Checked with SHA-1 only: {count}"));
    }
    if !report.with_scripts.is_empty() {
        let names = listed(&report.with_scripts);
        lines.push(format!("Have install scripts, which did not run: {names}"));
    }
    if report.kept_old {
        lines.push(format!("The old directory is {KEPT}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::lines;
    use bmux_js_install::{Repaired, Report};

    #[test]
    fn a_report_says_only_what_there_is() {
        let mut report = Report {
            repaired: Repaired::Nothing,
            installed: 1,
            links: 0,
            omitted: 0,
            other_systems: Vec::new(),
            hosts: ["registry.npmjs.org".to_string()].into(),
            project_registries: Vec::new(),
            ignored_token: false,
            with_scripts: Vec::new(),
            sha1: 0,
            kept_old: false,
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
}
