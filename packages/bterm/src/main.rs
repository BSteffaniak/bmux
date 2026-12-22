//! Native Bterm executable. Diagnostics remain visible on stderr; no failure is
//! converted into a demo window or an attachment to another runtime.

use std::process::ExitCode;

fn main() -> ExitCode {
    let result = bterm::app::run();
    // Phase events buffered for exit (`BMUX_PHASE_TIMING_MODE=buffered`), latency marks
    // included, reach stderr now.
    bmux_plugin_sdk::perf_telemetry::flush();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bterm: {error:#}");
            ExitCode::FAILURE
        }
    }
}
