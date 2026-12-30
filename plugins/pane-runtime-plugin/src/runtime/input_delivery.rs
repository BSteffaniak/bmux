//! Delivering queued input to a pane's terminal without holding an executor.
//!
//! A write to a terminal waits until its program reads, and a program that
//! stops reading (stuck, stopped, or busy for good) holds it forever. So the
//! writer is taken, and each piece of an input written, on the blocking pool:
//! a pane that does not read holds its own input, never an executor worker.
//!
//! A delivery that gets no further for [`STALL`] is *stalled*: the pane is not
//! reading. Each step counts as soon as it is done, so a slow machine, which takes
//! long between them or to tell of them, is not mistaken for that. Whoever waits on it learns so then, not when (if ever) the program
//! reads again. The write itself carries on, and the pane takes input again
//! once it completes. Until then [`Inputs`] answers new input that someone
//! waits on at once (it is not delivered), so a requester never queues behind
//! a program that does not read, and keeps input nobody waits on, in order,
//! for when it does.
//!
//! A *partial* input ([`PartialInput`](super::input_authority::PartialInput))
//! is cut off instead: within [`STALL`] it is told how much of it is written
//! or being written, and nothing after that ever is, so its sender can send
//! the rest again.
use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Write};
use std::pin::Pin;
use std::time::Duration;
use switchy_thread::sync::{Arc, PoisonError};
use switchy_thread::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::input_authority::{InputAuthority, PartialInput, WriteReceiptSender};
use super::pty_writer::{Lent, PtyWriter};

/// The answer to input sent while its pane is not reading.
const NOT_READING: &str = "the pane is not reading its input; input not delivered";
/// The answer to the input whose delivery stalled.
const STALLED: &str =
    "the pane stopped reading its input; delivery unconfirmed (do not replay)";

/// How long a delivery may write nothing before its pane counts as not reading.
pub(crate) const STALL: Duration = Duration::from_secs(2);

/// Bytes of input nobody waits on a pane keeps while its program does not read; input past them
/// is dropped (a terminal's own buffer is far smaller: a program that reads again sees the
/// first of what was typed, not an unbounded backlog).
pub(crate) const BACKLOG_LIMIT: usize = 1024 * 1024;

/// The most one blocking write takes, so a slow reader's progress shows between pieces.
const PIECE: usize = 1024;

type Pending = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

/// One input on its way to a pane's terminal.
pub(crate) struct Delivery {
    pending: Pending,
    /// How `pending` ended, once it has: a future waiting on it may be dropped after it
    /// completed but before its caller saw the result (a select that picks another branch,
    /// an injected yield), and `pending` must never be polled again.
    outcome: Option<Outcome>,
    progress: Arc<Progress>,
}

/// How far a delivery got, shared with whoever waits for it or cuts it off.
#[derive(Default)]
struct Progress {
    /// How many steps are done: a check passed, the writer taken, a piece written. Counted
    /// where they are done: the delivery's task may hear of a write long after it.
    steps: AtomicU64,
    /// Every byte is written and flushed: only the delivery's task still has to hear of it.
    complete: AtomicBool,
    /// Up to where the bytes are written or being written.
    claimed: switchy_thread::sync::Mutex<Claim>,
}

#[derive(Default)]
struct Claim {
    end: usize,
    /// Nothing past `end` is written.
    cut: bool,
}

impl Progress {
    fn step(&self) {
        self.steps.fetch_add(1, Ordering::SeqCst);
    }

    /// The end of the piece at `offset` of an input of `length`, which is written now;
    /// `offset` itself when the input was cut off there.
    fn claim(&self, offset: usize, length: usize) -> usize {
        let mut claim = self.claimed.lock().unwrap_or_else(PoisonError::into_inner);
        if !claim.cut {
            claim.end = claim.end.max(length.min(offset + PIECE));
        }
        claim.end
    }

    /// Whether the input was cut off at `offset`.
    fn ends_at(&self, offset: usize) -> bool {
        let claim = self.claimed.lock().unwrap_or_else(PoisonError::into_inner);
        claim.cut && claim.end <= offset
    }

    fn is_cut(&self) -> bool {
        let claim = self.claimed.lock().unwrap_or_else(PoisonError::into_inner);
        claim.cut
    }

    /// Write nothing that is not being written yet; returns how much is.
    fn cut(&self) -> usize {
        let mut claim = self.claimed.lock().unwrap_or_else(PoisonError::into_inner);
        claim.cut = true;
        claim.end
    }
}

