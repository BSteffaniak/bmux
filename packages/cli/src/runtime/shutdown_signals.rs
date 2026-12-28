//! The server stops when the system or the user asks its process to end.
//!
//! `SIGTERM` (`systemctl stop`, a logout, a reboot) and `SIGINT` (Ctrl-C on a
//! foreground server) ask for the shutdown that `bmux server stop` asks for,
//! which saves the final snapshot; on Windows the console's control events
//! do. A second signal ends the process at once, and so does a shutdown that
//! takes too long. A server started with `SIGINT` ignored goes on ignoring it.
//!
//! `SIGHUP`, unless ignored as `nohup` does, asks for the shutdown too. It never
//! counts as the second signal, nor makes the next one that: it comes together
//! with `SIGTERM` at a logout.
//!
//! The signals are waited for on a thread and a runtime of their own: neither
//! a busy server nor its runtime's own shutdown keeps the second signal from
//! ending the process.

use super::plugin_runtime::STOP_EVENTS_LIMIT;
use std::future::poll_fn;
use std::io::Write as _;
use std::task::{Context, Poll};
use std::time::Duration;

/// What asks the process to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asks {
    /// `SIGINT` or Ctrl-C.
    Interrupt,
    /// `SIGTERM`, or any other console event.
    Terminate,
    /// `SIGHUP`: the terminal or the login session went away.
    #[cfg_attr(windows, allow(dead_code))] // Windows has no such signal.
    Hangup,
}

