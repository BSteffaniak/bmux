//! Input producer barriers, kept level with the server off the attach loop.
//!
//! The server holds a pane's input while a program asks for private input (a barrier), and
//! waits for every producer of that pane's input (this attachment among them) to fence its own
//! input and acknowledge. Reading the barriers and acknowledging them are service calls; they
//! run as background calls through the attachment's async service route, and the loop applies
//! what a read returns, so keys and frames never wait on them.
//!
//! Reads happen when the server says the barriers changed (it pushes a notice once this client
//! is pushed output), at a short cadence until then (a server that cannot push), and while input
//! is fenced at a slow cadence as a safety net: a lost settle notice must not leave input held.
//! With nothing fenced and changes announced, an idle attachment reads nothing.

use std::collections::{BTreeMap, BTreeSet};
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::{Duration, Instant};

use bmux_pane_runtime_plugin_api::attach_runtime_commands::{
    self as attach_terminal_commands, InputProducerBarrierV2,
};
use switchy_uuid::Uuid;

use super::background_call::{BackgroundCall, RecvError};
use bmux_error::Result;

/// How often barriers are read before the server announces their changes: for as long as the
/// attachment lasts if it never does. It waits two seconds for a barrier's acknowledgments.
pub(super) const UNANNOUNCED_READ_INTERVAL: Duration = Duration::from_millis(250);
/// How often barriers are read while input is fenced, once changes are announced.
pub(super) const FENCED_SAFETY_READ_INTERVAL: Duration = Duration::from_secs(1);
/// How long the first read after a failed or refused one waits. Each further one in a row
/// doubles it, up to [`FAILED_READ_MAX_RETRY`]: a server may refuse them for good.
pub(super) const FAILED_READ_RETRY: Duration = Duration::from_millis(250);
pub(super) const FAILED_READ_MAX_RETRY: Duration = Duration::from_secs(5);

/// The fences this attachment holds, by barrier `(pane, nonce, generation)`: the input
/// generation each fenced.
pub(super) type ProducerFences = BTreeMap<(Uuid, Uuid, u64), u64>;

/// What one background read of the barriers found.
#[derive(Debug)]
pub(super) enum BarrierRead {
    /// The barriers this client produces input for.
    Barriers(Vec<InputProducerBarrierV2>),
    /// The server answered without barriers (no pane runtime, or it refused): nothing changes.
    Unanswered,
    /// The read did not reach the server, or its answer did not come back.
    Failed,
}

/// When barriers are read, and the read in flight.
pub(super) struct ProducerBarrierSync {
    /// This attachment produces input, so barriers concern it.
    produces_input: bool,
    /// Reads failed or refused in a row.
    failures: u32,
    /// The server pushes a notice when this client's barriers change.
    announced: bool,
    /// A read should start (a change was announced, or none was read yet).
    wanted: bool,
    /// The earliest a wanted or periodic read starts.
    not_before: Option<Instant>,
    /// When the last read started.
    last_started: Option<Instant>,
    read: BackgroundCall<BarrierRead>,
}

impl Default for ProducerBarrierSync {
    fn default() -> Self {
        Self::new()
    }
}

impl ProducerBarrierSync {
    /// A sync that reads at once, then at the unannounced cadence.
    pub(super) const fn new() -> Self {
        Self {
            produces_input: true,
            failures: 0,
            announced: false,
            wanted: true,
            not_before: None,
            last_started: None,
            read: BackgroundCall::new(),
        }
    }

    /// The sync of an attachment that only observes: it reads nothing. It has no input to fence,
    /// and the server refuses it the barriers.
    pub(super) fn for_observer() -> Self {
        Self {
            produces_input: false,
            ..Self::new()
        }
    }

    /// A new connection: nothing read or announced on the old one carries over.
    pub(super) fn reset(&mut self) {
        *self = Self {
            produces_input: self.produces_input,
            ..Self::new()
        };
    }

    /// The server pushes notices of changes from now on. What changed since the last read was not
    /// announced: read once more.
    pub(super) const fn announce(&mut self) {
        if !self.announced {
            self.announced = true;
            self.wanted = true;
        }
    }

    /// The server said the barriers changed: read them (again, after one in flight).
    pub(super) const fn changed(&mut self) {
        self.wanted = true;
        self.not_before = None;
    }

    /// Whether a read is in flight.
    #[cfg(test)]
    const fn reading(&self) -> bool {
        self.read.running()
    }

