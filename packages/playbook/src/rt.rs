//! The async runtime the playbook engine runs on.
//!
//! The engine is linked into bmux and into the playbook plugin's dynamic
//! library, whose image has no runtime of its own. Timers, tasks, signals and
//! blocking input therefore go through plug-rt, which is the image's own
//! runtime everywhere but in a dynamic library. Nothing else in this crate
//! names a runtime API.
use std::time::Instant;

pub(crate) use bmux_plugin_sdk::rt::JoinHandle;
pub(crate) use bmux_plugin_sdk::rt::linked::spawn;
pub(crate) use bmux_plugin_sdk::rt::signal::ctrl_c;
pub(crate) use bmux_plugin_sdk::rt::time::{sleep, timeout};

/// The runtime's instant for `deadline`.
fn at(deadline: Instant) -> bmux_plugin_sdk::rt::time::Instant {
    bmux_plugin_sdk::rt::time::Instant::now() + deadline.saturating_duration_since(Instant::now())
}

/// Sleep until `deadline`.
pub(crate) fn sleep_until(deadline: Instant) -> bmux_plugin_sdk::rt::time::Sleep {
    bmux_plugin_sdk::rt::time::sleep_until(at(deadline))
}

/// Give up on `future` at `deadline`.
pub(crate) fn timeout_at<F: IntoFuture>(
    deadline: Instant,
    future: F,
) -> bmux_plugin_sdk::rt::time::Timeout<F::IntoFuture> {
    bmux_plugin_sdk::rt::time::timeout_at(at(deadline), future)
}

/// The next line of standard input, `None` once it ended.
pub(crate) async fn stdin_line() -> std::io::Result<Option<String>> {
    bmux_plugin_sdk::rt::linked::spawn_blocking(|| {
        let mut line = String::new();
        let read = std::io::stdin().read_line(&mut line)?;
        Ok((read > 0).then_some(line))
    })
    .await
    .map_err(std::io::Error::other)?
}