/// Polls for the next delivery of one signal.
type Signal = Box<dyn FnMut(&mut Context<'_>) -> Poll<Option<()>>>;

/// Listen for every signal that asks the process to end; must run inside the
/// runtime that then polls them.
fn listen() -> std::io::Result<Vec<(Asks, Signal)>> {
    macro_rules! polled {
        ($asks:ident, $signal:expr) => {{
            let mut signal = $signal?;
            let poll: Signal = Box::new(move |cx| signal.poll_recv(cx));
            (Asks::$asks, poll)
        }};
    }
    #[cfg(unix)]
    {
        use switchy_async::signal::unix::{SignalKind, signal};
        let mut signals = vec![polled!(Terminate, signal(SignalKind::terminate()))];
        if !ignored(SignalKind::interrupt().as_raw_value())? {
            signals.push(polled!(Interrupt, signal(SignalKind::interrupt())));
        }
        if !ignored(SignalKind::hangup().as_raw_value())? {
            signals.push(polled!(Hangup, signal(SignalKind::hangup())));
        }
        Ok(signals)
    }
    #[cfg(windows)]
    {
        use switchy_async::signal::windows;
        Ok(vec![
            polled!(Interrupt, windows::ctrl_c()),
            polled!(Terminate, windows::ctrl_break()),
            polled!(Terminate, windows::ctrl_close()),
            polled!(Terminate, windows::ctrl_logoff()),
            polled!(Terminate, windows::ctrl_shutdown()),
        ])
    }
}

/// Whether this process was started with `signal` ignored, as a script's
/// `bmux server start &` is with `SIGINT`: a Ctrl-C meant for the script is not
/// meant for the server.
#[cfg(all(unix, not(feature = "simulator")))]
fn ignored(signal: i32) -> std::io::Result<bool> {
    let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: without a new action this only writes the current one to `action`.
    if unsafe { libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the successful call initialized it.
    Ok(unsafe { action.assume_init() }.sa_sigaction == libc::SIG_IGN)
}

/// No simulated process is started that way.
#[cfg(all(unix, feature = "simulator"))]
#[expect(clippy::unnecessary_wraps, reason = "as the operating system's")]
const fn ignored(_signal: i32) -> std::io::Result<bool> {
    Ok(false)
}

/// Beyond the bounds a shutdown keeps itself.
const GRACE: Duration = Duration::from_secs(5);

/// How long a shutdown that a signal asked for may take: the events that tell
/// the plugins keep [`STOP_EVENTS_LIMIT`], then the plugins' teardown and the
/// runtime's release each keep [`bmux_plugin_runtime::teardown_timeout`].
/// With the default that is 72 seconds, less than what service managers are
/// told to wait (see `server_autostart`).
fn limit() -> Duration {
    STOP_EVENTS_LIMIT + bmux_plugin_runtime::teardown_timeout() * 2 + GRACE
}

/// Why the process ends without its shutdown having ended it.
#[derive(Debug, PartialEq, Eq)]
enum Forced {
    SecondSignal(Asks),
    TimedOut(Asks),
}

/// What a process ended by the signal exits with.
const fn exit_code(kind: Asks) -> i32 {
    match kind {
        Asks::Interrupt => 128 + 2,
        Asks::Terminate => 128 + 15,
        Asks::Hangup => 128 + 1,
    }
}

/// Ask for a shutdown at the first signal, then wait for a reason to end the
/// process anyway: the second signal other than a hangup, or the time limit.
async fn force_after(
    mut next: impl FnMut(&mut Context<'_>) -> Poll<Asks>,
    request_shutdown: impl FnOnce(Asks),
    limit: Duration,
) -> Forced {
    let first = poll_fn(&mut next).await;
    request_shutdown(first);
    let second = async {
        let mut asked = first != Asks::Hangup;
        loop {
            let kind = poll_fn(&mut next).await;
            if kind == Asks::Hangup {
                continue;
            }
            if asked {
                return kind;
            }
            asked = true;
        }
    };
    switchy_async::select! {
        second = second => Forced::SecondSignal(second),
        () = switchy_async::time::sleep(limit) => Forced::TimedOut(first),
    }
}

/// Poll for the next of any of `signals`.
fn poll_any(signals: &mut [(Asks, Signal)], cx: &mut Context<'_>) -> Poll<Asks> {
    for (asks, poll) in signals {
        if poll(cx) == Poll::Ready(Some(())) {
            return Poll::Ready(*asks);
        }
    }
    Poll::Pending
}

/// Call `request_shutdown` at the first signal that asks this process to end,
/// for as long as the process runs. Signals are handled once this returns.
///
/// # Errors
/// The thread, its runtime or a signal's listener could not be had: signals do
/// what they do to any process.
pub(super) fn watch(request_shutdown: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    let (listening, is_listening) = switchy_thread::sync::mpsc::channel();
    let wait = move || {
        let started = switchy_async::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(std::io::Error::other)
            .and_then(|runtime| {
                let signals = runtime.block_on(async { listen() })?;
                Ok((runtime, signals))
            });
        let (runtime, mut signals) = match started {
            Ok(started) => started,
            Err(error) => {
                let _ = listening.send(Err(error));
                return;
            }
        };
        let _ = listening.send(Ok(()));
        let forced = runtime.block_on(force_after(
            |cx| poll_any(&mut signals, cx),
            |kind| {
                switchy_log::info!(signal = ?kind, "a signal asks the server to stop");
                request_shutdown();
            },
            limit(),
        ));
        let (kind, why) = match forced {
            Forced::SecondSignal(kind) => (
                kind,
                "a second signal ends the server before its shutdown completed".to_owned(),
            ),
            Forced::TimedOut(kind) => (
                kind,
                format!(
                    "the server did not stop within {}s of a signal and ends now",
                    limit().as_secs()
                ),
            ),
        };
        // Not `eprintln`, which panics when the terminal is gone.
        let _ = writeln!(switchy_process::stderr(), "bmux: {why}");
        switchy_process::exit(exit_code(kind));
    };
    switchy_thread::thread::Builder::new()
        .name("bmux-signals".into())
        .spawn(wait)?;
    is_listening
        .recv()
        .unwrap_or_else(|_| Err(std::io::Error::other("the signal thread died")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `force_after` does with `signals`, and which one asked for the
    /// shutdown.
    async fn run(signals: &[Asks], limit: Duration) -> (Forced, Option<Asks>) {
        let mut signals = signals.iter().copied();
        let mut asked = None;
        let forced = force_after(
            |_| signals.next().map_or(Poll::Pending, Poll::Ready),
            |kind| asked = Some(kind),
            limit,
        )
        .await;
        (forced, asked)
    }

    #[switchy_async::test]
    async fn the_first_signal_asks_and_the_second_forces() {
        assert_eq!(
            run(&[Asks::Terminate, Asks::Interrupt], Duration::from_hours(1)).await,
            (Forced::SecondSignal(Asks::Interrupt), Some(Asks::Terminate))
        );
        assert_eq!(exit_code(Asks::Interrupt), 130);
    }

    #[switchy_async::test]
    async fn a_hangup_asks_but_is_never_one_of_two_signals() {
        use Asks::{Hangup, Interrupt, Terminate};
        let long = Duration::from_hours(1);
        let short = Duration::from_millis(1);
        for (signals, limit, forced) in [
            (
                &[Hangup, Terminate, Hangup][..],
                short,
                Forced::TimedOut(Hangup),
            ),
            (
                &[Terminate, Hangup, Hangup],
                short,
                Forced::TimedOut(Terminate),
            ),
            (
                &[Terminate, Hangup, Interrupt],
                long,
                Forced::SecondSignal(Interrupt),
            ),
            (
                &[Hangup, Terminate, Interrupt],
                long,
                Forced::SecondSignal(Interrupt),
            ),
        ] {
            assert_eq!(run(signals, limit).await, (forced, Some(signals[0])));
        }
        assert_eq!(exit_code(Hangup), 129);
    }

    #[switchy_async::test]
    async fn a_shutdown_that_takes_too_long_is_forced() {
        assert_eq!(
            run(&[Asks::Terminate], Duration::from_millis(1)).await,
            (Forced::TimedOut(Asks::Terminate), Some(Asks::Terminate))
        );
        assert_eq!(exit_code(Asks::Terminate), 143);
    }
}
