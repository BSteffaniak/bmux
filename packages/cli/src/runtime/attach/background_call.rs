//! Service calls the attach loop makes in the background.
//!
//! A call that neither routes input nor decides what the next frame shows need not hold the
//! loop while it waits for the server: it runs as a task over the attachment's async service
//! route (served by the loop like a plugin's async calls), and the loop waits on its result as
//! one more event, forwarding keys and applying frames meanwhile.

use std::future::Future;
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::{Duration, Instant};

use switchy_async::sync::oneshot;

pub(super) use oneshot::error::RecvError;

/// When to repeat a call that failed: after a short wait, twice as long after each further
/// failure in a row.
#[derive(Debug, Default)]
pub(super) struct Backoff {
    until: Option<Instant>,
    failures: u32,
}

impl Backoff {
    pub(super) const FIRST: Duration = Duration::from_millis(250);
    pub(super) const LONGEST: Duration = Duration::from_secs(30);

    /// The call failed at `now`.
    pub(super) fn failed(&mut self, now: Instant) {
        let wait = Self::FIRST.saturating_mul(1 << self.failures.min(16));
        self.failures = self.failures.saturating_add(1);
        self.until = Some(now + wait.min(Self::LONGEST));
    }

    /// The call was answered.
    pub(super) fn answered(&mut self) {
        *self = Self::default();
    }

    /// Until when the call waits; `None` when it can be made.
    pub(super) const fn until(&self) -> Option<Instant> {
        self.until
    }

    /// At `now`, the wait may be over.
    pub(super) fn elapse(&mut self, now: Instant) {
        self.until = self.until.filter(|until| now < *until);
    }
}

/// At most one background call of a kind, and its result once it comes back.
pub(super) struct BackgroundCall<T> {
    in_flight: Option<oneshot::Receiver<T>>,
}

impl<T> Default for BackgroundCall<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> BackgroundCall<T> {
    pub(super) const fn new() -> Self {
        Self { in_flight: None }
    }
}

impl<T: Send + 'static> BackgroundCall<T> {
    /// Whether a call is in flight.
    pub(super) const fn running(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Run `call` with its own handle on `services`, replacing any call in flight (whose
    /// result is then dropped).
    pub(super) fn start<F>(
        &mut self,
        services: &bmux_plugin::AsyncServiceClient,
        call: impl FnOnce(bmux_plugin::AsyncServiceClient) -> F,
    ) where
        F: Future<Output = T> + Send + 'static,
    {
        self.run(call(services.clone()));
    }

    /// Run `call` as the call in flight, replacing any other (whose result is then dropped).
    pub(super) fn run(&mut self, call: impl Future<Output = T> + Send + 'static) {
        let (sender, receiver) = oneshot::channel();
        switchy_async::task::spawn(async move {
            let _ = sender.send(call.await);
        });
        self.in_flight = Some(receiver);
    }

    /// Track `receiver` as the call in flight.
    #[cfg(test)]
    pub(super) fn track(&mut self, receiver: oneshot::Receiver<T>) {
        self.in_flight = Some(receiver);
    }

    /// Forget the call in flight (a new connection, say): its result is dropped.
    pub(super) fn cancel(&mut self) {
        self.in_flight = None;
    }

    /// The call's result, once it comes back (`Err` if its task ended without one); pending
    /// forever while no call is in flight.
    pub(super) async fn finished(&mut self) -> Result<T, RecvError> {
        match self.in_flight.as_mut() {
            Some(receiver) => {
                let result = receiver.await;
                self.in_flight = None;
                result
            }
            None => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_keeps_failing_is_repeated_ever_less_often() {
        let start = switchy_time::instant_now();
        let mut backoff = Backoff::default();
        assert_eq!(backoff.until(), None);
        let mut waits = Vec::new();
        let mut now = start;
        for _ in 0..40 {
            backoff.failed(now);
            let until = backoff.until().unwrap();
            waits.push(until - now);
            backoff.elapse(now);
            assert_eq!(backoff.until(), Some(until), "not over yet");
            now = until;
            backoff.elapse(now);
            assert_eq!(backoff.until(), None);
        }
        assert_eq!(waits[..3], [1, 2, 4].map(|times| Backoff::FIRST * times));
        assert_eq!(waits[39], Backoff::LONGEST);
        backoff.answered();
        backoff.failed(now);
        assert_eq!(backoff.until(), Some(now + Backoff::FIRST));
    }

    #[switchy_async::test]
    async fn a_call_finishes_once_and_then_waits_forever() {
        let mut call = BackgroundCall::<u32>::new();
        assert!(!call.running());
        assert!(switchy_async::future::FutureExt::now_or_never(call.finished()).is_none());

        let (sender, receiver) = oneshot::channel();
        call.track(receiver);
        assert!(call.running());
        assert!(switchy_async::future::FutureExt::now_or_never(call.finished()).is_none());
        sender.send(7).unwrap();
        assert_eq!(call.finished().await.unwrap(), 7);
        assert!(!call.running());

        let (sender, receiver) = oneshot::channel::<u32>();
        call.track(receiver);
        drop(sender);
        assert!(
            call.finished().await.is_err(),
            "a task that ended without a result"
        );

        let (_sender, receiver) = oneshot::channel::<u32>();
        call.track(receiver);
        call.cancel();
        assert!(!call.running());
    }
}
