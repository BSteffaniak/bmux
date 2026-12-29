//! Repository tasks, deliberately outside build.rs and the runtime.
mod artifacts;
mod bterm;
mod bterm_run;
mod build;
mod feature_inventory;
mod sim_clock_reads;
mod sim_coverage;
mod sim_program;

use artifacts::{Result, error};
use std::{collections::BTreeMap, env, path::PathBuf};

fn main() {
    let args = invocation_args(env::args().next().as_deref(), env::args().skip(1).collect());
    if let Err(error) = run(args) {
        eprintln!("xtask: {error}");
        std::process::exit(1);
    }
}

fn invocation_args(executable: Option<&str>, mut args: Vec<String>) -> Vec<String> {
    if executable
        .and_then(|name| PathBuf::from(name).file_stem().map(|s| s.to_owned()))
        .is_some_and(|name| name == "bmux-install")
        && args.first().is_none_or(|command| command != "install")
    {
        args.insert(0, "install".into());
    }
    args
}

fn run(args: Vec<String>) -> Result<()> {
    if args.first().is_some_and(|command| command == "sim") {
        return simulate(&args[1..]);
    }
    match args.first().map(String::as_str) {
        Some("verify-inventory") if args.len() == 1 => {
            return feature_inventory::verify_inventory();
        }
        Some("run-oracles") => return feature_inventory::run_oracles(&args[1..]),
        _ => {}
    }
    let Some(command) = args.first() else {
        return Err(error(
            "usage: cargo xtask sim [NAME] [ARGS] | verify-inventory | run-oracles [ORACLE...] | build [--target TARGET] [--profile PROFILE] [--features FEATURES] [--all-features] [--no-default-features] | stage --target TARGET --artifact-dir DIR --destination DIR | bterm {build,run} [--profile PROFILE] | bterm {stage,verify} --target TARGET | install SOURCE DESTINATION [--binary-name NAME | --activate-version VERSION]",
        ));
    };
    let mut positional = Vec::new();
    let mut options = BTreeMap::new();
    let mut features = build::Features::default();
    let mut index = 1;
    while index < args.len() {
        if command == "build" && args[index].starts_with("--") {
            let (flag, inline_value) = args[index]
                .split_once('=')
                .map_or((args[index].as_str(), None), |(flag, value)| {
                    (flag, Some(value))
                });
            match flag {
                "--features" => {
                    let value = inline_value
                        .or_else(|| args.get(index + 1).map(String::as_str))
                        .filter(|value| !value.starts_with('-') && !value.trim().is_empty())
                        .ok_or_else(|| error("--features requires a nonempty value"))?;
                    features.selected.push(value.to_owned());
                    index += if inline_value.is_some() { 1 } else { 2 };
                    continue;
                }
                "--all-features" | "--no-default-features" => {
                    if inline_value.is_some() {
                        return Err(error(format!("{flag} takes no value")));
                    }
                    if flag == "--all-features" {
                        features.all = true;
                    } else {
                        features.no_default = true;
                    }
                    index += 1;
                    continue;
                }
                _ => {}
            }
        }
        if args[index].starts_with("--") {
            let key = args[index].clone();
            let value = args
                .get(index + 1)
                .filter(|s| !s.starts_with("--"))
                .ok_or_else(|| error("flag requires a value"))?;
            if options.insert(key, value.clone()).is_some() {
                return Err(error("duplicate option"));
            }
            index += 2;
        } else {
            positional.push(args[index].clone());
            index += 1;
        }
    }
    let allowed: &[&str] = match command.as_str() {
        "bterm" => &[
            "--profile",
            "--workspace",
            "--target",
            "--artifact-dir",
            "--destination",
            "--root",
        ],
        "build" => &["--workspace", "--target", "--profile"],
        "stage" => &["--target", "--artifact-dir", "--destination"],
        "install" => &[
            "--binary-name",
            "--activate-version",
            "--version",
            "--prefix",
        ],
        _ => return Err(error("unknown task")),
    };
    if options.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(error("unknown option"));
    }
    if command == "bterm" {
        let required = |name: &str| {
            options
                .get(name)
                .map(PathBuf::from)
                .ok_or_else(|| error(format!("{name} is required")))
        };
        if matches!(positional.as_slice(), [operation] if operation == "build" || operation == "run")
        {
            if options
                .keys()
                .any(|key| key != "--workspace" && key != "--profile")
            {
                return Err(error(
                    "bterm build/run detects its host and paths; only --workspace and --profile are accepted",
                ));
            }
            let workspace = options
                .get("--workspace")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".."));
            let profile = bterm_run::profile(options.get("--profile").map(String::as_str))?;
            return if positional[0] == "build" {
                bterm_run::build(&workspace, profile).map(|_| ())
            } else {
                bterm_run::run(&workspace, profile)
            };
        }
        if options.contains_key("--profile") {
            return Err(error("--profile is only supported for bterm build/run"));
        }
        let target = options
            .get("--target")
            .ok_or_else(|| error("--target is required"))?;
        return match positional.as_slice() {
            [operation] if operation == "stage" => bterm::stage(
                &options
                    .get("--workspace")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")),
                &required("--artifact-dir")?,
                &required("--destination")?,
                target,
            ),
            [operation] if operation == "verify" => bterm::verify(&required("--root")?, target),
            _ => Err(error("bterm requires build, run, stage or verify")),
        };
    }
    if command == "build" {
        if !positional.is_empty() {
            return Err(error("build takes no positional arguments"));
        }
        let workspace = options
            .get("--workspace")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".."));
        let target = options
            .get("--target")
            .cloned()
            .map_or_else(|| build::host_target(&workspace), Ok)?;
        let profile = options.get("--profile").map_or("dev", String::as_str);
        return build::run(&workspace, &target, profile, &features);
    }
    if command == "install" {
        let source = positional
            .first()
            .ok_or_else(|| error("install requires SOURCE"))?;
        let destination = match (positional.get(1), options.get("--prefix")) {
            (Some(value), None) | (None, Some(value)) => PathBuf::from(value),
            _ => return Err(error("specify DESTINATION or --prefix, not both")),
        };
        if positional.len() > 2 {
            return Err(error("too many arguments"));
        }
        if options.contains_key("--version") && options.contains_key("--activate-version") {
            return Err(error("duplicate version"));
        }
        let version = options
            .get("--activate-version")
            .or_else(|| options.get("--version"));
        let binary = options.get("--binary-name").map(String::as_str);
        if let Some(version) = version {
            if binary.is_some() {
                return Err(error("activation and slot rename are mutually exclusive"));
            }
            artifacts::activate(source.as_ref(), &destination, version)
        } else {
            artifacts::install(source.as_ref(), &destination, binary)
        }
    } else {
        if !positional.is_empty() {
            return Err(error(format!("{command} takes no positional arguments")));
        }
        let target = options
            .get("--target")
            .ok_or_else(|| error("--target is required"))?;
        artifacts::unix_target(target)?;
        let required = |name: &str| {
            options
                .get(name)
                .map(PathBuf::from)
                .ok_or_else(|| error(format!("{name} is required")))
        };
        artifacts::stage(
            &required("--artifact-dir")?,
            &required("--destination")?,
            target,
        )
    }
}

