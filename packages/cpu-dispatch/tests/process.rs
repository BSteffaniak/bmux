//! Process-wide choices, each in a process of its own: they are made once.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::process::Command;

use bmux_cpu_dispatch::{
    ENV_VAR, Limit, Source, Tier, Tiers, active, dispatch, selection, set_process_limit, tier_name,
    with_limit,
};

/// Builds that never ask the CPU.
const FIXED: bool = cfg!(any(feature = "force-portable", feature = "simulator"));

dispatch! {
    tiers: [Avx2Fma, Neon];
    fn kernel(value: f64) -> f64 {
        value.mul_add(3.0, 1.0)
    }
}

/// Run the ignored test `child` in a new process with [`ENV_VAR`] as given.
fn run(child: &str, environment: Option<&str>) {
    let executable = std::env::current_exe().unwrap();
    // Under emulation (`nix develop .#aarch64`) the emulator starts it, as cargo started this.
    let mut command = match std::env::var("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUNNER") {
        Ok(runner) if cfg!(all(target_arch = "aarch64", target_env = "musl")) => {
            let mut words = runner.split_whitespace();
            let mut command = Command::new(words.next().unwrap());
            command.args(words).arg(executable);
            command
        }
        _ => Command::new(executable),
    };
    command.args(["--exact", child, "--ignored", "--nocapture"]);
    match environment {
        Some(value) => command.env(ENV_VAR, value),
        None => command.env_remove(ENV_VAR),
    };
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{child} with {environment:?}: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn the_environment_forces_portable() {
    run("child_is_portable", Some("portable"));
    run("child_is_portable", Some("off"));
}

#[test]
#[ignore = "run by the_environment_forces_portable"]
fn child_is_portable() {
    // Neither the host nor a scope lifts it.
    assert_eq!(set_process_limit(Limit::Auto), Ok(()));
    assert_eq!(active(), Tiers::PORTABLE);
    assert_eq!(with_limit(Limit::Auto, active), Tiers::PORTABLE);
    assert_eq!(tier_name(), "portable");
    let expected = if FIXED {
        Source::Build
    } else {
        Source::Environment
    };
    assert_eq!(selection().source, expected);
}

#[test]
fn an_unknown_environment_value_changes_nothing() {
    run("child_ignores_the_environment", Some("avx9"));
}

#[test]
#[ignore = "run by an_unknown_environment_value_changes_nothing"]
fn child_ignores_the_environment() {
    let selection = selection();
    assert_eq!(selection.tiers, selection.detected);
    if !FIXED {
        assert_eq!(selection.source, Source::Detected);
        assert_eq!(selection.ignored_environment.as_deref(), Some("avx9"));
    }
}

#[test]
fn a_process_limit_is_set_once_before_the_first_kernel() {
    run("child_limits_itself", None);
    run("child_limits_itself_too_late", None);
}

#[test]
#[ignore = "run by a_process_limit_is_set_once_before_the_first_kernel"]
fn child_limits_itself() {
    assert_eq!(set_process_limit(Limit::OFF), Ok(()));
    assert_eq!(set_process_limit(Limit::OFF), Ok(()));
    assert_eq!(tier_name(), "portable");
    assert_eq!(selection().limit, Limit::OFF);
    // A scope may still use more: a consumer's own setting overrides the process's.
    assert_eq!(with_limit(Limit::Auto, active), selection().detected);
    if selection().detected != Tiers::PORTABLE {
        assert!(set_process_limit(Limit::Auto).is_err());
    }
    assert_eq!(active(), Tiers::PORTABLE);
}

#[test]
#[ignore = "run by a_process_limit_is_set_once_before_the_first_kernel"]
fn child_limits_itself_too_late() {
    assert_eq!(kernel(2.0).to_bits(), 7.0_f64.to_bits());
    let before = active();
    let limited = set_process_limit(Limit::OFF);
    assert_eq!(limited.is_err(), before != Tiers::PORTABLE);
    assert_eq!(active(), before);
    // Asking for what is already used is no error.
    assert_eq!(set_process_limit(Limit::Auto), Ok(()));
}

#[test]
fn forced_builds_are_portable() {
    if FIXED {
        assert_eq!(selection().tiers, Tiers::PORTABLE);
        assert_eq!(selection().detected.best(), Tier::Portable);
        assert_eq!(selection().source, Source::Build);
    }
}
