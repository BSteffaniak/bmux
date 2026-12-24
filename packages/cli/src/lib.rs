#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Command-line interface for bmux terminal multiplexer
//!
//! This package provides the command-line interface functionality for bmux.

mod connection;
mod pane_runtime_client;
mod runtime;
pub mod runtime_owner;
pub(crate) use bmux_sandbox_meta as sandbox_meta;
#[cfg(feature = "docs-test")]
pub use runtime::bundled_cli_command_for_docs;

pub mod application_execution;
pub mod attach;
pub mod input;

/// Playbook system for headless scripted bmux execution.
#[cfg(feature = "playbook-host")]
pub mod playbook;

/// Run with the actual selected primary runtime owner. The caller must keep its
/// driver alive and join it outside asynchronous execution after this returns.
/// # Errors
/// Returns CLI startup/execution errors. Plugin admission requires this owner;
/// a borrowed runtime handle alone cannot establish lifetime authority.
pub async fn run_cli_with_runtime(owner: runtime_owner::RuntimeOwner) -> bmux_error::Result<u8> {
    if let Some(code) = run_pre_runtime_mode()? {
        return Ok(code);
    }
    // The owner is carried explicitly into every selected command state;
    // nothing rediscovers it from task-local or thread-local context.
    Box::pin(runtime::run(Some(owner))).await
}

/// Run under an externally owned runtime without asserting ownership of it.
///
/// Built-in baseline operations remain available. Selected plugin execution
/// requires [`run_cli_with_runtime`] and fails explicitly without an owner.
/// # Errors
/// Returns parsing, execution, startup, or missing runtime-ownership errors.
pub async fn run_cli() -> bmux_error::Result<u8> {
    if let Some(code) = run_pre_runtime_mode()? {
        return Ok(code);
    }
    runtime::startup_future_marker("run_cli.first_poll", 0);
    Box::pin(runtime::run(None)).await
}

/// Private executable modes that must bypass config loading, plugin admission
/// and daemon startup. Every public entrypoint dispatches them identically:
/// nested-shell lifecycle callbacks re-execute this binary and fail closed if
/// ordinary CLI parsing receives their private arguments.
#[cfg_attr(
    not(any(
        feature = "bench",
        feature = "js",
        all(unix, feature = "bundled-plugin-application-resurrection")
    )),
    expect(
        clippy::unnecessary_wraps,
        clippy::missing_const_for_fn,
        reason = "every private mode is feature-gated"
    )
)]
fn run_pre_runtime_mode() -> bmux_error::Result<Option<u8>> {
    #[cfg(feature = "js")]
    if let Some(arguments) = subcommand_arguments(std::env::args_os(), "js") {
        return Ok(Some(bmux_js_cli::run_from(arguments)));
    }
    #[cfg(feature = "bench")]
    if let Some(arguments) = subcommand_arguments(std::env::args_os(), "bench") {
        return bmux_bench_cli::run_from(arguments)
            .map(Some)
            .map_err(bmux_error::Error::msg);
    }
    #[cfg(all(unix, feature = "bundled-plugin-application-resurrection"))]
    if let Some(code) =
        bmux_application_resurrection_plugin::shell::try_run().map_err(bmux_error::Error::msg)?
    {
        return Ok(Some(code));
    }
    Ok(None)
}

/// The arguments of `bmux NAME ...` with `bmux NAME` as the program, when that is what runs.
/// These subcommands are frontends of their own: independent of config loading, plugin scanning,
/// endpoint selection and daemon startup, which is why nothing may come before their name.
#[cfg(any(feature = "bench", feature = "js"))]
fn subcommand_arguments(
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
    name: &str,
) -> Option<Vec<std::ffi::OsString>> {
    let mut arguments = arguments.into_iter();
    let _program = arguments.next()?;
    if arguments.next()?.as_os_str() != name {
        return None;
    }
    Some(
        std::iter::once(std::ffi::OsString::from(format!("bmux {name}")))
            .chain(arguments)
            .collect(),
    )
}

#[cfg(all(test, any(feature = "bench", feature = "js")))]
mod subcommand_tests {
    use super::subcommand_arguments;

    #[test]
    fn delegates_only_the_explicit_subcommand() {
        let args = |values: &[&str]| {
            values
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            subcommand_arguments(
                args(&["bmux", "bench", "run", "--profile", "quick"]),
                "bench"
            ),
            Some(args(&["bmux bench", "run", "--profile", "quick"]))
        );
        for other in [
            &["bmux", "attach", "js"][..],
            &["bmux", "--config", "js"],
            &["bmux", "bench"],
            &["bmux"],
        ] {
            assert!(subcommand_arguments(args(other), "js").is_none());
        }
    }
}
