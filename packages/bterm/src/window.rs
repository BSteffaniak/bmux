//! Latest-wins presentation mailbox between an attachment and the window's main thread.
//!
//! The attachment admits a frame ([`NativeOutput::present`]) and goes straight back to
//! its input: a frame still waiting for the main thread is replaced by a newer one. The
//! main thread outputs the newest frame and only then settles its receipt, which alone
//! commits interaction authority. Admission is never output success.

use bmux_error::{Result, bail, err};
use bmux_frontend_runtime::presentation::{
    PreparedDelivery, PresentationIdentity, PresentationReceipt,
};
use bterm_native_platform::PlatformProxy;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const OUTPUT_TIMEOUT: Duration = Duration::from_secs(10);
const TELEMETRY_WINDOW: usize = 128;

/// One UI-serviced output attempt, not an input-to-display latency measurement.
/// Retained only with `BTERM_RENDER_TELEMETRY=1`; the history is capped at 128.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputTelemetrySample {
    pub identity: PresentationIdentity,
    /// From admission into the mailbox until UI service begins, including wake delay.
    pub queue_ns: u64,
    /// Complete output callback, before the receipt is settled.
    pub output_ns: u64,
    pub renderer: Option<bterm_native_renderer::FrameTelemetry>,
    pub succeeded: bool,
}

#[derive(Default)]
struct OutputTelemetry {
    attempts: u64,
    /// Frames replaced in the mailbox by a newer one before the main thread took them.
    superseded: u64,
    samples: std::collections::VecDeque<OutputTelemetrySample>,
}
impl OutputTelemetry {
    fn record(&mut self, sample: OutputTelemetrySample) {
        self.attempts = self.attempts.saturating_add(1);
        if self.samples.len() == TELEMETRY_WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }
}
type SharedTelemetry = Option<Arc<Mutex<OutputTelemetry>>>;

fn elapsed_ns(start: Option<Instant>) -> u64 {
    start.map_or(0, |start| {
        u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
    })
}

#[derive(Default)]
struct Lifecycle {
    closed: bool,
}

/// A clipboard request's completion gate: a request its waiter gave up on (or a closed
/// window's) never reaches OS IO.
#[derive(Default)]
struct Transaction {
    cancelled: bool,
    completed: bool,
}

impl Transaction {
    /// Run `output` unless the window closed, the waiter cancelled, or `deadline` passed.
    #[cfg(test)]
    fn output(
        &mut self,
        closed: bool,
        deadline: Instant,
        output: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let blocker = if closed {
            Some("native output receiver is closed")
        } else if self.cancelled {
            Some("native presentation transaction was cancelled")
        } else if Instant::now() >= deadline {
            Some("native presentation deadline expired before output")
        } else {
            None
        };
        if let Some(blocker) = blocker {
            self.cancelled = true;
            Err(blocker.into())
        } else {
            let result = output();
            self.completed = true;
            result
        }
    }
}

/// The frame waiting for the main thread, at most one.
type Mailbox = Arc<Mutex<Option<PendingOutput>>>;

/// One admitted frame and the receipt it owes. Use `present` to output it; dropping it
/// unpresented settles the receipt as failed.
pub struct PendingOutput {
    delivery: PreparedDelivery,
    receipt: Option<PresentationReceipt>,
    lifecycle: Arc<Mutex<Lifecycle>>,
    telemetry: SharedTelemetry,
    queued_at: Option<Instant>,
}

impl PendingOutput {
    /// Identity of the queued candidate; inspecting it does not accept output.
    #[must_use]
    pub fn identity(&self) -> PresentationIdentity {
        self.delivery.identity
    }

    /// Output the frame with `output` (unless the window closed) and settle its receipt
    /// with the actual result.
    pub fn present(
        self,
        output: impl FnOnce(&PreparedDelivery) -> Result<(), String>,
    ) -> Result<(), String> {
        self.present_with_telemetry(|delivery, _| output(delivery))
    }