/// A finished delivery's result, kept to hand out again.
type Outcome = Result<(), (io::ErrorKind, String)>;

/// Wait for `pending` to end, remembering how in `outcome`; once it has ended, its
/// remembered result again. The outcome is recorded in the same poll that sees `pending`
/// complete, so no yield (injected after an `.await`, or a select choosing another branch)
/// can come between the two.
async fn settle_pending(pending: &mut Pending, outcome: &mut Option<Outcome>) -> io::Result<()> {
    std::future::poll_fn(|context| {
        if let Some(outcome) = outcome.as_ref() {
            return std::task::Poll::Ready(match outcome {
                Ok(()) => Ok(()),
                Err((kind, message)) => Err(io::Error::new(*kind, message.clone())),
            });
        }
        let result = std::task::ready!(pending.as_mut().poll(context));
        *outcome = Some(
            result
                .as_ref()
                .copied()
                .map_err(|error| (error.kind(), error.to_string())),
        );
        std::task::Poll::Ready(result)
    })
    .await
}

impl Delivery {
    /// Start delivering `bytes`. With an `authority`, it is checked once the
    /// writer is held and again before each later piece, never retrying an
    /// uncertain write. Once every byte is written the input is delivered: a
    /// check after the last write could only misreport delivered input as
    /// failed (the program may already have read it and exited, ending the
    /// authority).
    pub(crate) fn start(
        writer: &Arc<PtyWriter>,
        authority: Option<InputAuthority>,
        bytes: Vec<u8>,
    ) -> Self {
        let progress = Arc::new(Progress::default());
        let pending = Box::pin(deliver(
            Arc::clone(writer),
            authority,
            bytes,
            Arc::clone(&progress),
        ));
        Self {
            pending,
            outcome: None,
            progress,
        }
    }

    /// Wait while the delivery makes progress: its result, or `None` once a
    /// whole [`STALL`] passes without a step done. A stalled delivery
    /// carries on; [`Self::finish`] waits for the rest.
    pub(crate) async fn until_stalled(&mut self) -> Option<io::Result<()>> {
        let mut seen = self.progress.steps.load(Ordering::SeqCst);
        loop {
            // `inject_yields` cannot see inside `select!`: yield here by hand.
            switchy_async::task::yield_now().await;
            switchy_async::select! {
                result = settle_pending(&mut self.pending, &mut self.outcome) => return Some(result),
                () = bmux_plugin_sdk::rt::time::sleep(STALL) => {
                    let now = self.progress.steps.load(Ordering::SeqCst);
                    if now == seen && !self.progress.complete.load(Ordering::SeqCst) {
                        return None;
                    }
                    seen = now;
                }
            }
        }
    }

    /// Wait no longer than [`STALL`]: the delivery's result, or `None` with the
    /// delivery cut off, and how many bytes its terminal then takes. It ends
    /// once the piece being written is read.
    async fn or_cut(&mut self) -> (Option<io::Result<()>>, usize) {
        // `inject_yields` cannot see inside `select!`: yield here by hand.
        switchy_async::task::yield_now().await;
        let result = switchy_async::select! {
            result = settle_pending(&mut self.pending, &mut self.outcome) => Some(result),
            () = bmux_plugin_sdk::rt::time::sleep(STALL) => None,
        };
        (result, self.progress.cut())
    }

    /// Wait for a stalled delivery to end, however long its program takes to read.
    pub(crate) async fn finish(&mut self) -> io::Result<()> {
        settle_pending(&mut self.pending, &mut self.outcome).await
    }
}

/// One input for a pane's terminal.
pub(crate) struct Input {
    pub(crate) bytes: Vec<u8>,
    /// Checked before each write; `None` for the server's own local input.
    pub(crate) authority: Option<InputAuthority>,
    /// Who waits for the input's outcome.
    pub(crate) answer: Option<WriteReceiptSender>,
    /// The process-wide write slot the input holds until it is written.
    pub(crate) _permit: Option<switchy_async::sync::OwnedSemaphorePermit>,
    /// The terminal's own reply to its program: local input whose failure
    /// is reported, not taken as a broken terminal.
    pub(crate) reply: bool,
}

impl Input {
    fn partial(&self) -> Option<&Arc<PartialInput>> {
        self.answer.as_ref().and_then(WriteReceiptSender::partial)
    }

