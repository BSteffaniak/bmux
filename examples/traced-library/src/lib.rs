#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

//! A library a plugin links, written against the `log` and `tracing` crates
//! rather than `switchy_log`: its records reach the host's logger in both
//! packaging modes (see `rt::log` in `bmux_plugin_runtime`).

/// The target of this library's records.
pub const TARGET: &str = "bmux_example_traced_library";

/// Do one unit of traced work: a `tracing` span carrying `job`, and inside
/// it a `tracing` event and a `log` record, each with a filtered-out
/// `trace` twin.
pub fn traced_work(job: u64) {
    let span = tracing::info_span!("traced.work", job, status = tracing::field::Empty);
    let _entered = span.enter();
    tracing::info!(stage = "inside", "traced.tracing");
    tracing::trace!(stage = "inside", "traced.tracing.verbose");
    log::info!("traced.log job={job}");
    log::trace!("traced.log.verbose job={job}");
    span.record("status", "done");
}