    /// Associate an optional renderer attempt with this exact transaction. Diagnostics
    /// never affect acceptance; callers must still return actual synchronous output.
    pub fn present_with_telemetry(
        mut self,
        output: impl FnOnce(
            &PreparedDelivery,
            &mut Option<bterm_native_renderer::FrameTelemetry>,
        ) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut renderer = None;
        let queue_ns = elapsed_ns(self.queued_at);
        let output_start = self.telemetry.as_ref().map(|_| Instant::now());
        let result = match self.lifecycle.lock() {
            Ok(lifecycle) if lifecycle.closed => Err("native output receiver is closed".into()),
            Ok(lifecycle) => {
                drop(lifecycle);
                output(&self.delivery, &mut renderer)
            }
            Err(_) => Err("native presentation synchronization failed".into()),
        };
        let result = result.map_err(|error| {
            format!(
                "presentation {:?} rejected: {error}",
                self.delivery.identity
            )
        });
        let sample = OutputTelemetrySample {
            identity: self.delivery.identity,
            queue_ns,
            output_ns: elapsed_ns(output_start),
            renderer,
            succeeded: result.is_ok(),
        };
        if let Some(receipt) = self.receipt.take() {
            match &result {
                Ok(()) => receipt.presented(),
                Err(error) => receipt.failed(error.clone()),
            }
        }
        // Receipt/authority are independent of diagnostic retention or export.
        if let Some(telemetry) = &self.telemetry
            && let Ok(mut telemetry) = telemetry.lock()
        {
            telemetry.record(sample);
        }
        result
    }

    /// A newer frame replaced this one before the main thread took it.
    fn supersede(mut self) {
        if let Some(receipt) = self.receipt.take() {
            receipt.superseded();
        }
    }
}

struct PendingClipboard {
    request: bmux_cli::attach::NativeClipboardRequest,
    receipt: mpsc::SyncSender<Result<Option<String>, String>>,
    transaction: Arc<Mutex<Transaction>>,
    deadline: Instant,
}

/// Cloneable attachment-side half: admits frames into the single-slot mailbox (latest
/// wins) and never waits for their output.
#[derive(Clone)]
pub struct NativeOutput {
    mailbox: Mailbox,
    clipboard: mpsc::SyncSender<PendingClipboard>,
    lifecycle: Arc<Mutex<Lifecycle>>,
    telemetry: SharedTelemetry,
    wake: Arc<dyn Fn() -> Result<()> + Send + Sync>,
}

/// Main-thread receiving half. Dropping it rejects pending output, not runtime
/// execution. No caller can turn its queue admission into output success.
pub struct NativeOutputReceiver {
    mailbox: Mailbox,
    clipboard: mpsc::Receiver<PendingClipboard>,
    lifecycle: Arc<Mutex<Lifecycle>>,
    telemetry: SharedTelemetry,
}

#[must_use]
pub fn output_channel(wake: PlatformProxy) -> (NativeOutput, NativeOutputReceiver) {
    output_channel_with_wake(Arc::new(move || {
        wake.wake().map_err(bmux_error::Error::new)
    }))
}

fn output_channel_with_wake(
    wake: Arc<dyn Fn() -> Result<()> + Send + Sync>,
) -> (NativeOutput, NativeOutputReceiver) {
    let mailbox = Arc::new(Mutex::new(None));
    let (clipboard_tx, clipboard_rx) = mpsc::sync_channel(1);
    let lifecycle = Arc::new(Mutex::new(Lifecycle::default()));
    let telemetry = std::env::var_os("BTERM_RENDER_TELEMETRY")
        .is_some_and(|value| value == "1")
        .then(|| Arc::new(Mutex::new(OutputTelemetry::default())));
    (
        NativeOutput {
            mailbox: Arc::clone(&mailbox),
            clipboard: clipboard_tx,
            lifecycle: Arc::clone(&lifecycle),
            telemetry: telemetry.clone(),
            wake,
        },
        NativeOutputReceiver {
            mailbox,
            clipboard: clipboard_rx,
            lifecycle,
            telemetry,
        },
    )
}

impl NativeOutput {
    /// Wake the main thread to observe worker completion or failure.
    pub fn wake(&self) -> Result<()> {
        (self.wake)()
    }

