//! Reconnecting an attachment in place.
//!
//! When the connection to the server is lost, the attach client keeps the
//! terminal in attach mode, keeps the last frame on screen under a
//! [`ConnectionBanner::Reconnecting`] banner, and reconnects with backoff
//! ([`reconnect_in_place`]) through the connector the attachment was started
//! with ([`AttachReconnect`]). Each attempt connects, then re-admits the
//! attachment (the caller's `reattach`); the attach loop then re-registers
//! what it holds with the server and rehydrates the view.

use super::connection_banner::{BannerAction, BannerPresses, ConnectionBanner};
use super::state::AttachExitReason;
use crate::runtime::KernelClientFactory;
use bmux_client::BmuxClient;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use switchy_async::time::Instant;

pub use bmux_client::reconnect::{ReconnectBackoff, jitter_seed};

/// One reconnect attempt, as its connector sees it.
#[derive(Clone, Copy, Debug)]
pub struct AttachReconnectAttempt {
    /// Attempts since the connection was lost, this one included.
    pub number: u32,
    /// How long the connection has been lost.
    pub outage: Duration,
    /// How long this attempt waited before connecting.
    pub backoff: Duration,
    /// The server said it was stopping before the connection dropped: a
    /// connector that could start a server only waits for one.
    pub server_stopped: bool,
}

/// Marks a connector failure where the host itself refused this device
/// (revoked, never paired; attach it with `error.context(ReconnectRefused)`).
/// Reconnecting goes on (pairing the device again from elsewhere resumes the
/// attachment); the banner says why the attempts fail.
#[derive(Clone, Copy, Debug)]
pub struct ReconnectRefused;

impl std::fmt::Display for ReconnectRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the host refuses this device")
    }
}

/// A connector's connect failure as the reconnect loop sees it: marked
/// [`ReconnectRefused`] when the host refused this device itself (the
/// saved-host connector reports a revoked or unpaired device as an I/O
/// `PermissionDenied`).
#[must_use]
pub fn connector_connect_error(error: bmux_client::ClientError) -> bmux_error::Error {
    let refused = matches!(
        &error,
        bmux_client::ClientError::Transport(bmux_ipc::transport::IpcTransportError::Io(io))
            if io.kind() == std::io::ErrorKind::PermissionDenied
    );
    let error = crate::connection::map_client_connect_error(error);
    if refused {
        error.context(ReconnectRefused)
    } else {
        error
    }
}

/// A new connection for the attachment.
pub struct AttachConnection {
    pub client: BmuxClient,
    /// The kernel client factory for this connection, when the attachment's
    /// plugin commands need one bound to it (otherwise the old one is kept).
    pub kernel_client_factory: Option<KernelClientFactory>,
}

impl From<BmuxClient> for AttachConnection {
    fn from(client: BmuxClient) -> Self {
        Self {
            client,
            kernel_client_factory: None,
        }
    }
}

pub type AttachConnectFuture =
    Pin<Box<dyn Future<Output = bmux_error::Result<AttachConnection>> + Send>>;
type AttachConnector = Arc<dyn Fn(AttachReconnectAttempt) -> AttachConnectFuture + Send + Sync>;

/// Marks a connector failure where no server runs because the last one was
/// stopped on purpose (attach it with `error.context(ServerStopped)`): the
/// connector starts none.
#[derive(Clone, Copy, Debug)]
pub struct ServerStopped;

impl std::fmt::Display for ServerStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server was stopped on purpose")
    }
}

/// When reconnect attempts run. They never run out: reconnecting ends only
/// when the attachment is back, it cannot come back, the server was stopped
/// ([`Self::ends_when_stopped`]), or the user leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub backoff: ReconnectBackoff,
    /// The other side asked to wait this long before the first attempt
    /// (instead of the first backoff).
    pub first_delay: Option<Duration>,
    /// How many attempts in a row must find the attachment over (its session
    /// gone, or no attempt able to succeed) before it ends: a server that has
    /// just come back may answer before it has restored its sessions, so one
    /// answer is not proof.
    pub gone_confirmations: u32,
    /// Once the server was stopped on purpose, how long after the connection
    /// was lost the attachment ends unless a server runs again (`None`: it
    /// waits until the user quits).
    pub ends_when_stopped: Option<Duration>,
}

impl ReconnectPolicy {
    /// Attempts until the user quits, on the attach backoff.
    pub const UNTIL_QUIT: Self = Self {
        backoff: ReconnectBackoff::INTERACTIVE,
        first_delay: None,
        gone_confirmations: bmux_client::reconnect::GONE_CONFIRMATIONS,
        ends_when_stopped: None,
    };