    fn answer(&mut self, result: Result<(), String>) {
        if let Some(answer) = self.answer.take() {
            let _ = answer.send(result);
        }
    }
}

/// A pane's inputs, delivered in order, one at a time.
pub(crate) struct Inputs {
    writer: Arc<PtyWriter>,
    /// The delivery its program stopped reading, with its input (already answered).
    stalled: Option<(Delivery, Input)>,
    /// Inputs nobody waits on, kept for when the program reads again.
    backlog: VecDeque<Input>,
    /// The bytes `backlog` holds, at most [`BACKLOG_LIMIT`].
    backlog_bytes: usize,
}

impl Inputs {
    pub(crate) fn new(writer: Arc<PtyWriter>) -> Self {
        Self {
            writer,
            stalled: None,
            backlog: VecDeque::new(),
            backlog_bytes: 0,
        }
    }

    /// Whether a delivery is waiting for the program to read.
    pub(crate) const fn stalled(&self) -> bool {
        self.stalled.is_some()
    }

    /// Deliver `input` (its answer says how that went), or, while a delivery
    /// is stalled, answer it at once or keep it for later.
    ///
    /// `retired` says whether the terminal no longer takes authorized input.
    ///
    /// # Errors
    /// The server's own local input failed to write: the terminal is broken.
    pub(crate) async fn offer(
        &mut self,
        mut input: Input,
        retired: &(dyn Fn() -> bool + Send + Sync),
    ) -> io::Result<()> {
        if self.stalled.is_some() {
            if input.partial().is_some() {
                // None of it is taken.
                input.answer(Ok(()));
            } else if input.answer.is_some() {
                input.answer(Err(NOT_READING.to_owned()));
            } else if self.backlog_bytes.saturating_add(input.bytes.len()) > BACKLOG_LIMIT {
                switchy_log::warn!(
                    bytes = input.bytes.len(),
                    kept = self.backlog_bytes,
                    "pane is not reading its input; input past its backlog dropped"
                );
            } else {
                self.backlog_bytes += input.bytes.len();
                self.backlog.push_back(input);
            }
            return Ok(());
        }
        self.deliver(input, retired).await
    }

    async fn deliver(
        &mut self,
        mut input: Input,
        retired: &(dyn Fn() -> bool + Send + Sync),
    ) -> io::Result<()> {
        if input.authority.is_some() && retired() {
            input.answer(Err("PTY input target retired".to_owned()));
            return Ok(());
        }
        let mut delivery = Delivery::start(
            &self.writer,
            input.authority.clone(),
            std::mem::take(&mut input.bytes),
        );
        if let Some(partial) = input.partial().cloned() {
            let (result, taken) = delivery.or_cut().await;
            partial.take(taken);
            let Some(result) = result else {
                input.answer(Ok(()));
                self.stalled = Some((delivery, input));
                return Ok(());
            };
            return Self::settle(input, result);
        }
        let Some(result) = delivery.until_stalled().await else {
            input.answer(Err(STALLED.to_owned()));
            self.stalled = Some((delivery, input));
            return Ok(());
        };
        Self::settle(input, result)
    }

    fn settle(mut input: Input, result: io::Result<()>) -> io::Result<()> {
        let local = input.authority.is_none() && !input.reply;
        match result {
            Ok(()) => {
                input.answer(Ok(()));
                Ok(())
            }
            Err(error) => {
                if input.reply {
                    switchy_log::debug!(%error, "terminal reply not written");
                }
                input.answer(Err(format!(
                    "PTY input write failed ({error}); do not replay"
                )));
                if local { Err(error) } else { Ok(()) }
            }
        }
    }

    /// Wait for the stalled delivery to end. Only while [`Self::stalled`].
    pub(crate) async fn unstalled(&mut self) -> io::Result<()> {
        match &mut self.stalled {
            Some((delivery, _)) => delivery.finish().await,
            None => std::future::pending().await,
        }
    }

    /// The stalled delivery ended with `result`: settle it, then deliver what
    /// waited behind it, until the program stops reading again.
    ///
    /// # Errors
    /// As [`Self::offer`].
    pub(crate) async fn resume(
        &mut self,
        result: io::Result<()>,
        retired: &(dyn Fn() -> bool + Send + Sync),
    ) -> io::Result<()> {
        if let Some((_, input)) = self.stalled.take() {
            Self::settle(input, result)?;
        }
        while self.stalled.is_none()
            && let Some(input) = self.backlog.pop_front()
        {
            self.backlog_bytes = self.backlog_bytes.saturating_sub(input.bytes.len());
            self.deliver(input, retired).await?;
        }
        if self.backlog.is_empty() {
            // A paste kept while the program did not read is not kept as capacity.
            self.backlog = VecDeque::new();
        }
        Ok(())
    }
}