    /// Admit `delivery` for the main thread to output, replacing (and superseding) a frame
    /// it has not taken yet, and wake it. Returns at once: `receipt` is settled after the
    /// actual output, or as failed or superseded.
    ///
    /// # Errors
    /// The window has closed, or it could not be woken (the frame is then withdrawn
    /// unless the main thread already took it, which settles it itself).
    pub fn present(&self, delivery: PreparedDelivery, receipt: PresentationReceipt) -> Result<()> {
        let identity = delivery.identity;
        let pending = PendingOutput {
            delivery,
            receipt: Some(receipt),
            lifecycle: Arc::clone(&self.lifecycle),
            telemetry: self.telemetry.clone(),
            queued_at: self.telemetry.as_ref().map(|_| Instant::now()),
        };
        let replaced = {
            let mut mailbox = self
                .mailbox
                .lock()
                .map_err(|_| err!("native output mailbox failed"))?;
            // Checked under the mailbox lock: a window closing now either is seen here, or
            // empties the mailbox after this frame went in.
            if self.closed()? {
                drop(mailbox);
                // Dropping it settles its receipt as failed.
                drop(pending);
                bail!("native window detached");
            }
            mailbox.replace(pending)
        };
        // Settled outside the mailbox lock: settlement takes the authority's.
        if let Some(replaced) = replaced {
            replaced.supersede();
            if let Some(telemetry) = &self.telemetry
                && let Ok(mut telemetry) = telemetry.lock()
            {
                telemetry.superseded = telemetry.superseded.saturating_add(1);
            }
        }
        if let Err(error) = (self.wake)() {
            let withdrawn = self
                .mailbox
                .lock()
                .ok()
                .and_then(|mut slot| slot.take_if(|pending| pending.identity() == identity));
            if withdrawn.is_some() {
                // Dropping it settles its receipt as failed.
                drop(withdrawn);
                return Err(error);
            }
            // An already-dispatched UI event took the frame; its output settles it.
        }
        Ok(())
    }

    /// Admit `delivery` and wait (bounded) for its actual output: a synchronous
    /// presenter's view of [`Self::present`], for producers that keep one frame in flight.
    ///
    /// # Errors
    /// The frame was not shown (failed, superseded, detached or timed out).
    pub fn present_and_wait(&self, delivery: PreparedDelivery) -> Result<()> {
        use bmux_frontend_runtime::presentation::PresentationOutcome;
        let (settled, outcome) = mpsc::sync_channel(1);
        let receipt = PresentationReceipt::new(delivery.identity, move |outcome| {
            let _ = settled.send(outcome);
        });
        self.present(delivery, receipt)?;
        match outcome.recv_timeout(OUTPUT_TIMEOUT) {
            Ok(PresentationOutcome::Presented) => Ok(()),
            Ok(PresentationOutcome::Superseded) => bail!("native presentation was superseded"),
            Ok(PresentationOutcome::Failed(error)) => Err(bmux_error::Error::msg(error)),
            Err(_) => bail!("native presentation timed out"),
        }
    }