    /// When the next read starts, as seen at `now`: `now` itself for one to start at once, `None`
    /// when none is due (one in flight, or nothing to read until the server announces a change).
    ///
    /// It never reads the clock: a later reading than the caller's would put a read to start at
    /// once in the caller's future, so it would never start and its timer would fire for ever.
    pub(super) fn next_read(&self, now: Instant, fenced: bool) -> Option<Instant> {
        if !self.produces_input || self.read.running() {
            return None;
        }
        if self.wanted {
            return Some(self.not_before.unwrap_or(now));
        }
        let interval = if !self.announced {
            UNANNOUNCED_READ_INTERVAL
        } else if fenced {
            FENCED_SAFETY_READ_INTERVAL
        } else {
            return None;
        };
        let after = self.last_started.map(|started| started + interval);
        Some(match (after, self.not_before) {
            (Some(after), Some(not_before)) => after.max(not_before),
            (Some(at), None) | (None, Some(at)) => at,
            (None, None) => now,
        })
    }

    /// Start a read through `services` if one is due at `now`.
    pub(super) fn start_due(
        &mut self,
        now: Instant,
        fenced: bool,
        services: Option<&bmux_plugin::AsyncServiceClient>,
    ) {
        let Some(services) = services else {
            return;
        };
        if self.next_read(now, fenced).is_none_or(|at| at > now) {
            return;
        }
        // It waits for its turn on a busy route rather than fail.
        let services = services.clone().with_backpressure();
        self.read.start(&services, |mut services| async move {
            match attach_terminal_commands::client::input_producer_barriers_v2(&mut services).await
            {
                Ok(Ok(barriers)) => BarrierRead::Barriers(barriers),
                Ok(Err(_)) => BarrierRead::Unanswered,
                Err(error) => {
                    switchy_log::debug!(%error, "reading input producer barriers");
                    BarrierRead::Failed
                }
            }
        });
        self.began(now);
    }

    const fn began(&mut self, now: Instant) {
        self.wanted = false;
        self.not_before = None;
        self.last_started = Some(now);
    }

    /// The read in flight finished: what it found to apply, if anything. A failed read is
    /// tried again after a wait, and periodic reads slow down while the server refuses them. A
    /// change the server announces later is read at once either way.
    pub(super) fn finish(
        &mut self,
        read: std::result::Result<BarrierRead, RecvError>,
        now: Instant,
    ) -> Option<Vec<InputProducerBarrierV2>> {
        match read {
            Ok(BarrierRead::Barriers(barriers)) => {
                self.failures = 0;
                Some(barriers)
            }
            Ok(BarrierRead::Unanswered) => {
                self.back_off(now);
                None
            }
            Ok(BarrierRead::Failed) | Err(_) => {
                self.wanted = true;
                self.back_off(now);
                None
            }
        }
    }

    fn back_off(&mut self, now: Instant) {
        let delay = FAILED_READ_RETRY.saturating_mul(1 << self.failures.min(16));
        self.failures = self.failures.saturating_add(1);
        self.not_before = Some(now + delay.min(FAILED_READ_MAX_RETRY));
    }

    /// The result of the read in flight, for the attach loop to wait on (pending forever while
    /// none is).
    pub(super) async fn read_finished(&mut self) -> std::result::Result<BarrierRead, RecvError> {
        self.read.finished().await
    }
}

/// How the attachment's input producer fences and resumes its own input.
pub(super) trait BarrierProducer {
    /// Pause, drain and reset the input owner; the input generation it fenced at.
    fn fence(&mut self) -> Result<u64>;
    /// Resume input fenced at `generation`.
    fn resume(&mut self, generation: u64) -> Result<()>;
}

/// One acknowledgment to send: barrier `(pane, nonce, generation)` and whether this producer
/// fenced its input for it.
pub(super) type BarrierAck = (Uuid, Uuid, u64, bool);