/// Run `work` on the blocking pool.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> io::Result<T> {
    bmux_plugin_sdk::rt::spawn_blocking(work)
        .await
        .map_err(|error| io::Error::other(format!("PTY input worker failed: {error}")))
}

/// Write `bytes[offset..end]` with `lent`, flushing when it ends the input. `None` when a
/// signal interrupted the write before it took a byte: nothing is uncertain, so the caller
/// goes on (checking the input's authority again) rather than give up on the terminal.
fn write_piece(
    lent: &mut Lent,
    bytes: &[u8],
    offset: usize,
    end: usize,
    progress: &Progress,
) -> io::Result<Option<usize>> {
    let count = match lent.write(&bytes[offset..end]) {
        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
        Ok(count) => count,
        Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(None),
        Err(error) => return Err(error),
    };
    progress.step();
    // The last piece is flushed with it; revoked input never is.
    if count == end - offset && end == bytes.len() {
        flush(lent)?;
        progress.complete.store(true, Ordering::SeqCst);
    }
    Ok(Some(count))
}

/// Flush `lent`, again when a signal interrupts that.
fn flush(lent: &mut Lent) -> io::Result<()> {
    loop {
        match lent.flush() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            flushed => return flushed,
        }
    }
}

async fn deliver(
    writer: Arc<PtyWriter>,
    authority: Option<InputAuthority>,
    mut bytes: Vec<u8>,
    progress: Arc<Progress>,
) -> io::Result<()> {
    // Held for the whole input: no protocol reply interleaves with its bytes.
    // Most input (a keystroke) is one piece: when the writer is free, it is
    // taken and the piece written in one blocking job, checked just before
    // as every piece is. Only when the writer was busy (a reply being
    // written) does taking it wait, and the check then runs again once it
    // is held.
    if let Some(authority) = &authority {
        authority.check().await?;
        progress.step();
    }
    let done = Arc::clone(&progress);
    let (mut lent, returned, first) = blocking(move || {
        let (mut lent, held_at_once) = match writer.try_lend() {
            Some(lent) => (lent?, true),
            None => (writer.lend()?, false),
        };
        done.step();
        let end = if held_at_once { done.claim(0, bytes.len()) } else { 0 };
        let first = (end > 0).then(|| write_piece(&mut lent, &bytes, 0, end, &done));
        Ok::<_, io::Error>((lent, bytes, first))
    })
    .await??;
    bytes = returned;
    let mut offset = 0;
    if let Some(wrote) = first
        && let Some(count) = wrote?
    {
        offset = count;
    }
    // Every later piece (and a first one the wait for the writer held
    // back, or a signal interrupted) is checked again once the writer is held.
    while offset < bytes.len() && !progress.ends_at(offset) {
        // What is left of a piece whose caller was told that it arrives was already checked.
        if let Some(authority) = &authority
            && !progress.is_cut()
        {
            authority.check().await?;
            progress.step();
        }
        let end = progress.claim(offset, bytes.len());
        if end == offset {
            break;
        }
        let done = Arc::clone(&progress);
        let (back, returned, wrote) = blocking(move || {
            let wrote = write_piece(&mut lent, &bytes, offset, end, &done);
            (lent, bytes, wrote)
        })
        .await?;
        (lent, bytes) = (back, returned);
        if let Some(count) = wrote? {
            offset += count;
        }
    }
    // The last piece is flushed with it, but there was none, or it was cut off.
    if bytes.is_empty() || offset < bytes.len() {
        blocking(move || flush(&mut lent)).await??;
    }
    Ok(())
}

