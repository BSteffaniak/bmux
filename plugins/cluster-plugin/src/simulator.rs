//! What a simulation reads off this machine's screen.

use bmux_plugin_runtime::run_shared::RunShared;
use switchy_thread::sync::{Mutex, PoisonError};

// simulation-safe: one per process
static INVITES: RunShared<Mutex<Vec<String>>> = RunShared::new(Mutex::default);

/// `cluster invite` printed `invite`.
pub(crate) fn printed(invite: &str) {
    INVITES
        .get()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(invite.to_owned());
}

/// The invites this process printed that were not taken yet, oldest first.
#[must_use]
pub fn take_invites() -> Vec<String> {
    std::mem::take(&mut INVITES.get().lock().unwrap_or_else(PoisonError::into_inner))
}
