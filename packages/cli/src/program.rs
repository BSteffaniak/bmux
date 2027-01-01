//! The `bmux` program: what its executable runs, and what a simulated machine runs as `bmux`.

/// Most threads the primary runtime runs blocking work on at once (Tokio's
/// default is 512). Blocking jobs are short (PTY writes, file IO, joins at pane
/// exit); past this many, further jobs queue instead of each holding a thread
/// and its stack. Each pane serializes its own input writes, so one stuck pane
/// holds at most a thread or two.
const MAX_BLOCKING_THREADS: u16 = 128;

/// Configure the primary multi-thread async runtime with identifiable worker
/// thread names (`bmux-rt`).
///
/// This function is the single runtime-construction hook point for process-wide
/// executor tuning (such as worker thread priority elevation or thread pool
/// sizing).
fn build_primary_runtime() -> Result<switchy_async::runtime::Runtime, switchy_async::Error> {
    let mut builder = switchy_async::runtime::Builder::new_multi_thread();
    builder
        .thread_name("bmux-rt")
        .max_blocking_threads(MAX_BLOCKING_THREADS)
        .enable_all();
    builder.build()
}

/// Run the program with the process's arguments, and return its exit code.
#[must_use]
pub fn main() -> u8 {
    // Match #[switchy_async::main]'s default multi-thread runtime configuration, but own
    // its actual lifetime explicitly rather than just retaining borrowed Handles.
    let runtime = match build_primary_runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            switchy_process::eprintln!("bmux runtime error: {error}");
            return 1;
        }
    };
    let driver = match crate::runtime_owner::RuntimeDriver::new(runtime) {
        Ok(driver) => driver,
        Err(error) => {
            switchy_process::eprintln!("bmux runtime owner error: {error}");
            return 1;
        }
    };
    let owner = driver.owner();
    let result = owner.handle().block_on(async {
        if switchy_env::var_os("BMUX_DIAG_STARTUP_FUTURES").is_some() {
            switchy_process::eprintln!("startup.future main.first_poll");
        }
        crate::run_cli_with_runtime(owner.clone()).await
    });
    drop(owner);
    let exit_code = match result {
        Ok(code) => code,
        Err(error) => {
            // Errors can carry text a remote host or relay chose.
            switchy_process::eprintln!(
                "bmux error: {}",
                bmux_cli_output::printable(&format!("{error:#}"))
            );
            1
        }
    };
    bmux_plugin_sdk::perf_telemetry::flush();
    let stopped = driver.shutdown();
    // No simulated program loads a library.
    #[cfg(not(feature = "simulator"))]
    bmux_plugin::remove_private_plugin_images();
    // A plugin the stop already reported as left behind is not told twice.
    if let Err(error) = stopped
        && !bmux_plugin_runtime::shutdown_given_up()
    {
        // Bounded: retained owners are named and abandoned (never unloaded);
        // the process exits non-zero instead of hanging.
        switchy_process::eprintln!("bmux primary runtime shutdown failed: {error}");
        return 1;
    }
    exit_code
}