    fn clipboard(
        &self,
        request: bmux_cli::attach::NativeClipboardRequest,
    ) -> Result<Option<String>> {
        let deadline = Instant::now() + OUTPUT_TIMEOUT;
        self.check(deadline)?;
        if let bmux_cli::attach::NativeClipboardRequest::WriteText(text)
        | bmux_cli::attach::NativeClipboardRequest::WritePrimary(text) = &request
            && text.len() > bterm_native_platform::clipboard::MAX_CLIPBOARD_BYTES
        {
            bail!("native clipboard payload exceeds transfer budget");
        }
        let (receipt, response) = mpsc::sync_channel(1);
        let transaction = Arc::new(Mutex::new(Transaction::default()));
        self.clipboard
            .try_send(PendingClipboard {
                request,
                receipt,
                transaction: Arc::clone(&transaction),
                deadline,
            })
            .map_err(|_| err!("native clipboard request queue is unavailable"))?;
        if let Err(error) = self.wake() {
            if cancel(&transaction) {
                return Err(error);
            }
            // Clipboard service may complete through an already-dispatched UI
            // event; a subsequent wake failure cannot replace its actual result.
            return response
                .recv()
                .map_err(|_| err!("native clipboard receipt lost"))?
                .map_err(bmux_error::Error::msg);
        }
        loop {
            if let Err(error) = self.check(deadline) {
                if cancel(&transaction) {
                    return Err(error);
                }
                return response
                    .recv()
                    .map_err(|_| err!("native clipboard receipt lost"))?
                    .map_err(bmux_error::Error::msg);
            }
            match response.recv_timeout(Duration::from_millis(10)) {
                Ok(result) => return result.map_err(bmux_error::Error::msg),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("native clipboard request rejected")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    pub(crate) fn clipboard_request(
        &self,
        request: bmux_cli::attach::NativeClipboardRequest,
    ) -> Result<Option<String>> {
        self.clipboard(request)
    }

    fn closed(&self) -> Result<bool> {
        Ok(self
            .lifecycle
            .lock()
            .map_err(|_| err!("native output lifecycle failed"))?
            .closed)
    }

    fn check(&self, deadline: Instant) -> Result<()> {
        if self.closed()? {
            bail!("native window detached");
        }
        if Instant::now() >= deadline {
            bail!("native presentation timed out");
        }
        Ok(())
    }
}

fn cancel(transaction: &Mutex<Transaction>) -> bool {
    if let Ok(mut transaction) = transaction.lock() {
        if transaction.completed {
            return false;
        }
        transaction.cancelled = true;
    }
    true
}

impl NativeOutputReceiver {
    /// Bounded, oldest-first UI-serviced attempts. Disabled diagnostics return empty.
    /// Admission failures and dropped/unserviced deliveries are not output attempts.
    pub fn telemetry_samples(&self) -> Vec<OutputTelemetrySample> {
        self.telemetry
            .as_ref()
            .and_then(|telemetry| {
                telemetry
                    .lock()
                    .ok()
                    .map(|telemetry| telemetry.samples.iter().copied().collect())
            })
            .unwrap_or_default()
    }

    /// Lifetime count and latest UI-serviced attempt, without allocating an export.
    pub fn latest_telemetry(&self) -> Option<(u64, OutputTelemetrySample)> {
        let telemetry = self.telemetry.as_ref()?.lock().ok()?;
        Some((telemetry.attempts, *telemetry.samples.back()?))
    }

    /// Frames replaced in the mailbox before the main thread took them (diagnostics only).
    pub fn superseded_count(&self) -> u64 {
        self.telemetry
            .as_ref()
            .and_then(|telemetry| telemetry.lock().ok().map(|telemetry| telemetry.superseded))
            .unwrap_or(0)
    }
    /// Service explicit reducer clipboard requests on the event-loop thread.
    /// Cancellation is checked before OS IO; clipboard text is never logged.
    pub(crate) fn service_clipboard(
        &self,
        clipboard: &mut Result<
            bterm_native_platform::clipboard::Clipboard,
            bterm_native_platform::clipboard::ClipboardError,
        >,
    ) {
        if let Ok(pending) = self.clipboard.try_recv() {
            let result = match (self.lifecycle.lock(), pending.transaction.lock()) {
                (Ok(lifecycle), Ok(mut transaction)) => {
                    if lifecycle.closed
                        || transaction.cancelled
                        || Instant::now() >= pending.deadline
                    {
                        transaction.cancelled = true;
                        Err("native clipboard request expired or detached".into())
                    } else {
                        let result = match clipboard {
                            Ok(clipboard) => match pending.request {
                                bmux_cli::attach::NativeClipboardRequest::ReadText => {
                                    clipboard.read_text().map(Some)
                                }
                                bmux_cli::attach::NativeClipboardRequest::WriteText(text) => {
                                    clipboard.write_text(text).map(|()| None)
                                }
                                bmux_cli::attach::NativeClipboardRequest::ReadPrimary => {
                                    clipboard.read_primary()
                                }
                                bmux_cli::attach::NativeClipboardRequest::WritePrimary(text) => {
                                    clipboard.write_primary(&text).map(|()| None)
                                }
                            }
                            .map_err(|error| format!("native clipboard: {error:?}")),
                            Err(error) => Err(format!("native clipboard: {error:?}")),
                        };
                        transaction.completed = true;
                        result
                    }
                }
                _ => Err("native clipboard synchronization failed".into()),
            };
            let _ = pending.receipt.send(result);
        }
    }
    /// Take the newest admitted frame, if one is waiting.
    pub fn try_recv(&self) -> Option<PendingOutput> {
        self.mailbox.lock().ok()?.take()
    }
    /// Refuse further frames; one still waiting is settled as failed.
    pub fn close(&self) {
        if let Ok(mut lifecycle) = self.lifecycle.lock() {
            lifecycle.closed = true;
        }
        let pending = self.mailbox.lock().ok().and_then(|mut slot| slot.take());
        drop(pending);
    }
}
impl Drop for NativeOutputReceiver {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_frontend_runtime::presentation::PresentationOutcome;

    // Delivery construction belongs to the retained compositor. The mailbox can be
    // checked without inventing a second scene model.
    fn delivery_at(revision: u64) -> PreparedDelivery {
        use bmux_tui::{damage::Damage, geometry::Rect, presentation::PresentationState};
        PreparedDelivery {
            identity: PresentationIdentity {
                epoch: Default::default(),
                attached_id: Default::default(),
                revision,
                viewport_generation: 1,
            },
            pointer_shape: None,
            prepared: Arc::new(
                PresentationState::new(Rect::new(0, 0, 1, 1))
                    .prepare(Damage::Full, |_| {})
                    .unwrap(),
            ),
        }
    }

    fn delivery() -> PreparedDelivery {
        delivery_at(1)
    }

    type Outcomes = Arc<Mutex<Vec<(u64, PresentationOutcome)>>>;

    fn receipt(outcomes: &Outcomes, revision: u64) -> PresentationReceipt {
        let outcomes = Arc::clone(outcomes);
        PresentationReceipt::new(delivery_at(revision).identity, move |outcome| {
            outcomes.lock().unwrap().push((revision, outcome));
        })
    }

    fn queued() -> (NativeOutput, NativeOutputReceiver, mpsc::Receiver<()>) {
        let (notify, notification) = mpsc::sync_channel(16);
        let (output, receiver) = output_channel_with_wake(Arc::new(move || {
            let _ = notify.try_send(());
            Ok(())
        }));
        (output, receiver, notification)
    }

    fn with_telemetry(output: &mut NativeOutput, receiver: &mut NativeOutputReceiver) {
        let telemetry = Arc::new(Mutex::new(OutputTelemetry::default()));
        output.telemetry = Some(Arc::clone(&telemetry));
        receiver.telemetry = Some(telemetry);
    }

    #[test]
    fn admission_returns_at_once_and_receipt_waits_for_output() {
        let (output, receiver, notification) = queued();
        let outcomes = Outcomes::default();
        output.present(delivery(), receipt(&outcomes, 1)).unwrap();
        notification
            .try_recv()
            .expect("admission wakes the main thread");
        assert!(
            outcomes.lock().unwrap().is_empty(),
            "admission is not output"
        );
        receiver.try_recv().unwrap().present(|_| Ok(())).unwrap();
        assert_eq!(
            *outcomes.lock().unwrap(),
            [(1, PresentationOutcome::Presented)]
        );
        assert!(receiver.try_recv().is_none());
    }

    #[test]
    fn newer_frame_supersedes_an_untaken_one() {
        let (mut output, mut receiver, _notification) = queued();
        with_telemetry(&mut output, &mut receiver);
        let outcomes = Outcomes::default();
        output
            .present(delivery_at(1), receipt(&outcomes, 1))
            .unwrap();
        output
            .present(delivery_at(2), receipt(&outcomes, 2))
            .unwrap();
        assert_eq!(
            *outcomes.lock().unwrap(),
            [(1, PresentationOutcome::Superseded)]
        );
        let pending = receiver.try_recv().unwrap();
        assert_eq!(pending.identity().revision, 2);
        pending.present(|_| Ok(())).unwrap();
        assert_eq!(
            outcomes.lock().unwrap().last(),
            Some(&(2, PresentationOutcome::Presented))
        );
        assert_eq!(receiver.superseded_count(), 1);
    }

    #[test]
    fn producer_admits_while_the_main_thread_outputs() {
        // The attachment is never blocked by a frame being drawn: it can admit the
        // next one while the previous is still in the output callback.
        let (output, receiver, _notification) = queued();
        let outcomes = Outcomes::default();
        output
            .present(delivery_at(1), receipt(&outcomes, 1))
            .unwrap();
        let pending = receiver.try_recv().unwrap();
        let producer = output.clone();
        let during = Arc::clone(&outcomes);
        pending
            .present(|_| {
                producer
                    .present(delivery_at(2), receipt(&during, 2))
                    .unwrap();
                Ok(())
            })
            .unwrap();
        assert_eq!(receiver.try_recv().unwrap().identity().revision, 2);
    }

    #[test]
    fn backend_failure_settles_the_receipt_with_frame_identity() {
        let (output, receiver, _notification) = queued();
        let outcomes = Outcomes::default();
        output.present(delivery(), receipt(&outcomes, 1)).unwrap();
        let error = receiver
            .try_recv()
            .unwrap()
            .present(|_| Err("GPU device lost: test backend failure".into()))
            .unwrap_err();
        assert!(error.contains("GPU device lost: test backend failure"));
        assert!(error.contains("viewport_generation"));
        assert!(error.contains("revision"));
        assert_eq!(
            *outcomes.lock().unwrap(),
            [(1, PresentationOutcome::Failed(error))]
        );
    }

    #[test]
    fn dropping_pending_settles_failed() {
        let (output, receiver, _notification) = queued();
        let outcomes = Outcomes::default();
        output.present(delivery(), receipt(&outcomes, 1)).unwrap();
        drop(receiver.try_recv().unwrap());
        assert!(matches!(
            outcomes.lock().unwrap().as_slice(),
            [(1, PresentationOutcome::Failed(_))]
        ));
    }

    #[test]
    fn closing_rejects_waiting_and_later_frames_without_backend() {
        let (output, receiver, _notification) = queued();
        let outcomes = Outcomes::default();
        output
            .present(delivery_at(1), receipt(&outcomes, 1))
            .unwrap();
        let taken = {
            output
                .present(delivery_at(2), receipt(&outcomes, 2))
                .unwrap();
            receiver.try_recv().unwrap()
        };
        receiver.close();
        assert!(
            taken
                .present(|_| panic!("closed output reached backend"))
                .is_err()
        );
        assert!(
            output
                .present(delivery_at(3), receipt(&outcomes, 3))
                .is_err()
        );
        assert!(receiver.try_recv().is_none());
        let outcomes = outcomes.lock().unwrap();
        assert_eq!(outcomes[0], (1, PresentationOutcome::Superseded));
        assert!(matches!(outcomes[1], (2, PresentationOutcome::Failed(_))));
        assert!(matches!(outcomes[2], (3, PresentationOutcome::Failed(_))));
    }

    #[test]
    fn close_settles_a_frame_still_waiting() {
        let (output, receiver, _notification) = queued();
        let outcomes = Outcomes::default();
        output.present(delivery(), receipt(&outcomes, 1)).unwrap();
        receiver.close();
        assert!(matches!(
            outcomes.lock().unwrap().as_slice(),
            [(1, PresentationOutcome::Failed(_))]
        ));
    }

    #[test]
    fn wake_failure_withdraws_an_untaken_frame() {
        let (output, receiver) = output_channel_with_wake(Arc::new(|| bail!("wake failed")));
        let outcomes = Outcomes::default();
        assert_eq!(
            output
                .present(delivery(), receipt(&outcomes, 1))
                .unwrap_err()
                .to_string(),
            "wake failed",
        );
        assert!(receiver.try_recv().is_none());
        assert!(matches!(
            outcomes.lock().unwrap().as_slice(),
            [(1, PresentationOutcome::Failed(_))]
        ));
    }

    #[test]
    fn wake_failure_after_the_main_thread_took_the_frame_keeps_its_output() {
        for backend in [Ok(()), Err("completed backend failure".to_string())] {
            let receiver_slot = Arc::new(Mutex::new(None::<NativeOutputReceiver>));
            let wake_receiver = Arc::clone(&receiver_slot);
            let observed = Arc::new(Mutex::new(None));
            let wake_observed = Arc::clone(&observed);
            let (output, receiver) = output_channel_with_wake(Arc::new(move || {
                // Deterministically complete through the existing receiver before
                // returning the wake failure; no scheduling delays or sleeps.
                let guard = wake_receiver.lock().unwrap();
                let pending = guard.as_ref().unwrap().try_recv().unwrap();
                *wake_observed.lock().unwrap() = Some(pending.present(|_| backend.clone()));
                bail!("wake failed after output");
            }));
            *receiver_slot.lock().unwrap() = Some(receiver);
            let outcomes = Outcomes::default();
            assert!(output.present(delivery(), receipt(&outcomes, 1)).is_ok());
            let observed = observed.lock().unwrap().take().unwrap();
            let settled = outcomes.lock().unwrap()[0].1.clone();
            match observed {
                Ok(()) => assert_eq!(settled, PresentationOutcome::Presented),
                Err(error) => assert_eq!(settled, PresentationOutcome::Failed(error)),
            }
        }
    }

    #[test]
    fn present_and_wait_returns_the_actual_output() {
        for backend in [Ok(()), Err("stale viewport".to_string())] {
            let (output, receiver, notification) = queued();
            let worker = std::thread::spawn(move || output.present_and_wait(delivery()));
            notification
                .recv_timeout(bmux_test_support::wait::HANG_GUARD)
                .unwrap();
            let result = receiver.try_recv().unwrap().present(|_| backend.clone());
            let waited = worker.join().unwrap().map_err(|error| error.to_string());
            assert_eq!(waited, result);
        }
    }

    #[test]
    fn output_telemetry_is_bounded_and_preserves_exact_identity_and_outcome() {
        let mut telemetry = OutputTelemetry::default();
        let mut identity = delivery().identity;
        for revision in 1..=256 {
            identity.revision = revision;
            identity.viewport_generation = revision + 1;
            telemetry.record(OutputTelemetrySample {
                identity,
                queue_ns: 3,
                output_ns: 5,
                renderer: None,
                succeeded: revision % 2 == 0,
            });
        }
        assert_eq!(telemetry.attempts, 256);
        assert_eq!(telemetry.samples.len(), TELEMETRY_WINDOW);
        assert_eq!(telemetry.samples.front().unwrap().identity.revision, 129);
        let last = telemetry.samples.back().unwrap();
        assert_eq!(last.identity.revision, 256);
        assert_eq!(last.identity.viewport_generation, 257);
        assert!(last.succeeded);
        assert_eq!((last.queue_ns, last.output_ns), (3, 5));
    }

    #[test]
    fn renderer_failure_is_correlated_without_changing_receipt() {
        let (mut output, mut receiver, _notification) = queued();
        with_telemetry(&mut output, &mut receiver);
        let identity = delivery().identity;
        let outcomes = Outcomes::default();
        output.present(delivery(), receipt(&outcomes, 1)).unwrap();
        let frame = bterm_native_renderer::FrameTelemetry {
            surface_acquire_ns: 17,
            gpu_wait_ns: 23,
            ..Default::default()
        };
        let mut pending = receiver.try_recv().unwrap();
        pending.queued_at = Some(Instant::now() - Duration::from_millis(2));
        let result = pending.present_with_telemetry(|_, sample| {
            *sample = Some(frame);
            Err("test failure".into())
        });
        assert_eq!(
            outcomes.lock().unwrap()[0],
            (1, PresentationOutcome::Failed(result.unwrap_err()))
        );
        let samples = receiver.telemetry_samples();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].identity, identity);
        assert_eq!(samples[0].renderer, Some(frame));
        assert!(samples[0].queue_ns >= 2_000_000);
        assert!(!samples[0].succeeded);
        assert_eq!(receiver.latest_telemetry(), Some((1, samples[0])));
    }

    #[test]
    fn closed_output_never_inherits_renderer_sample() {
        let (mut output, mut receiver, _notification) = queued();
        with_telemetry(&mut output, &mut receiver);
        let outcomes = Outcomes::default();
        output.present(delivery(), receipt(&outcomes, 1)).unwrap();
        let pending = receiver.try_recv().unwrap();
        receiver.lifecycle.lock().unwrap().closed = true;
        assert!(
            pending
                .present_with_telemetry(|_, _| panic!("closed backend"))
                .is_err()
        );
        let samples = receiver.telemetry_samples();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].renderer, None);
        assert!(!samples[0].succeeded);
    }

    #[test]
    fn disabled_diagnostics_do_not_retain_output_samples() {
        let (mut output, mut receiver, _notification) = queued();
        output.telemetry = None;
        receiver.telemetry = None;
        let outcomes = Outcomes::default();
        output.present(delivery(), receipt(&outcomes, 1)).unwrap();
        output
            .present(delivery_at(2), receipt(&outcomes, 2))
            .unwrap();
        receiver.try_recv().unwrap().present(|_| Ok(())).unwrap();
        assert_eq!(receiver.telemetry_samples().len(), 0);
        assert_eq!(receiver.latest_telemetry(), None);
        assert_eq!(receiver.superseded_count(), 0);
        assert_eq!(elapsed_ns(None), 0);
    }

    #[test]
    fn wake_failure_before_service_cancels_clipboard() {
        let (output, receiver) = output_channel_with_wake(Arc::new(|| bail!("wake failed")));
        assert_eq!(
            output
                .clipboard_request(bmux_cli::attach::NativeClipboardRequest::ReadText)
                .unwrap_err()
                .to_string(),
            "wake failed",
        );
        let pending = receiver.clipboard.try_recv().unwrap();
        assert!(pending.transaction.lock().unwrap().cancelled);
        assert!(!pending.transaction.lock().unwrap().completed);
    }

    #[test]
    fn transaction_blockers_are_distinct_and_never_reach_backend() {
        let future = Instant::now() + bmux_test_support::wait::HANG_GUARD;
        let mut closed = Transaction::default();
        assert_eq!(
            closed.output(true, future, || panic!("closed output")),
            Err("native output receiver is closed".into())
        );
        let mut cancelled = Transaction {
            cancelled: true,
            completed: false,
        };
        assert_eq!(
            cancelled.output(false, future, || panic!("cancelled output")),
            Err("native presentation transaction was cancelled".into())
        );
        let mut expired = Transaction::default();
        assert_eq!(
            expired.output(false, Instant::now(), || panic!("expired output")),
            Err("native presentation deadline expired before output".into())
        );
    }

    #[test]
    fn completed_output_cannot_be_reclassified_as_timeout() {
        let transaction = Mutex::new(Transaction::default());
        transaction
            .lock()
            .unwrap()
            .output(
                false,
                Instant::now() + bmux_test_support::wait::HANG_GUARD,
                || Ok(()),
            )
            .unwrap();
        assert!(!cancel(&transaction));
        assert!(!transaction.lock().unwrap().cancelled);
    }

    #[test]
    fn wake_failure_after_clipboard_completion_preserves_actual_receipt() {
        for backend in [
            Ok(Some("read result".to_string())),
            Err("clipboard failure".to_string()),
        ] {
            let receiver_slot = Arc::new(Mutex::new(None::<NativeOutputReceiver>));
            let wake_receiver = Arc::clone(&receiver_slot);
            let expected = backend.clone();
            let (output, receiver) = output_channel_with_wake(Arc::new(move || {
                let guard = wake_receiver.lock().unwrap();
                let receiver = guard.as_ref().unwrap();
                let pending = receiver.clipboard.try_recv().unwrap();
                // Mock only OS clipboard IO, not queueing or the completion gate.
                // Service and send the actual result before wake reports failure.
                let result = {
                    let lifecycle = receiver.lifecycle.lock().unwrap();
                    let mut transaction = pending.transaction.lock().unwrap();
                    transaction
                        .output(lifecycle.closed, pending.deadline, || {
                            backend.clone().map(|_| ())
                        })
                        .map(|()| backend.clone().unwrap())
                };
                pending.receipt.send(result).unwrap();
                bail!("wake failed after clipboard service");
            }));
            *receiver_slot.lock().unwrap() = Some(receiver);
            let actual = output
                .clipboard_request(bmux_cli::attach::NativeClipboardRequest::ReadText)
                .map_err(|error| error.to_string());
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn clipboard_queue_admission_is_not_service_success() {
        let (output, receiver, notification) = queued();
        let worker = std::thread::spawn(move || {
            output.clipboard_request(bmux_cli::attach::NativeClipboardRequest::ReadText)
        });
        notification
            .recv_timeout(bmux_test_support::wait::HANG_GUARD)
            .unwrap();
        assert!(!worker.is_finished());
        receiver.service_clipboard(&mut Err(
            bterm_native_platform::clipboard::ClipboardError::Unavailable,
        ));
        assert!(worker.join().unwrap().is_err());
    }

    #[test]
    fn close_releases_queued_clipboard_request_without_os_io() {
        let (output, receiver, notification) = queued();
        let worker = std::thread::spawn(move || {
            output.clipboard_request(bmux_cli::attach::NativeClipboardRequest::WriteText(
                "private".into(),
            ))
        });
        notification
            .recv_timeout(bmux_test_support::wait::HANG_GUARD)
            .unwrap();
        receiver.close();
        assert!(worker.join().unwrap().is_err());
        receiver.service_clipboard(&mut Err(
            bterm_native_platform::clipboard::ClipboardError::Unavailable,
        ));
    }

    #[test]
    fn cancellation_is_sticky() {
        let transaction = Mutex::new(Transaction::default());
        cancel(&transaction);
        assert!(transaction.lock().unwrap().cancelled);
        cancel(&transaction);
        assert!(transaction.lock().unwrap().cancelled);
    }

    #[test]
    fn closed_or_expired_output_never_invokes_backend() {
        let mut transaction = Transaction::default();
        let mut called = false;
        assert!(
            transaction
                .output(
                    true,
                    Instant::now() + bmux_test_support::wait::HANG_GUARD,
                    || {
                        called = true;
                        Ok(())
                    }
                )
                .is_err()
        );
        assert!(!called);
        let mut transaction = Transaction::default();
        assert!(
            transaction
                .output(false, Instant::now(), || {
                    called = true;
                    Ok(())
                })
                .is_err()
        );
        assert!(!called);
        assert!(
            transaction
                .output(
                    false,
                    Instant::now() + bmux_test_support::wait::HANG_GUARD,
                    || {
                        called = true;
                        Ok(())
                    }
                )
                .is_err()
        );
        assert!(!called);
    }

    #[test]
    fn successful_and_failed_backend_results_are_not_conflated() {
        let mut transaction = Transaction::default();
        assert!(
            transaction
                .output(
                    false,
                    Instant::now() + bmux_test_support::wait::HANG_GUARD,
                    || Err("GPU lost".into())
                )
                .is_err()
        );
        assert!(
            transaction
                .output(
                    false,
                    Instant::now() + bmux_test_support::wait::HANG_GUARD,
                    || Ok(())
                )
                .is_ok()
        );
    }
}
