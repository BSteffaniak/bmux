#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::process::ExitCode;

/// Configure the primary multi-thread async runtime with identifiable worker
/// thread names (`bmux-rt`).
///
/// This function is the single runtime-construction hook point for process-wide
/// executor tuning (such as worker thread priority elevation or thread pool
/// sizing).
fn build_primary_runtime() -> Result<switchy_async::runtime::Runtime, switchy_async::Error> {
    let mut builder = switchy_async::runtime::Builder::new_multi_thread();
    builder.thread_name("bmux-rt").enable_all();
    builder.build()
}

fn main() -> ExitCode {
    // Match #[switchy_async::main]'s default multi-thread runtime configuration, but own
    // its actual lifetime explicitly rather than just retaining borrowed Handles.
    let runtime = match build_primary_runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("bmux runtime error: {error}");
            return ExitCode::from(1);
        }
    };
    let driver = match bmux_cli::runtime_owner::RuntimeDriver::new(runtime) {
        Ok(driver) => driver,
        Err(error) => {
            eprintln!("bmux runtime owner error: {error}");
            return ExitCode::from(1);
        }
    };
    let owner = driver.owner();
    let result = owner.handle().block_on(async {
        if std::env::var_os("BMUX_DIAG_STARTUP_FUTURES").is_some() {
            eprintln!("startup.future main.first_poll");
        }
        bmux_cli::run_cli_with_runtime(owner.clone()).await
    });
    drop(owner);
    let exit_code = match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            // Errors can carry text a remote host or relay chose.
            eprintln!(
                "bmux error: {}",
                bmux_cli_output::printable(&format!("{error:#}"))
            );
            ExitCode::from(1)
        }
    };
    bmux_plugin_sdk::perf_telemetry::flush();
    if let Err(error) = driver.shutdown() {
        // Bounded: retained owners are named and abandoned (never unloaded);
        // the process exits non-zero instead of hanging.
        eprintln!("bmux primary runtime shutdown failed: {error}");
        return ExitCode::from(1);
    }
    exit_code
}