/// Deliver `bytes` as a pane's terminal would get them under `authority`,
/// appending what was written to `output`.
#[cfg(test)]
pub(crate) async fn deliver_into(
    authority: &InputAuthority,
    output: &mut Vec<u8>,
    bytes: &[u8],
) -> io::Result<()> {
    #[derive(Clone, Default)]
    struct Shared(Arc<switchy_thread::sync::Mutex<Vec<u8>>>);
    impl Write for Shared {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let written = Shared::default();
    let writer = PtyWriter::new(Box::new(written.clone()));
    let result = Delivery::start(&writer, Some(authority.clone()), bytes.to_vec())
        .finish()
        .await;
    output.extend_from_slice(&written.0.lock().unwrap());
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_test_support::wait::HANG_GUARD;
    use switchy_thread::sync::Mutex;

    /// A waiter dropped after the delivery ended (but before its caller took the result)
    /// leaves the outcome for the next waiter: the delivery is never polled again.
    #[switchy_async::test]
    async fn a_finished_delivery_hands_out_its_outcome_again() {
        let mut pending: Pending = Box::pin(async { Err(io::Error::other("broken pipe")) });
        let mut outcome = None;
        let first = settle_pending(&mut pending, &mut outcome).await.unwrap_err();
        let again = settle_pending(&mut pending, &mut outcome).await.unwrap_err();
        assert_eq!((first.kind(), first.to_string()), (again.kind(), again.to_string()));

        let mut pending: Pending = Box::pin(async { Ok(()) });
        let mut outcome = None;
        // Completed, then dropped before anyone looked.
        assert!(
            futures_poll_once(settle_pending(&mut pending, &mut outcome)).is_some(),
            "the delivery completes on its first poll"
        );
        assert!(settle_pending(&mut pending, &mut outcome).await.is_ok());
        assert!(settle_pending(&mut pending, &mut outcome).await.is_ok());
    }

    /// On a slow machine a delivery's task can run again long after its write: what is done
    /// counts before that, or a pane that read everything would be told to have stopped.
    #[switchy_async::test]
    async fn a_write_counts_before_the_delivery_runs_again() {
        /// Writes once the test lets go of the lock.
        struct Held(Arc<Mutex<()>>, Recording);
        impl Write for Held {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                drop(self.0.lock().unwrap());
                self.1.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.1.flush()
            }
        }
        let output = Output::default();
        let hold = Arc::new(Mutex::new(()));
        let held = Held(Arc::clone(&hold), Recording(output.clone()));
        let writer = PtyWriter::new(Box::new(held));
        let allowed = Arc::new(AtomicBool::new(true));
        let mut delivery =
            Delivery::start(&writer, Some(authority(&allowed, "denied")), b"line\n".to_vec());
        let holding = hold.lock().unwrap();
        // The write cannot end during this poll, however slow this thread is.
        assert!(futures_poll_once(&mut delivery.pending).is_none());
        drop(holding);
        // Its check, taking the writer, and the write.
        let started = switchy_time::Instant::now();
        while delivery.progress.steps.load(Ordering::SeqCst) < 3 {
            assert!(started.elapsed() < HANG_GUARD, "the write never counted");
            switchy_async::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(output.bytes(), b"line\n");
        while !delivery.progress.complete.load(Ordering::SeqCst) {
            assert!(started.elapsed() < HANG_GUARD, "the input never completed");
            switchy_async::time::sleep(Duration::from_millis(1)).await;
        }
        delivery.finish().await.unwrap();
    }

    /// While a delivery is stalled, input nobody waits on is kept up to the backlog limit and
    /// dropped past it; what was kept is delivered, in order, once the program reads again.
    #[switchy_async::test]
    async fn a_stalled_panes_backlog_is_bounded() {
        let output = Output::default();
        let mut inputs = Inputs::new(PtyWriter::new(Box::new(Recording(output.clone()))));
        let stalled_input = Input {
            bytes: Vec::new(),
            authority: None,
            answer: None,
            _permit: None,
            reply: false,
        };
        inputs.stalled = Some((
            Delivery {
                pending: Box::pin(async { Ok(()) }),
                outcome: None,
                progress: Arc::default(),
            },
            stalled_input,
        ));
        let input = |byte: u8, len: usize| Input {
            bytes: vec![byte; len],
            authority: None,
            answer: None,
            _permit: None,
            reply: false,
        };
        let never = || false;
        inputs.offer(input(b'a', BACKLOG_LIMIT / 2), &never).await.unwrap();
        inputs.offer(input(b'b', BACKLOG_LIMIT / 2), &never).await.unwrap();
        inputs.offer(input(b'c', 1), &never).await.unwrap();
        assert_eq!(inputs.backlog.len(), 2, "input past the limit is dropped");
        assert_eq!(inputs.backlog_bytes, BACKLOG_LIMIT);
        let result = inputs.unstalled().await;
        inputs.resume(result, &never).await.unwrap();
        let written = output.bytes();
        assert_eq!(written.len(), BACKLOG_LIMIT);
        assert!(written.ends_with(b"b") && !written.contains(&b'c'));
        assert_eq!(inputs.backlog_bytes, 0);
        assert_eq!(inputs.backlog.capacity(), 0);
    }

    /// Poll `future` once with a no-op waker, returning its output if ready.
    fn futures_poll_once<F: Future>(future: F) -> Option<F::Output> {
        let mut future = std::pin::pin!(future);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(output) => Some(output),
            std::task::Poll::Pending => None,
        }
    }

    /// What a test writer was given, shared with the test.
    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Output {
        fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    /// A terminal whose program reads everything at once.
    struct Recording(Output);

    impl Write for Recording {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn authority(allowed: &Arc<AtomicBool>, reason: &'static str) -> InputAuthority {
        let allowed = Arc::clone(allowed);
        InputAuthority::new(move || {
            std::future::ready(
                allowed
                    .load(Ordering::SeqCst)
                    .then_some(())
                    .ok_or(reason.into()),
            )
        })
    }

    async fn deliver_to(
        writer: impl Write + Send + 'static,
        authority: Option<InputAuthority>,
        bytes: &[u8],
    ) -> io::Result<()> {
        let writer = PtyWriter::new(Box::new(writer));
        Delivery::start(&writer, authority, bytes.to_vec())
            .finish()
            .await
    }

    #[switchy_async::test]
    async fn admitted_input_writes_literal_bytes() {
        let output = Output::default();
        let allowed = Arc::new(AtomicBool::new(true));
        deliver_to(
            Recording(output.clone()),
            Some(authority(&allowed, "denied")),
            b"\0\xff\n",
        )
        .await
        .unwrap();
        assert_eq!(output.bytes(), b"\0\xff\n");
        // Larger than a piece, and without an authority (local input).
        let large: Vec<u8> = (0..PIECE * 3 + 7)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let output = Output::default();
        deliver_to(Recording(output.clone()), None, &large).await.unwrap();
        assert_eq!(output.bytes(), large);
    }

    #[switchy_async::test]
    async fn queued_revocation_and_cancellation_prevent_writes() {
        for reason in ["admission revoked", "request cancelled"] {
            let allowed = Arc::new(AtomicBool::new(true));
            let authority = authority(&allowed, reason);
            authority.check().await.unwrap(); // ingress, before enqueue
            allowed.store(false, Ordering::SeqCst);
            let output = Output::default();
            assert!(
                deliver_to(Recording(output.clone()), Some(authority), b"queued")
                    .await
                    .is_err()
            );
            assert_eq!(output.bytes(), b"");
        }
    }

    #[switchy_async::test]
    async fn partial_write_revocation_stops_remaining_bytes_without_retry() {
        struct Partial {
            allowed: Arc<AtomicBool>,
            output: Output,
        }
        impl Write for Partial {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.output.0.lock().unwrap().push(bytes[0]);
                self.allowed.store(false, Ordering::SeqCst);
                Ok(1)
            }
            fn flush(&mut self) -> io::Result<()> {
                panic!("revoked input must not flush")
            }
        }
        let allowed = Arc::new(AtomicBool::new(true));
        let output = Output::default();
        let writer = Partial {
            allowed: Arc::clone(&allowed),
            output: output.clone(),
        };
        assert!(
            deliver_to(writer, Some(authority(&allowed, "revoked")), b"abc")
                .await
                .is_err()
        );
        assert_eq!(output.bytes(), b"a");
    }

    /// A signal that interrupts a write (or the flush) before it took a byte costs nothing: the
    /// input goes on, its authority checked again, instead of the pane being ended for it.
    #[switchy_async::test]
    async fn an_interrupted_write_goes_on() {
        /// Every other write and flush is interrupted; the others take one byte.
        struct Signalled {
            interrupt: bool,
            output: Output,
            revoke: Option<Arc<AtomicBool>>,
        }
        impl Signalled {
            fn interrupted(&mut self) -> io::Result<()> {
                self.interrupt = !self.interrupt;
                if self.interrupt {
                    if let Some(allowed) = &self.revoke {
                        allowed.store(false, Ordering::SeqCst);
                    }
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            }
        }
        impl Write for Signalled {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.interrupted()?;
                self.output.0.lock().unwrap().push(bytes[0]);
                Ok(1)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.interrupted()
            }
        }
        let allowed = Arc::new(AtomicBool::new(true));
        for authorized in [false, true] {
            let output = Output::default();
            let writer = Signalled {
                interrupt: false,
                output: output.clone(),
                revoke: None,
            };
            let authority = authorized.then(|| authority(&allowed, "denied"));
            deliver_to(writer, authority, b"abc").await.unwrap();
            assert_eq!(output.bytes(), b"abc");
        }
        // Revoked while interrupted: nothing is written.
        let output = Output::default();
        let writer = Signalled {
            interrupt: false,
            output: output.clone(),
            revoke: Some(Arc::clone(&allowed)),
        };
        let revoked = deliver_to(writer, Some(authority(&allowed, "revoked")), b"abc").await;
        assert!(revoked.is_err());
        assert_eq!(output.bytes(), b"");
    }

    /// Input whose delivery ends the authority (a program that exits on the
    /// Enter it was sent) was delivered: the write reports success.
    #[switchy_async::test]
    async fn input_that_ends_its_authority_once_delivered_succeeds() {
        struct ExitsOnInput {
            allowed: Arc<AtomicBool>,
            output: Output,
        }
        impl Write for ExitsOnInput {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.output.0.lock().unwrap().extend_from_slice(bytes);
                self.allowed.store(false, Ordering::SeqCst);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let allowed = Arc::new(AtomicBool::new(true));
        let output = Output::default();
        let writer = ExitsOnInput {
            allowed: Arc::clone(&allowed),
            output: output.clone(),
        };
        deliver_to(writer, Some(authority(&allowed, "exited")), b"\r")
            .await
            .unwrap();
        assert_eq!(output.bytes(), b"\r");
    }

    /// A terminal whose program reads nothing until `read` is sent, then everything.
    struct Deaf {
        reading: Option<switchy_thread::sync::mpsc::Receiver<()>>,
        output: Output,
    }

    impl Write for Deaf {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            // Waits as a terminal whose program does not read does.
            if let Some(reading) = self.reading.take() {
                reading.recv().map_err(io::Error::other)?;
            }
            self.output.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn deaf() -> (Arc<PtyWriter>, switchy_thread::sync::mpsc::Sender<()>, Output) {
        let (read, reading) = switchy_thread::sync::mpsc::channel();
        let output = Output::default();
        let writer = PtyWriter::new(Box::new(Deaf {
            reading: Some(reading),
            output: output.clone(),
        }));
        (writer, read, output)
    }

    fn answered(
        bytes: &[u8],
    ) -> (
        Input,
        switchy_async::sync::oneshot::Receiver<Result<(), String>>,
    ) {
        let (answer, answered) = switchy_async::sync::oneshot::channel();
        let allowed = Arc::new(AtomicBool::new(true));
        let input = Input {
            bytes: bytes.to_vec(),
            authority: Some(authority(&allowed, "denied")),
            answer: Some(WriteReceiptSender::Async(answer)),
            _permit: None,
            reply: false,
        };
        (input, answered)
    }

    fn unanswered(bytes: &[u8]) -> Input {
        Input {
            bytes: bytes.to_vec(),
            authority: None,
            answer: None,
            _permit: None,
            reply: false,
        }
    }

    /// Behind a program that stopped reading, input someone waits on is
    /// answered at once (and not delivered), so its requester never queues
    /// behind the program; input nobody waits on is kept, in order, and
    /// delivered once the program reads again.
    #[switchy_async::test]
    async fn a_stalled_pane_answers_new_input_at_once_and_keeps_the_rest_in_order() {
        let retired = || false;
        let (writer, read, output) = deaf();
        let mut inputs = Inputs::new(writer);
        let (first, first_answer) = answered(b"first");
        inputs.offer(first, &retired).await.unwrap();
        assert!(inputs.stalled());
        assert_eq!(first_answer.await.unwrap().unwrap_err(), STALLED);

        let (second, second_answer) = answered(b"second");
        inputs.offer(second, &retired).await.unwrap();
        assert_eq!(second_answer.await.unwrap().unwrap_err(), NOT_READING);
        // Input from a caller that reads no reply is answered input too: it is
        // refused here (freeing its write slot), not kept.
        let (mut discarded, _) = answered(b"discarded");
        discarded.answer = Some(WriteReceiptSender::Discard);
        inputs.offer(discarded, &retired).await.unwrap();
        inputs.offer(unanswered(b"third"), &retired).await.unwrap();
        inputs.offer(unanswered(b"fourth"), &retired).await.unwrap();
        assert_eq!(output.bytes(), b"");

        read.send(()).unwrap();
        let result = inputs.unstalled().await;
        inputs.resume(result, &retired).await.unwrap();
        assert!(!inputs.stalled());
        assert_eq!(output.bytes(), b"firstthirdfourth");

        // Reading again, the pane answers as it delivers.
        let (fifth, fifth_answer) = answered(b"fifth");
        inputs.offer(fifth, &retired).await.unwrap();
        assert_eq!(fifth_answer.await.unwrap(), Ok(()));
        assert_eq!(output.bytes(), b"firstthirdfourthfifth");
    }

    /// A partial input behind a program that stopped reading: its sender learns which bytes
    /// arrive, although its authority ends with its answer, and sending the rest again until
    /// it is taken delivers every byte once.
    #[switchy_async::test]
    async fn a_partial_input_says_what_arrives_and_the_rest_can_be_sent_again() {
        let retired = || false;
        let (writer, read, output) = deaf();
        let mut inputs = Inputs::new(writer);
        let whole: Vec<u8> = (0..PIECE * 3 + 7)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let partial = |from: usize| {
            let (answer, answered) = switchy_async::sync::oneshot::channel();
            let allowed = Arc::new(AtomicBool::new(true));
            let taken = Arc::new(PartialInput::default());
            let input = Input {
                bytes: whole[from..].to_vec(),
                authority: Some(authority(&allowed, "the invocation ended")),
                answer: Some(WriteReceiptSender::Partial(
                    Box::new(WriteReceiptSender::Async(answer)),
                    Arc::clone(&taken),
                )),
                _permit: None,
                reply: false,
            };
            (input, answered, taken, allowed)
        };

        let (input, answered, taken, allowed) = partial(0);
        inputs.offer(input, &retired).await.unwrap();
        assert_eq!(answered.await.unwrap(), Ok(()));
        assert_eq!(taken.settled(false), PIECE, "the piece being written");
        allowed.store(false, Ordering::SeqCst);

        let (input, answered, taken, _allowed) = partial(PIECE);
        inputs.offer(input, &retired).await.unwrap();
        assert_eq!(answered.await.unwrap(), Ok(()));
        assert_eq!(taken.settled(false), 0, "the program does not read");

        read.send(()).unwrap();
        let result = inputs.unstalled().await;
        inputs.resume(result, &retired).await.unwrap();
        assert_eq!(output.bytes(), whole[..PIECE], "nothing past what was taken");

        let (input, answered, taken, _allowed) = partial(PIECE);
        inputs.offer(input, &retired).await.unwrap();
        assert_eq!(answered.await.unwrap(), Ok(()));
        assert_eq!(taken.settled(false), whole.len() - PIECE);
        assert_eq!(output.bytes(), whole);
    }

    /// A terminal reply that cannot be written is reported, not taken as a
    /// broken terminal (the server's own input failing would end the pane).
    #[switchy_async::test]
    async fn a_failed_reply_does_not_break_the_terminal() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("EIO"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut inputs = Inputs::new(PtyWriter::new(Box::new(Broken)));
        let reply = Input {
            reply: true,
            ..unanswered(b"\x1b[?62c")
        };
        inputs.offer(reply, &|| false).await.unwrap();
        assert!(inputs.offer(unanswered(b"local"), &|| false).await.is_err());
    }

    /// Input to a retired terminal is refused, not written.
    #[switchy_async::test]
    async fn a_retired_terminal_refuses_authorized_input() {
        let (writer, _read, output) = deaf();
        let mut inputs = Inputs::new(writer);
        let (input, answer) = answered(b"late");
        inputs.offer(input, &|| true).await.unwrap();
        assert!(answer.await.unwrap().unwrap_err().contains("retired"));
        assert!(!inputs.stalled());
        assert_eq!(output.bytes(), b"");
    }

    /// A program that stops reading holds the write, not the executor: the
    /// delivery reports the stall while the write waits, and completes once
    /// the program reads again.
    #[switchy_async::test]
    async fn a_pane_that_stops_reading_stalls_its_delivery_not_the_executor() {
        let (writer, read, output) = deaf();
        let mut delivery = Delivery::start(&writer, None, b"typed".to_vec());
        assert!(delivery.until_stalled().await.is_none());
        assert_eq!(output.bytes(), b"");
        read.send(()).unwrap();
        delivery.finish().await.unwrap();
        assert_eq!(output.bytes(), b"typed");
    }
}