/// Apply the barriers a read found: fence input for each new one (once for all), forget the
/// settled ones, and resume input when none is left. Returns the acknowledgments to send.
///
/// # Errors
/// Resuming input fails.
pub(super) fn apply_barriers(
    barriers: Vec<InputProducerBarrierV2>,
    fences: &mut ProducerFences,
    producer: &mut impl BarrierProducer,
) -> Result<Vec<BarrierAck>> {
    let current = barriers
        .iter()
        .map(|barrier| (barrier.pane_id, barrier.nonce, barrier.generation))
        .collect::<BTreeSet<_>>();
    let mut acks = Vec::new();
    for barrier in barriers {
        let key = (barrier.pane_id, barrier.nonce, barrier.generation);
        if fences.contains_key(&key) {
            continue;
        }
        let fence = fences
            .values()
            .next()
            .copied()
            .map_or_else(|| producer.fence(), Ok);
        let supported = fence.is_ok();
        if let Ok(generation) = fence {
            fences.insert(key, generation);
        }
        acks.push((
            barrier.pane_id,
            barrier.nonce,
            barrier.generation,
            supported,
        ));
    }
    let generation = fences.values().next().copied();
    fences.retain(|key, _| current.contains(key));
    if fences.is_empty()
        && let Some(generation) = generation
    {
        producer.resume(generation)?;
    }
    Ok(acks)
}