    fn delay(&self, attempt: u32, seed: u64) -> Duration {
        match self.first_delay {
            Some(delay) if attempt == 1 => delay,
            _ => self.backoff.delay(attempt, seed),
        }
    }
}

/// How an attachment reconnects after its connection is lost: the same
/// connection path it was started with.
#[derive(Clone)]
pub struct AttachReconnect {
    connect: AttachConnector,
    policy: ReconnectPolicy,
}

impl AttachReconnect {
    /// Reconnect with `connect`, until the user quits.
    pub fn new<F, Fut>(connect: F) -> Self
    where
        F: Fn(AttachReconnectAttempt) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = bmux_error::Result<AttachConnection>> + Send + 'static,
    {
        Self {
            connect: Arc::new(move |attempt| Box::pin(connect(attempt))),
            policy: ReconnectPolicy::UNTIL_QUIT,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub const fn with_policy(mut self, policy: ReconnectPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// End the attachment `limit` after the connection was lost when the
    /// server was stopped on purpose and none runs again.
    #[must_use]
    pub const fn ending_when_stopped(mut self, limit: Duration) -> Self {
        self.policy.ends_when_stopped = Some(limit);
        self
    }

    #[must_use]
    pub const fn policy(&self) -> &ReconnectPolicy {
        &self.policy
    }

    /// Connect for `attempt`.
    pub fn connect(&self, attempt: AttachReconnectAttempt) -> AttachConnectFuture {
        (self.connect)(attempt)
    }
}

pub type ProviderReopenFuture =
    Pin<Box<dyn Future<Output = bmux_error::Result<Box<dyn bmux_client::AttachSession>>> + Send>>;
type ProviderReopener = Arc<
    dyn Fn(AttachReconnectAttempt, Option<bmux_client::AttachResumeState>) -> ProviderReopenFuture
        + Send
        + Sync,
>;

/// How a native provider attachment reopens its provider after the
/// connection to it is lost: from the view it validated so far, when it can
/// resume (`Some`), else fresh.
#[derive(Clone)]
pub struct ProviderReopen {
    open: ProviderReopener,
    policy: ReconnectPolicy,
}

impl ProviderReopen {
    pub fn new<F, Fut>(open: F) -> Self
    where
        F: Fn(AttachReconnectAttempt, Option<bmux_client::AttachResumeState>) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = bmux_error::Result<Box<dyn bmux_client::AttachSession>>>
            + Send
            + 'static,
    {
        Self {
            open: Arc::new(move |attempt, resume| Box::pin(open(attempt, resume))),
            policy: ReconnectPolicy::UNTIL_QUIT,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub const fn with_policy(mut self, policy: ReconnectPolicy) -> Self {
        self.policy = policy;
        self
    }

    #[must_use]
    pub const fn policy(&self) -> &ReconnectPolicy {
        &self.policy
    }

    /// Reopen the provider for `attempt`, resuming from `resume` when it is
    /// `Some`.
    pub fn open(
        &self,
        attempt: AttachReconnectAttempt,
        resume: Option<bmux_client::AttachResumeState>,
    ) -> ProviderReopenFuture {
        (self.open)(attempt, resume)
    }
}

/// What reconnecting ended with.
pub enum ReconnectEnd<T> {
    /// The attachment is back, re-admitted as `T`.
    Reattached(T),
    /// The attachment ends this way (the user left, or the session is gone).
    Exit(AttachExitReason),
}

/// Why one attempt to re-admit the attachment failed.
pub enum ReattachFailure {
    /// Try again later.
    Retry(bmux_error::Error),
    /// The server is back, but the attached session (or followed client) is
    /// not.
    Gone,
    /// No later attempt can succeed; the attachment ends with this error.
    /// Confirmed like [`Self::Gone`].
    Ended(bmux_error::Error),
}

impl ReattachFailure {
    /// A failed provider reopen: over when the provider says the target
    /// cannot be opened again, or when this build and the server speak no
    /// common protocol; otherwise tried again.
    pub fn of_reopen(error: bmux_error::Error) -> Self {
        let target_lost = error
            .downcast_ref::<bmux_client::AttachProviderError>()
            .is_some_and(|error| !error.may_recover());
        let incompatible = error
            .downcast_ref::<crate::connection::ReadableClientError>()
            .is_some_and(|error| {
                matches!(
                    error.client_error(),
                    bmux_client::ClientError::ProtocolIncompatible { .. }
                )
            });
        if target_lost || incompatible {
            Self::Ended(error)
        } else {
            Self::Retry(error)
        }
    }
}

/// Terminal input while reconnecting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconnectInput {
    /// A plain key press.
    Key(char),
    /// Something else that was typed or pasted (dropped: there is nothing to
    /// send it to).
    Typed,
    /// The screen changed size or was uncovered: paint the banner again.
    Repaint,
    /// The terminal went away; the attachment ends this way.
    Closed(AttachExitReason),
    /// Nothing the banner answers.
    Ignored,
}

/// The terminal side of reconnecting: its input, and where the banner shows.
pub trait ReconnectHost {
    fn next_input(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = bmux_error::Result<ReconnectInput>> + Send + '_>>;

    /// Show `banner` over what the terminal shows.
    ///
    /// # Errors
    /// Returns the terminal write failure.
    fn show(&mut self, banner: &ConnectionBanner) -> bmux_error::Result<()>;

    /// The attachment is back, but something typed meanwhile was dropped.
    fn typed_input_dropped(&mut self) {}
}

/// The exit a modal banner's action asks for.
#[must_use]
pub const fn banner_exit(action: BannerAction) -> Option<AttachExitReason> {
    match action {
        BannerAction::Quit => Some(AttachExitReason::Quit),
        BannerAction::DetachLocal => Some(AttachExitReason::Detached),
        BannerAction::Retry => None,
    }
}

/// What `input` does while `banner` shows: `Some` ends reconnecting.
fn answer(
    host: &mut (impl ReconnectHost + ?Sized),
    presses: &mut BannerPresses,
    banner: &ConnectionBanner,
    input: ReconnectInput,
) -> bmux_error::Result<Option<AttachExitReason>> {
    Ok(match input {
        ReconnectInput::Key(key) => presses
            .typed(banner, Some(key), Instant::now())
            .and_then(banner_exit),
        ReconnectInput::Typed => presses
            .typed(banner, None, Instant::now())
            .and_then(banner_exit),
        ReconnectInput::Closed(reason) => Some(reason),
        ReconnectInput::Repaint => {
            host.show(banner)?;
            None
        }
        ReconnectInput::Ignored => None,
    })
}

/// Waits for one input, or until a key pressed before counts, while `banner`
/// shows: `Some` ends reconnecting.
async fn next_exit(
    host: &mut (impl ReconnectHost + ?Sized),
    presses: &mut BannerPresses,
    banner: &ConnectionBanner,
) -> bmux_error::Result<Option<AttachExitReason>> {
    switchy_async::select! {
        biased;
        // First: a key that is waiting to be read keeps the one before it from counting.
        input = host.next_input() => answer(host, presses, banner, input?),
        action = presses.leaving() => Ok(banner_exit(action)),
    }
}

/// When the countdown on a banner due at `due` next changes (it shows whole
/// seconds left, rounded up).
fn next_countdown_change(now: Instant, due: Instant) -> Instant {
    let left = due.saturating_duration_since(now);
    let shown = left.as_millis().div_ceil(1000);
    let next = u64::try_from(shown.saturating_sub(1)).map_or(Duration::ZERO, Duration::from_secs);
    due.checked_sub(next).unwrap_or(due).max(now)
}

/// What the banner says while reconnecting.
#[derive(Clone, Copy)]
struct Outage {
    attempt: u32,
    /// The last attempt reached a host that refuses this device.
    refused: bool,
    /// When the attachment ends because the server was stopped on purpose.
    ends_at: Option<Instant>,
}

impl Outage {
    /// The banner at `now`, while the attempt waits until `due` or runs (`None`).
    fn banner(self, now: Instant, due: Option<Instant>) -> ConnectionBanner {
        self.ends_at.map_or_else(
            || ConnectionBanner::Reconnecting {
                attempt: self.attempt,
                next_in: due.map(|due| due.saturating_duration_since(now)),
                refused: self.refused,
            },
            |ends_at| ConnectionBanner::Stopped {
                ends_in: ends_at.saturating_duration_since(now),
            },
        )
    }
}

/// Count down to the attempt, which is due at `due`: `Some` ends reconnecting.
async fn wait_until_due(
    host: &mut (impl ReconnectHost + ?Sized),
    presses: &mut BannerPresses,
    outage: Outage,
    due: Instant,
) -> bmux_error::Result<Option<AttachExitReason>> {
    loop {
        let now = Instant::now();
        if now >= due {
            return Ok(None);
        }
        let banner = outage.banner(now, Some(due));
        host.show(&banner)?;
        let change = next_countdown_change(now, outage.ends_at.unwrap_or(due)).min(due);
        switchy_async::select! {
            biased;
            exit = next_exit(host, presses, &banner) => {
                if let Some(reason) = exit? {
                    return Ok(Some(reason));
                }
            }
            () = switchy_async::time::sleep_until(change) => {}
        }
    }
}

/// Reconnect a lost attachment in place: wait out the backoff, then run
/// `attempt_once` (connect and re-admit the attachment), until that
/// succeeds, the session is gone, no attempt can succeed any more, the server
/// was stopped on purpose and [`ReconnectPolicy::ends_when_stopped`] is over,
/// or the user leaves: never just because attempts keep failing.
/// The banner says which attempt is next and when; keys it does not answer
/// are dropped, and those that leave count when pressed on purpose
/// ([`BannerPresses`]).
///
/// # Errors
/// Returns a terminal failure (showing the banner, reading input), or the
/// failure that ended the attachment ([`ReattachFailure::Ended`]).
pub async fn reconnect_in_place<H, T, A, Fut>(
    host: &mut H,
    policy: &ReconnectPolicy,
    server_stopped: bool,
    seed: u64,
    mut attempt_once: A,
) -> bmux_error::Result<ReconnectEnd<T>>
where
    H: ReconnectHost + ?Sized,
    A: FnMut(AttachReconnectAttempt) -> Fut,
    Fut: Future<Output = Result<T, ReattachFailure>>,
{
    let lost_at = Instant::now();
    let mut attempt = 0_u32;
    // Attempts in a row that found the attachment over.
    let mut gone_answers = 0_u32;
    // The last attempt reached a host that refuses this device.
    let mut refused = false;
    let stopped_ends_at = policy.ends_when_stopped.map(|limit| lost_at + limit);
    let mut ends_at = stopped_ends_at.filter(|_| server_stopped);
    let mut presses = BannerPresses::default();
    presses.showing(true, lost_at);
    loop {
        attempt = attempt.saturating_add(1);
        let backoff = policy.delay(attempt, seed);
        let due = Instant::now() + backoff;
        // One attempt more just before the attachment ends.
        let due = ends_at.map_or(due, |ends_at| due.min(ends_at));
        let outage = Outage {
            attempt,
            refused,
            ends_at,
        };
        if let Some(reason) = wait_until_due(host, &mut presses, outage, due).await? {
            return Ok(ReconnectEnd::Exit(reason));
        }

        let banner = outage.banner(Instant::now(), None);
        host.show(&banner)?;
        let reattached = attempt_once(AttachReconnectAttempt {
            number: attempt,
            outage: lost_at.elapsed(),
            backoff,
            server_stopped,
        });
        switchy_async::pin!(reattached);
        let outcome = loop {
            switchy_async::select! {
                biased;
                outcome = &mut reattached => break outcome,
                exit = next_exit(host, &mut presses, &banner) => {
                    if let Some(reason) = exit? {
                        return Ok(ReconnectEnd::Exit(reason));
                    }
                }
            }
        };
        match outcome {
            Ok(reattached) => {
                switchy_log::info!(
                    attempt,
                    outage_ms = lost_at.elapsed().as_millis(),
                    typed_input_dropped = presses.dropped(),
                    "attach.reconnect.reattached"
                );
                if presses.dropped() {
                    host.typed_input_dropped();
                }
                return Ok(ReconnectEnd::Reattached(reattached));
            }
            Err(ReattachFailure::Gone) => {
                gone_answers = gone_answers.saturating_add(1);
                if gone_answers < policy.gone_confirmations {
                    switchy_log::info!(
                        attempt,
                        gone_answers,
                        "attach.reconnect.session_gone_unconfirmed"
                    );
                    continue;
                }
                switchy_log::info!(attempt, gone_answers, "attach.reconnect.session_gone");
                host.show(&ConnectionBanner::Gone)?;
                return Ok(ReconnectEnd::Exit(AttachExitReason::SessionGone));
            }
            Err(ReattachFailure::Ended(error)) => {
                gone_answers = gone_answers.saturating_add(1);
                switchy_log::warn!(
                    attempt,
                    gone_answers,
                    error = %format!("{error:#}"),
                    "attach.reconnect.cannot_reattach"
                );
                if gone_answers >= policy.gone_confirmations {
                    return Err(error.context("connection lost, and the attachment cannot resume"));
                }
            }
            Err(ReattachFailure::Retry(error)) => {
                gone_answers = 0;
                refused = error.downcast_ref::<ReconnectRefused>().is_some();
                if error.downcast_ref::<ServerStopped>().is_some() {
                    ends_at = stopped_ends_at;
                }
                if ends_at.is_some_and(|ends_at| Instant::now() >= ends_at) {
                    switchy_log::info!(attempt, "attach.reconnect.server_stopped");
                    return Ok(ReconnectEnd::Exit(AttachExitReason::ServerStopped));
                }
                if refused {
                    switchy_log::warn!(attempt, error = %format!("{error:#}"), "attach.reconnect.refused");
                } else {
                    switchy_log::info!(attempt, error = %format!("{error:#}"), "attach.reconnect.attempt_failed");
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "reconnect_tests.rs"]
mod tests;