#[cfg(test)]
mod tests;

/// The simulation of all of bmux, which `cargo sim` without a name runs.
const WHOLE: &str = "bmux";

/// Have simulation `name` make no more runs at once than the system has threads for, unless
/// `SIMULATOR_MAX_PARALLEL` says how many.
///
/// A simulated thread keeps its own until its run ends, which for all of bmux comes to 2,000 in a
/// run, and macOS allows a process 12,288.
fn limit_runs(name: &str, command: &mut std::process::Command) {
    const MOST: usize = 6;
    if cfg!(target_os = "macos") && name == WHOLE && env::var_os("SIMULATOR_MAX_PARALLEL").is_none()
    {
        let processors = std::thread::available_parallelism().map_or(1, usize::from);
        command.env("SIMULATOR_MAX_PARALLEL", processors.min(MOST).to_string());
    }
}

/// The simulation `cargo sim ARGS` means, and what is passed to it.
fn simulation(args: &[String]) -> (&str, &[String]) {
    match args.first() {
        Some(name) if name == "--status" || !name.starts_with("--") => (name, &args[1..]),
        _ => (WHOLE, args),
    }
}

/// `cargo sim [NAME] [ARGS]`: run simulation NAME, or that of all of bmux, from the `simulation` workspace (its own
/// workspace, so its simulator features never reach this one), passing ARGS to it.
/// Configuration is simvar's `SIMULATOR_*` environment, which passes through.
///
/// `cargo sim --status [--update]` reports instead how much of bmux the simulations cover, and
/// fails if a crate covers less than `simulation/coverage.txt` records (`--update` writes it).
fn simulate(args: &[String]) -> Result<()> {
    let (name, rest) = simulation(args);
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| error("xtask has no parent directory"))?;
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    if rest.iter().any(|arg| arg == "--coverage") {
        // `cargo sim NAME --coverage [ARGS]`: check the `runs = false` claims of what NAME
        // links against what its runs execute.
        let rest: Vec<String> = rest
            .iter()
            .filter(|arg| *arg != "--coverage")
            .skip_while(|arg| *arg == "--")
            .cloned()
            .collect();
        return sim_coverage::check(&cargo, &root.join("simulation"), name, &rest);
    }
    if rest.iter().any(|arg| arg == "--clock-reads") {
        // `cargo sim NAME --clock-reads [ARGS]`: run NAME with the clock probe loaded, listing
        // the real clock reads its runs make.
        let rest: Vec<String> = rest
            .iter()
            .filter(|arg| *arg != "--clock-reads")
            .skip_while(|arg| *arg == "--")
            .cloned()
            .collect();
        return sim_clock_reads::check(&cargo, &root.join("simulation"), name, &rest);
    }
    let mut command = std::process::Command::new(cargo);
    command
        // In simulation/, so cargo reads simulation/.cargo/config.toml (simulation builds'
        // settings, such as where `getrandom` draws from).
        .current_dir(root.join("simulation"))
        .args(["run", "--release", "--manifest-path"])
        .arg(root.join("simulation").join("Cargo.toml"));
    if name == "--status" {
        command.args(["--package", "sim-check", "--"]).args(args);
    } else if rest.iter().any(|arg| arg == "--check") {
        // `cargo sim NAME --check`: check what NAME links is deterministic (sim-check), rather
        // than running it.
        command.args(["--package", "sim-check", "--", name]);
    } else {
        command
            .args(["--package", name, "--"])
            // `cargo sim pty -- --tui` and `cargo sim pty --tui` mean the same.
            .args(rest.iter().skip_while(|arg| *arg == "--"));
        limit_runs(name, &mut command);
    }
    let status = command
        .status()
        .map_err(|e| error(format!("cannot run cargo: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        std::process::exit(status.code().unwrap_or(1));
    }
}