/// Send `acks` in the background through `services`; their answers are not needed.
pub(super) fn send_acks(acks: Vec<BarrierAck>, services: Option<&bmux_plugin::AsyncServiceClient>) {
    let Some(services) = services else {
        return;
    };
    if acks.is_empty() {
        return;
    }
    // It waits for its turn on a busy route: a lost acknowledgment is not sent again, and the
    // server would refuse the program its private input.
    let mut services = services.clone().with_backpressure();
    switchy_async::task::spawn(async move {
        for (pane_id, nonce, generation, supported) in acks {
            if let Err(error) =
                attach_terminal_commands::client::acknowledge_input_producer_barrier_v2(
                    &mut services,
                    pane_id,
                    nonce,
                    generation,
                    supported,
                )
                .await
            {
                switchy_log::debug!(%pane_id, %error, "acknowledging an input producer barrier");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Producer {
        next_generation: u64,
        fenced: u32,
        resumed: Vec<u64>,
        unsupported: bool,
    }

    impl BarrierProducer for Producer {
        fn fence(&mut self) -> Result<u64> {
            if self.unsupported {
                bmux_error::bail!("unsupported");
            }
            self.fenced += 1;
            self.next_generation += 1;
            Ok(self.next_generation)
        }
        fn resume(&mut self, generation: u64) -> Result<()> {
            self.resumed.push(generation);
            Ok(())
        }
    }

    fn barrier(pane: u128, generation: u64) -> InputProducerBarrierV2 {
        InputProducerBarrierV2 {
            pane_id: Uuid::from_u128(pane),
            nonce: Uuid::from_u128(pane + 100),
            generation,
            entering: true,
        }
    }

    /// Input is fenced once for any number of barriers, each is acknowledged once, and input
    /// resumes at the fenced generation when the last settles.
    #[test]
    fn barriers_fence_once_acknowledge_each_and_resume_when_settled() {
        let mut fences = ProducerFences::new();
        let mut producer = Producer::default();
        let acks = apply_barriers(
            vec![barrier(1, 1), barrier(2, 1)],
            &mut fences,
            &mut producer,
        )
        .unwrap();
        assert_eq!(producer.fenced, 1);
        assert_eq!(acks.len(), 2);
        assert!(acks.iter().all(|ack| ack.3));
        assert_eq!(fences.len(), 2);

        // Read again while held: nothing new is acknowledged.
        let acks = apply_barriers(
            vec![barrier(1, 1), barrier(2, 1)],
            &mut fences,
            &mut producer,
        )
        .unwrap();
        assert_eq!(acks, Vec::<BarrierAck>::new());
        // One settles: still held.
        apply_barriers(vec![barrier(2, 1)], &mut fences, &mut producer).unwrap();
        assert_eq!(producer.resumed, Vec::<u64>::new());
        // The last settles: resumed at the generation fenced.
        apply_barriers(Vec::new(), &mut fences, &mut producer).unwrap();
        assert_eq!(producer.resumed, [1]);
        assert!(fences.is_empty());
    }

    /// A producer that cannot fence denies the barrier and holds nothing.
    #[test]
    fn an_unsupported_producer_denies_without_holding_input() {
        let mut fences = ProducerFences::new();
        let mut producer = Producer {
            unsupported: true,
            ..Producer::default()
        };
        let acks = apply_barriers(vec![barrier(1, 1)], &mut fences, &mut producer).unwrap();
        assert_eq!(acks, [(Uuid::from_u128(1), Uuid::from_u128(101), 1, false)]);
        assert!(fences.is_empty());
        assert_eq!(producer.resumed, Vec::<u64>::new());
    }

    fn started(
        sync: &mut ProducerBarrierSync,
        now: Instant,
    ) -> switchy_async::sync::oneshot::Sender<BarrierRead> {
        let (sender, receiver) = switchy_async::sync::oneshot::channel();
        sync.read.track(receiver);
        sync.began(now);
        sender
    }

    /// Before changes are announced barriers are read at a short cadence; once announced an
    /// idle attachment reads nothing unless told of a change, and reads slowly while fenced.
    #[test]
    fn reads_follow_announcements_changes_and_fences() {
        let now = switchy_time::instant_now();
        let mut sync = ProducerBarrierSync::new();
        assert_eq!(sync.next_read(now, false), Some(now));
        let sender = started(&mut sync, now);
        assert!(sync.reading());
        assert_eq!(sync.next_read(now, false), None, "one read at a time");
        sender.send(BarrierRead::Barriers(Vec::new())).unwrap();
        let read = switchy_async::future::FutureExt::now_or_never(sync.read_finished())
            .expect("read came back");
        assert!(sync.finish(read, now).is_some());
        assert!(!sync.reading());
        assert_eq!(
            sync.next_read(now, false),
            Some(now + UNANNOUNCED_READ_INTERVAL)
        );

        sync.announce();
        assert_eq!(
            sync.next_read(now, false),
            Some(now),
            "what changed before it was announced"
        );
        started(&mut sync, now)
            .send(BarrierRead::Unanswered)
            .unwrap();
        let read = switchy_async::future::FutureExt::now_or_never(sync.read_finished())
            .expect("read came back");
        assert!(sync.finish(read, now).is_none());
        sync.announce();
        assert_eq!(
            sync.next_read(now, false),
            None,
            "idle and announced: no reads"
        );
        assert_eq!(
            sync.next_read(now, true),
            Some(now + FENCED_SAFETY_READ_INTERVAL),
            "fenced: a slow safety read"
        );
        sync.changed();
        assert_eq!(sync.next_read(now, false), Some(now));

        // A change while a read is in flight reads again after it.
        let sender = started(&mut sync, now);
        sync.changed();
        assert_eq!(sync.next_read(now, false), None);
        sender.send(BarrierRead::Unanswered).unwrap();
        let read = switchy_async::future::FutureExt::now_or_never(sync.read_finished())
            .expect("read came back");
        assert!(sync.finish(read, now).is_none());
        assert!(sync.next_read(now, false).is_some());
    }

    /// A read wanted at once starts in the pass that wants it, on a clock that moves forward with
    /// every reading, and leaves no timer that wakes an idle loop again at once.
    #[switchy_async::test]
    async fn a_wanted_read_starts_at_once_and_an_idle_loop_sleeps() {
        let (sender, mut requests) = switchy_async::sync::mpsc::channel(16);
        let services =
            bmux_plugin::AsyncServiceClient::bind(bmux_plugin::ASYNC_SERVICE_ROUTE_V1, sender)
                .unwrap();
        // Behind the real clock, so a reading of that one is always later than the loop's.
        let mut clock = switchy_time::instant_now()
            .checked_sub(Duration::from_secs(1))
            .expect("the clock has run for a second");
        let mut read_clock = || {
            clock += Duration::from_nanos(1);
            clock
        };
        let mut sync = ProducerBarrierSync::new();
        sync.announce();
        // On connecting, and after the server says the barriers changed.
        for _ in 0..2 {
            for _ in 0..3 {
                let now = read_clock();
                sync.start_due(now, false, Some(&services));
                assert!(sync.reading(), "a wanted read starts");
                assert_eq!(sync.next_read(now, false), None, "no timer beside it");
            }
            assert!(requests.recv().await.is_some(), "it asks the server");
            assert!(requests.try_recv().is_err(), "once");

            sync.read.cancel();
            assert_eq!(sync.next_read(read_clock(), false), None, "idle: no timer");
            sync.changed();
        }
    }

    /// How many reads start in the minute after `now` when each comes back as `answer` says.
    fn reads_in_a_minute(
        sync: &mut ProducerBarrierSync,
        now: Instant,
        answer: impl Fn() -> BarrierRead,
    ) -> usize {
        let mut reads = 0;
        while let Some(at) = sync.next_read(now, false)
            && at < now + Duration::from_secs(60)
        {
            started(sync, at).send(answer()).unwrap();
            let read = switchy_async::future::FutureExt::now_or_never(sync.read_finished())
                .expect("read came back");
            let _ = sync.finish(read, at);
            reads += 1;
            assert!(reads < 100, "reads do not slow down");
        }
        reads
    }

    /// A server that keeps refusing the barriers is asked ever less often, also one that never
    /// announces changes; a change it announces is still read at once.
    #[test]
    fn refused_reads_back_off() {
        for refusal in [|| BarrierRead::Unanswered, || BarrierRead::Failed] {
            let now = switchy_time::instant_now();
            let mut sync = ProducerBarrierSync::new();
            let reads = reads_in_a_minute(&mut sync, now, refusal);
            assert!((10..=20).contains(&reads), "{reads} reads");
            sync.changed();
            assert_eq!(sync.next_read(now, false), Some(now));
        }
    }

    /// Once a read is answered again, the next failure waits as short as the first did.
    #[test]
    fn an_answered_read_ends_the_backoff() {
        let now = switchy_time::instant_now();
        let mut sync = ProducerBarrierSync::new();
        reads_in_a_minute(&mut sync, now, || BarrierRead::Failed);
        assert!(
            sync.finish(Ok(BarrierRead::Barriers(Vec::new())), now)
                .is_some()
        );
        assert!(sync.finish(Ok(BarrierRead::Failed), now).is_none());
        assert_eq!(sync.next_read(now, false), Some(now + FAILED_READ_RETRY));
    }

    /// An observer never asks for barriers, which the server would refuse it: not on
    /// connecting, not on a notice, not on a new connection.
    #[test]
    fn an_observer_reads_no_barriers() {
        let now = switchy_time::instant_now();
        let mut sync = ProducerBarrierSync::for_observer();
        assert_eq!(sync.next_read(now, false), None);
        sync.changed();
        assert_eq!(sync.next_read(now, false), None);
        sync.reset();
        assert_eq!(sync.next_read(now, false), None);
    }

    /// A failed read is tried again after a short wait, not at once and not never.
    #[test]
    fn failed_reads_retry_after_a_pause() {
        let now = switchy_time::instant_now();
        let mut sync = ProducerBarrierSync::new();
        sync.announce();
        let sender = started(&mut sync, now);
        sender.send(BarrierRead::Failed).unwrap();
        let read = switchy_async::future::FutureExt::now_or_never(sync.read_finished())
            .expect("read came back");
        assert!(sync.finish(read, now).is_none());
        assert_eq!(sync.next_read(now, false), Some(now + FAILED_READ_RETRY));
        drop(started(&mut sync, now));
        let dropped =
            switchy_async::future::FutureExt::now_or_never(sync.read_finished()).expect("closed");
        assert!(sync.finish(dropped, now).is_none());
        assert_eq!(
            sync.next_read(now, false),
            Some(now + 2 * FAILED_READ_RETRY),
            "the second in a row waits longer"
        );

        sync.reset();
        assert!(
            sync.next_read(now, false).is_some(),
            "a new connection reads at once"
        );
    }

    /// On a route with no room left, a read and an acknowledgment wait for some: neither fails.
    #[switchy_async::test]
    async fn barrier_calls_wait_for_room_on_a_busy_route() {
        let (sender, mut requests) = switchy_async::sync::mpsc::channel(1);
        let services =
            bmux_plugin::AsyncServiceClient::bind(bmux_plugin::ASYNC_SERVICE_ROUTE_V1, sender)
                .unwrap();
        let fill = |mut services: bmux_plugin::AsyncServiceClient| async move {
            let _ =
                attach_terminal_commands::client::input_producer_barriers_v2(&mut services).await;
        };
        switchy_async::task::spawn(fill(services.clone()));
        switchy_async::task::yield_now().await;
        send_acks(
            vec![(Uuid::from_u128(1), Uuid::from_u128(2), 1, true)],
            Some(&services),
        );
        let mut sync = ProducerBarrierSync::new();
        sync.start_due(switchy_time::instant_now(), false, Some(&services));
        for _ in 0..8 {
            switchy_async::task::yield_now().await;
        }
        let mut asked = Vec::new();
        while asked.len() < 3 {
            let request = switchy_async::time::timeout(Duration::from_secs(5), requests.recv())
                .await
                .expect("all three calls are made")
                .unwrap();
            asked.push(request.operation);
        }
        asked.sort();
        assert_eq!(
            asked,
            [
                "acknowledge-input-producer-barrier-v2",
                "input-producer-barriers-v2",
                "input-producer-barriers-v2",
            ]
        );
    }
}
