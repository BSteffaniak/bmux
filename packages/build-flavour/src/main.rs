#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `bmux-flavour`: build a release flavour of one cargo executable (see
//! [`bmux_build_flavour`]).
//!
//! ```text
//! bmux-flavour build [--flavour speed|lean|plain] [--train CMD]... [--strict]
//!     [--profile FILE] [--label-env NAME] [--keep-symbols] [--install PATH] -- CARGO ARGS
//! bmux-flavour profile [--train CMD]... [--strict] [--label-env NAME] -- CARGO ARGS
//! bmux-flavour check speed EXE
//! ```
//!
//! `build` prints the executable's path last on stdout. `profile` trains a `speed` profile for
//! a release step of its own and prints `KEY=VALUE` lines for it (`RUSTFLAGS` and the label;
//! for `$GITHUB_ENV`); without a usable profile it prints just the fallback label, or fails
//! with `--strict`. `check speed` checks that an executable applied its profile. The flavour
//! defaults to `$BMUX_FLAVOUR`, then `speed`.

use std::path::PathBuf;
use std::process::ExitCode;

use bmux_build_flavour::{Flavour, Options};

const USAGE: &str = "usage: bmux-flavour build|profile [options] -- CARGO ARGS | check speed EXE";

fn main() -> ExitCode {
    match run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("bmux-flavour: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let (command, rest) = args.split_first().ok_or(USAGE)?;
    if command == "check" {
        return match rest {
            [kind, exe] if kind == "speed" => {
                let bytes = std::fs::read(exe).map_err(|e| format!("{exe}: {e}"))?;
                let summary = bmux_build_flavour::check_speed(&bytes)?;
                println!("profile applied: {summary}");
                Ok(())
            }
            _ => Err(USAGE.to_string()),
        };
    }
    let split = rest.iter().position(|a| a == "--").ok_or(USAGE)?;
    let mut options = Options::new(rest[split + 1..].to_vec());
    if let Ok(name) = std::env::var("BMUX_FLAVOUR")
        && !name.is_empty()
    {
        options.flavour =
            Flavour::parse(&name).ok_or_else(|| format!("BMUX_FLAVOUR={name}: unknown flavour"))?;
    }
    options.profdata = std::env::var_os("LLVM_PROFDATA").map(PathBuf::from);
    let mut install = None;
    let mut flags = rest[..split].iter();
    while let Some(flag) = flags.next() {
        let mut value = || {
            flags
                .next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag.as_str() {
            "--flavour" => {
                let name = value()?;
                options.flavour =
                    Flavour::parse(&name).ok_or_else(|| format!("unknown flavour {name}"))?;
            }
            "--train" => options.train.push(value()?),
            "--strict" => options.strict = true,
            "--profile" => options.profile = Some(PathBuf::from(value()?)),
            "--label-env" => options.label_env = value()?,
            "--keep-symbols" => options.keep_symbols = true,
            "--install" => install = Some(PathBuf::from(value()?)),
            other => return Err(format!("unknown option {other}\n{USAGE}")),
        }
    }
    let mut log = |line: &str| eprintln!("bmux-flavour: {line}");
    match command.as_str() {
        "build" => {
            let outcome =
                bmux_build_flavour::build(&options, &mut log).map_err(|e| e.to_string())?;
            let mut path = outcome.executable;
            if let Some(install) = install {
                if let Some(parent) = install.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                // Replace rather than overwrite: the old file may be running.
                let _ = std::fs::remove_file(&install);
                std::fs::copy(&path, &install)
                    .map_err(|e| format!("{}: {e}", install.display()))?;
                path = install;
            }
            eprintln!("bmux-flavour: built {}", outcome.label);
            println!("{}", path.display());
            Ok(())
        }
        "profile" => match bmux_build_flavour::profile(&options, &mut log) {
            Ok(profile) => {
                let mut flags: Vec<String> = std::env::var("RUSTFLAGS")
                    .unwrap_or_default()
                    .split_whitespace()
                    .map(str::to_string)
                    .collect();
                flags.extend(profile.rustflags);
                println!("RUSTFLAGS={}", flags.join(" "));
                println!("{}=speed", options.label_env);
                Ok(())
            }
            Err(e) if !options.strict => {
                eprintln!("bmux-flavour: warning: {e}; the build will be plain");
                println!("{}=plain (fallback from speed: {e})", options.label_env);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        },
        _ => Err(USAGE.to_string()),
    }
}
