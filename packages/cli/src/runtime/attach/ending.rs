//! A signal that asks the attached client to end gives the terminal back first.
//!
//! `SIGTERM` and `SIGHUP` (on Windows the console's close, logoff, shutdown and break events) end
//! the terminal's input: the attachment stops as it does on a detach, which restores every mode of
//! the terminal, and the process ends with the signal's status. An attachment that is waiting for
//! something else is cancelled after [`PATIENCE`], which restores the terminal too. The signals are
//! waited for on a thread of their own, so a terminal that takes no output keeps the process alive
//! no longer than [`LIMIT`].

use super::super::shutdown_signals;
use super::runtime::AttachRunOutcome;
use super::state::AttachExitReason;
use bmux_error::Result;
use bmux_plugin_runtime::run_shared::RunShared;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use switchy_async::sync::Notify;
use switchy_thread::sync::Arc;
use switchy_thread::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

/// How long an attachment may take to stop by itself.
const PATIENCE: Duration = Duration::from_millis(500);
/// How long the process may take to end after the signal.
const LIMIT: Duration = Duration::from_secs(2);

/// Whether the process was asked to end, and how.
#[derive(Default)]
pub struct Asked {
    /// The status to end with; zero while nothing asked.
    status: AtomicU8,
    changed: Notify,
    attached: AtomicUsize,
    listening: AtomicBool,
}

impl Asked {
    fn ask(&self, status: u8) {
        let _ = self
            .status
            .compare_exchange(0, status, Ordering::SeqCst, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    /// The status to end with, once asked.
    pub fn status(&self) -> Option<u8> {
        Some(self.status.load(Ordering::SeqCst)).filter(|status| *status != 0)
    }

    /// Returns once the process was asked to end.
    pub async fn wait(&self) {
        let asked = self.changed.notified();
        switchy_async::pin!(asked);
        // Registered before looking, so that no request falls in between.
        asked.as_mut().enable();
        if self.status().is_none() {
            asked.await;
        }
    }
}

struct Attached<'a>(&'a Asked);

impl<'a> Attached<'a> {
    fn new(asked: &'a Asked) -> Self {
        asked.attached.fetch_add(1, Ordering::SeqCst);
        Self(asked)
    }
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        self.0.attached.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What the signals to this process ask, listening from the first call on.
pub fn asked() -> Arc<Asked> {
    // simulation-safe: one per run
    static ASKED: RunShared<Arc<Asked>> = RunShared::new(Arc::default);
    let asked = ASKED.with(Arc::clone);
    // Not while the value is made: that locks every such value of a simulated process, and
    // starting to listen waits for another thread, which may want one.
    if !asked.listening.swap(true, Ordering::SeqCst) {
        listen(&asked);
    }
    asked
}

fn listen(asked: &Arc<Asked>) {
    let request = {
        let asked = Arc::clone(asked);
        move |status| {
            if asked.attached.load(Ordering::SeqCst) == 0 {
                // The terminal is not ours: end as any process does.
                switchy_process::exit(i32::from(status));
            }
            asked.ask(status);
        }
    };
    if let Err(error) = shutdown_signals::watch_client(request, LIMIT) {
        switchy_log::warn!("a signal will end the client without restoring its terminal: {error}");
    }
}

/// Run `screen`, which owns the process's terminal and restores it when it is dropped, until it
/// ends or the process is asked to.
///
/// # Errors
/// The status to end the process with, once it was asked to.
pub async fn or_asked<F: Future>(asked: &Asked, screen: F) -> std::result::Result<F::Output, u8> {
    let _attached = Attached::new(asked);
    switchy_async::select! {
        ended = screen => Ok(ended),
        () = asked.wait() => Err(asked.status().unwrap_or(1)),
    }
}

/// Run `attach`, which owns the process's terminal and restores it when it ends or is dropped,
/// until it ends or the process is asked to.
///
/// # Errors
/// Returns the attachment's error, unless the process was asked to end.
pub async fn until_asked<F>(asked: &Asked, mut attach: Pin<Box<F>>) -> Result<AttachRunOutcome>
where
    F: Future<Output = Result<AttachRunOutcome>>,
{
    let _attached = Attached::new(asked);
    let ended = switchy_async::select! {
        ended = &mut attach => Some(ended),
        () = async {
            asked.wait().await;
            switchy_async::time::sleep(PATIENCE).await;
        } => None,
    };
    drop(attach);
    let signalled = asked.status().map(|status_code| AttachRunOutcome {
        status_code,
        exit_reason: AttachExitReason::Detached,
        resume: None,
        attached_session_id: None,
    });
    match (signalled, ended) {
        (Some(outcome), _) => Ok(outcome),
        (None, Some(ended)) => ended,
        (None, None) => unreachable!("only a request cancels the attachment"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome() -> AttachRunOutcome {
        AttachRunOutcome {
            status_code: 0,
            exit_reason: AttachExitReason::Quit,
            resume: None,
            attached_session_id: None,
        }
    }

    #[switchy_async::test]
    async fn an_attachment_that_is_left_alone_ends_as_it_does() {
        let asked = Asked::default();
        let ended = until_asked(&asked, Box::pin(async { Ok(outcome()) }))
            .await
            .unwrap();
        assert_eq!(
            (ended.status_code, ended.exit_reason),
            (0, AttachExitReason::Quit)
        );
        assert_eq!(asked.attached.load(Ordering::SeqCst), 0);
    }

    #[switchy_async::test]
    async fn a_request_ends_input_and_gives_the_status_also_if_the_ending_fails() {
        for fails in [false, true] {
            let asked = Asked::default();
            asked.ask(143);
            asked.ask(129);
            let attach = async {
                asked.wait().await;
                if fails {
                    bmux_error::bail!("the terminal is gone")
                }
                Ok(outcome())
            };
            assert_eq!(
                until_asked(&asked, Box::pin(attach))
                    .await
                    .unwrap()
                    .status_code,
                143
            );
        }
    }

    #[switchy_async::test]
    async fn an_attachment_that_does_not_stop_is_dropped() {
        struct Restores<'a>(&'a AtomicU8);
        impl Drop for Restores<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let (asked, restored) = (Asked::default(), AtomicU8::new(0));
        let attach = async {
            let _restores = Restores(&restored);
            asked.ask(129);
            std::future::pending::<Result<AttachRunOutcome>>().await
        };
        assert_eq!(
            until_asked(&asked, Box::pin(attach))
                .await
                .unwrap()
                .status_code,
            129
        );
        assert_eq!(restored.load(Ordering::SeqCst), 1);
    }
}
