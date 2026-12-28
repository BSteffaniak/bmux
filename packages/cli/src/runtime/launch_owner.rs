//! A server that belongs to another process and ends with it.
//!
//! `bmux drive start --owner-pid` starts its private server this way, so that a
//! test or agent that is killed, and cannot stop the server itself, leaves none
//! running.

use std::time::Duration;

use bmux_error::{Context as _, Result};

use super::server_runtime::ProcessObservation;

/// Names the owner. Set only by whoever starts the server.
const OWNER_VARIABLE: &str = "BMUX_SERVER_OWNER_PID";
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The process this server belongs to, if it was started for one. Observed
/// from here on: another process that gets its number later is not it.
pub(super) fn capture() -> Result<Option<ProcessObservation>> {
    let Some(pid) = switchy_env::var_os(OWNER_VARIABLE) else {
        return Ok(None);
    };
    let pid = pid
        .to_str()
        .and_then(|pid| pid.parse().ok())
        .with_context(|| format!("{OWNER_VARIABLE} is not a process id"))?;
    ProcessObservation::open(pid)
        .with_context(|| format!("cannot observe this server's owner, process {pid}"))
        .map(Some)
}

/// Resolves once the owner has exited; never without one.
pub(super) async fn exited(owner: Option<ProcessObservation>) {
    let Some(owner) = owner else {
        return std::future::pending().await;
    };
    loop {
        match owner.exited() {
            Ok(true) => return,
            Ok(false) => switchy_async::time::sleep(POLL_INTERVAL).await,
            Err(error) => {
                switchy_log::warn!(%error, "this server's owner is no longer observed");
                return std::future::pending().await;
            }
        }
    }
}
