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
//!
//! An attached client gives its terminal back in the same way, within a limit
//! of its own ([`watch_client`]).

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

/// Listen for every `wanted` signal that asks the process to end; must run
/// inside the runtime that then polls them.
fn listen(wanted: impl Fn(Asks) -> bool) -> std::io::Result<Vec<(Asks, Signal)>> {
    let mut signals = Vec::new();
    macro_rules! polled {
        ($asks:ident, $signal:expr) => {
            if wanted(Asks::$asks) {
                let mut signal = $signal?;
                let poll: Signal = Box::new(move |cx| signal.poll_recv(cx));
                signals.push((Asks::$asks, poll));
            }
        };
    }
    #[cfg(unix)]
    {
        use bmux_plugin_runtime::rt::signal::{SignalKind as Kind, ignored};
        use switchy_async::signal::unix::{SignalKind, signal};
        polled!(Terminate, signal(SignalKind::terminate()));
        if !ignored(Kind::Interrupt)? {
            polled!(Interrupt, signal(SignalKind::interrupt()));
        }
        if !ignored(Kind::Hangup)? {
            polled!(Hangup, signal(SignalKind::hangup()));
        }
    }
    #[cfg(windows)]
    {
        use switchy_async::signal::windows;
        polled!(Interrupt, windows::ctrl_c());
        polled!(Terminate, windows::ctrl_break());
        polled!(Terminate, windows::ctrl_close());
        polled!(Terminate, windows::ctrl_logoff());
        polled!(Terminate, windows::ctrl_shutdown());
    }
    Ok(signals)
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
const fn exit_code(kind: Asks) -> u8 {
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
    let request = move |kind| {
        switchy_log::info!(signal = ?kind, "a signal asks the server to stop");
        request_shutdown();
    };
    watch_for(
        |_| true,
        request,
        limit(),
        |forced| {
            let why = match forced {
                Forced::SecondSignal(_) => {
                    "a second signal ends the server before its shutdown completed".to_owned()
                }
                Forced::TimedOut(_) => format!(
                    "the server did not stop within {}s of a signal and ends now",
                    limit().as_secs()
                ),
            };
            // Not `eprintln`, which panics when the terminal is gone.
            let _ = writeln!(switchy_process::stderr(), "bmux: {why}");
        },
    )
}

/// Call `request_end` with the status to end with at the first signal that asks an attached
/// client to end, and end the process anyway at the second or after `limit`. An interrupt is not
/// one of them: a terminal that is attached to delivers Ctrl-C as a key.
///
/// # Errors
/// As [`watch`].
pub(super) fn watch_client(
    request_end: impl FnOnce(u8) + Send + 'static,
    limit: Duration,
) -> std::io::Result<()> {
    watch_for(
        |kind| kind != Asks::Interrupt,
        move |kind| request_end(exit_code(kind)),
        limit,
        // Says nothing: writing to a terminal that takes no output would wait for ever.
        |_| {},
    )
}

fn watch_for(
    wanted: impl Fn(Asks) -> bool + Send + 'static,
    request: impl FnOnce(Asks) + Send + 'static,
    limit: Duration,
    say: impl FnOnce(&Forced) + Send + 'static,
) -> std::io::Result<()> {
    let (listening, is_listening) = switchy_thread::sync::mpsc::channel();
    let wait = move || {
        let started = switchy_async::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(std::io::Error::other)
            .and_then(|runtime| {
                let signals = runtime.block_on(async { listen(wanted) })?;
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
        let forced = runtime.block_on(force_after(|cx| poll_any(&mut signals, cx), request, limit));
        say(&forced);
        let (Forced::SecondSignal(kind) | Forced::TimedOut(kind)) = forced;
        switchy_process::exit(i32::from(exit_code(kind)));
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
