//! Holds the next frame while a window presenter still draws the last one.
//!
//! An asynchronous presenter admits a frame at once and settles its receipt after output.
//! Composing further frames meanwhile would only have it discard them, and would keep the
//! frame its pointer input is addressed to from ever being current during a flood. So the
//! attachment goes on forwarding input and applying output, and composes one frame of the
//! newest state when the receipt settles.

use bmux_frontend_runtime::presentation::{PresentationIdentity, PresentationReceipt};
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::{Duration, Instant};
use switchy_thread::sync::{Arc, Mutex};

/// How long an unsettled frame holds the next one. Past it a newer frame is composed anyway:
/// it then waits in the presenter's latest-wins mailbox, so a presenter stuck in one slow
/// frame shows current content next.
const MAX_HOLD: Duration = Duration::from_millis(100);

#[derive(Clone, Copy)]
struct Unsettled {
    identity: PresentationIdentity,
    until: Instant,
}

/// The last frame handed to the presenter, until its receipt settles.
#[derive(Clone, Default)]
pub(super) struct PresentationHold {
    unsettled: Arc<Mutex<Option<Unsettled>>>,
    settled: Arc<switchy_async::sync::Notify>,
}

impl PresentationHold {
    /// Track `receipt`'s frame, handed out at `now`, as the last one: the returned receipt
    /// settles it and then ends the hold, whatever the outcome.
    pub(super) fn track(&self, receipt: PresentationReceipt, now: Instant) -> PresentationReceipt {
        let identity = receipt.identity();
        if let Ok(mut unsettled) = self.unsettled.lock() {
            *unsettled = Some(Unsettled {
                identity,
                until: now + MAX_HOLD,
            });
        }
        let hold = self.clone();
        PresentationReceipt::new(identity, move |outcome| {
            // Authority first: the loop this wakes reads it.
            receipt.settle(outcome);
            hold.end(identity);
        })
    }

    /// The frame `identity` settled. A newer frame handed out since keeps holding.
    fn end(&self, identity: PresentationIdentity) {
        if let Ok(mut unsettled) = self.unsettled.lock()
            && unsettled.is_some_and(|last| last.identity == identity)
        {
            *unsettled = None;
            self.settled.notify_one();
        }
    }

    /// Until when the last frame holds the next one of `viewport_generation`; `None` once it
    /// settled, was held for its whole bound at `now`, or belongs to an older viewport.
    pub(super) fn until(&self, viewport_generation: u64, now: Instant) -> Option<Instant> {
        self.unsettled
            .lock()
            .ok()?
            .filter(|last| {
                last.identity.viewport_generation == viewport_generation && now < last.until
            })
            .map(|last| last.until)
    }

    /// Notified when the last frame settled.
    pub(super) fn settled(&self) -> Arc<switchy_async::sync::Notify> {
        Arc::clone(&self.settled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_frontend_runtime::presentation::PresentationOutcome;
    use switchy_async::future::FutureExt as _;

    fn receipt(revision: u64) -> PresentationReceipt {
        let identity = PresentationIdentity {
            epoch: switchy_uuid::Uuid::nil(),
            attached_id: switchy_uuid::Uuid::nil(),
            viewport_generation: 1,
            revision,
        };
        PresentationReceipt::new(identity, |_| {})
    }

    fn notified(hold: &PresentationHold) -> bool {
        hold.settled().notified().now_or_never().is_some()
    }

    #[test]
    fn every_outcome_ends_the_hold_and_wakes_the_loop() {
        let now = switchy_time::instant_now();
        for outcome in [
            Some(PresentationOutcome::Presented),
            Some(PresentationOutcome::Superseded),
            Some(PresentationOutcome::Failed("lost".into())),
            // Dropped without an answer.
            None,
        ] {
            let hold = PresentationHold::default();
            assert_eq!(hold.until(1, now), None);
            let tracked = hold.track(receipt(1), now);
            assert_eq!(hold.until(1, now), Some(now + MAX_HOLD));
            assert!(!notified(&hold));
            match outcome {
                Some(outcome) => tracked.settle(outcome),
                None => drop(tracked),
            }
            assert_eq!(hold.until(1, now), None);
            assert!(notified(&hold));
        }
    }

    #[test]
    fn an_older_settlement_leaves_the_newest_frame_holding() {
        let now = switchy_time::instant_now();
        let hold = PresentationHold::default();
        let first = hold.track(receipt(1), now);
        let second = hold.track(receipt(2), now);
        first.superseded();
        assert!(hold.until(1, now).is_some());
        assert!(!notified(&hold));
        second.presented();
        assert_eq!(hold.until(1, now), None);
        assert!(notified(&hold));
    }

    #[test]
    fn the_hold_is_bounded_and_ends_with_its_viewport() {
        let now = switchy_time::instant_now();
        let hold = PresentationHold::default();
        let _unanswered = hold.track(receipt(1), now);
        assert!(hold.until(1, now + MAX_HOLD / 2).is_some());
        assert_eq!(hold.until(1, now + MAX_HOLD), None);
        // A resized window's first frame does not wait for one of its old size.
        assert_eq!(hold.until(2, now), None);
    }

    #[test]
    fn the_wrapped_receipt_settles_before_the_hold_ends() {
        let hold = PresentationHold::default();
        let now = switchy_time::instant_now();
        let seen_at_settle = Arc::new(Mutex::new(None));
        let (observer, seen) = (hold.clone(), Arc::clone(&seen_at_settle));
        let identity = receipt(1).identity();
        let inner = PresentationReceipt::new(identity, move |outcome| {
            *seen.lock().unwrap() = Some((outcome, observer.until(1, now).is_some()));
        });
        hold.track(inner, now).presented();
        assert_eq!(
            *seen_at_settle.lock().unwrap(),
            Some((PresentationOutcome::Presented, true))
        );
    }
}
