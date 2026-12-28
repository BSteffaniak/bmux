//! Managed asynchronous terminal input sources.
//!
//! On Unix every source shares one reader: [`RawInput`] on its own thread,
//! blocked in event-driven waits (input, `SIGWINCH`, or a shutdown wake) and
//! handing packets to async consumers through bounded channels. Other
//! platforms read through the shared `bmux_terminal` reader.

use bmux_plugin_runtime::rt::{JoinHandle, linked};
use bmux_tui::event::Event;
use bmux_tui::terminal_io::TerminalEventStream;
use switchy_async::sync::{mpsc, watch};

use crate::program::Program;
use crate::runtime::RuntimeHandle;
#[cfg(unix)]
use bmux_tui::terminal_io::input::{InputWaker, RawInput, RawInputPacket};

/// Event tag delivered as [`Event::User`] when [`ManagedTerminalInput::terminal_colors`]
/// changes after the terminal answers [`bmux_tui::capabilities::TerminalColorReport::QUERY`].
pub const TERMINAL_COLORS_EVENT: &str = "bmux.terminal-colors";

/// Latest terminal color replies observed by a reader.
type TerminalColorState =
    std::sync::Arc<std::sync::Mutex<bmux_tui::capabilities::TerminalColorReport>>;

/// Shared, read-only view of a reader's terminal color replies.
///
/// Programs keep a clone and read it when a [`TERMINAL_COLORS_EVENT`]
/// notification arrives. It stays empty until the application writes
/// [`bmux_tui::capabilities::TerminalColorReport::QUERY`] and the terminal answers.
#[derive(Debug, Clone, Default)]
pub struct TerminalColorsHandle(TerminalColorState);

impl TerminalColorsHandle {
    /// Latest terminal-reported colors.
    #[must_use]
    pub fn get(&self) -> bmux_tui::capabilities::TerminalColorReport {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Has a [`RawReader`] end once it delivered what it read already.
#[cfg(unix)]
#[derive(Clone)]
struct Finisher {
    asked: std::sync::Arc<std::sync::atomic::AtomicBool>,
    waker: InputWaker,
}

#[cfg(unix)]
impl Finisher {
    fn finish(&self) {
        self.asked.store(true, std::sync::atomic::Ordering::Release);
        self.waker.wake();
    }
}

/// A [`RawInput`] on its own thread, blocked in [`RawInput::wait`] and handing
/// each packet to a delivery callback. Stopping wakes the wait, so shutdown is
/// prompt without any polling; dropping stops and joins the thread, releasing
/// terminal input ownership before returning.
#[cfg(unix)]
struct RawReader {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    finisher: Finisher,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl RawReader {
    /// Read until `deliver` returns `false` or the reader stops. Errors are
    /// delivered and end the reader.
    ///
    /// # Panics
    ///
    /// Panics if the operating system cannot start a thread.
    fn spawn(
        mut reader: RawInput,
        mut deliver: impl FnMut(std::io::Result<RawInputPacket>) -> bool + Send + 'static,
    ) -> Self {
        use std::sync::atomic::Ordering;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finisher = Finisher {
            asked: std::sync::Arc::default(),
            waker: reader.waker(),
        };
        let stopped = std::sync::Arc::clone(&stop);
        let finishing = std::sync::Arc::clone(&finisher.asked);
        let thread = std::thread::Builder::new()
            .name("bmux-terminal-input".to_owned())
            .spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    let finishing = finishing.load(Ordering::Acquire);
                    let packet = if finishing {
                        reader.next_read()
                    } else {
                        reader.wait()
                    };
                    match packet {
                        Ok(Some(packet)) => {
                            if !deliver(Ok(packet)) {
                                break;
                            }
                        }
                        Ok(None) if finishing => break,
                        // Woken: check whether to stop.
                        Ok(None) => {}
                        Err(error) => {
                            deliver(Err(error));
                            break;
                        }
                    }
                }
            })
            .expect("spawn terminal input thread");
        Self {
            stop,
            finisher,
            thread: Some(thread),
        }
    }

    fn request_stop(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.finisher.waker.wake();
    }

    /// Stop and await the thread without blocking the async runtime.
    async fn shutdown(&mut self) {
        self.request_stop();
        if let Some(thread) = self.thread.take() {
            let _ = linked::spawn_blocking(move || thread.join()).await;
        }
    }
}

#[cfg(unix)]
impl Drop for RawReader {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Decoded terminal events from the stdout tty through a [`RawReader`].
#[cfg(unix)]
struct RawEventStream {
    receiver: mpsc::BoundedReceiver<Result<Event, std::io::Error>>,
    reader: Option<RawReader>,
}

#[cfg(unix)]
impl RawEventStream {
    /// Open the stdout tty, or yield the failure as the stream's only item.
    ///
    /// With `colors`, terminal color replies update that state and surface as a
    /// [`TERMINAL_COLORS_EVENT`] notification; without it they are discarded
    /// like other opaque input.
    fn open(capacity: usize, colors: Option<TerminalColorState>) -> Self {
        match RawInput::open_stdout_tty() {
            Ok(reader) => Self::from_reader(reader, capacity, colors),
            Err(error) => {
                let (sender, receiver) = mpsc::channel(1);
                let _ = sender.try_send(Err(error));
                Self {
                    receiver,
                    reader: None,
                }
            }
        }
    }

    /// Decoded events of `reader`.
    fn from_reader(reader: RawInput, capacity: usize, colors: Option<TerminalColorState>) -> Self {
        let (sender, receiver) = mpsc::channel(capacity.max(1));
        let reader = RawReader::spawn(reader, move |packet| match packet {
            Ok(RawInputPacket::Opaque(frame))
                if colors
                    .as_ref()
                    .is_some_and(|colors| observe_colors(colors, &frame)) =>
            {
                sender
                    .blocking_send(Ok(Event::User(TERMINAL_COLORS_EVENT.to_owned())))
                    .is_ok()
            }
            Ok(packet) => packet
                .into_event()
                .is_none_or(|event| sender.blocking_send(Ok(event)).is_ok()),
            Err(error) => {
                let _ = sender.blocking_send(Err(error));
                false
            }
        });
        Self {
            receiver,
            reader: Some(reader),
        }
    }

    /// What ends this stream after everything that was read, if it reads at all.
    fn finisher(&self) -> Option<Finisher> {
        self.reader.as_ref().map(|reader| reader.finisher.clone())
    }
}

/// Record a color reply; `true` only when the frame was a reply that changed the report.
///
/// Recognized replies that leave the report unchanged are still consumed (never
/// treated as input) but suppress the redundant notification.
#[cfg(unix)]
fn observe_colors(colors: &TerminalColorState, frame: &[u8]) -> bool {
    let mut report = colors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let before = *report;
    report.observe(frame) && *report != before
}

#[cfg(unix)]
impl switchy_async::stream::Stream for RawEventStream {
    type Item = Result<Event, std::io::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

#[cfg(unix)]
impl Drop for RawEventStream {
    fn drop(&mut self) {
        // Fail any pending delivery so the reader thread can be joined.
        self.receiver.close();
    }
}

type PrivateRouter<M> = (
    super::private_input::PrivateInputGate,
    Box<dyn Fn(super::private_input::PrivateInputRoute) -> M + Send>,
);

/// Bounded retrievable opaque packets for a single input connection.
#[cfg(unix)]
#[derive(Clone, Default)]
pub struct OpaqueInputQueue(std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<Vec<u8>>>>);
#[cfg(unix)]
impl OpaqueInputQueue {
    /// Retain unchanged bytes, rejecting overflow instead of dropping old packets.
    /// # Errors
    /// Returns a budget error at 64 packets or 64 KiB total.
    pub fn push(&self, bytes: Vec<u8>) -> std::io::Result<()> {
        let mut queue = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if queue.len() >= 64
            || queue
                .iter()
                .map(Vec::len)
                .sum::<usize>()
                .saturating_add(bytes.len())
                > 65536
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                "opaque input queue budget exceeded",
            ));
        }
        queue.push_back(bytes);
        drop(queue);
        Ok(())
    }
    /// Whether no opaque packets remain retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// Retrieve the oldest unmatched packet unchanged.
    pub fn take(&self) -> Option<Vec<u8>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
    }
}

/// Bounded opt-in packet reader. No shared `bmux_terminal` reader is constructed on this path.
#[cfg(unix)]
pub struct ManagedRawInput {
    receiver: mpsc::BoundedReceiver<std::io::Result<RawInputPacket>>,
    reader: Option<RawReader>,
}
#[cfg(unix)]
impl ManagedRawInput {
    fn start(capacity: usize) -> std::io::Result<Self> {
        let reader = RawInput::open_stdout_tty()?;
        Ok(Self::from_reader(reader, capacity))
    }
    /// Adopt an exclusive raw reader, retaining the same bounded admission contract.
    ///
    /// # Panics
    ///
    /// Panics if the operating system cannot start the reader thread.
    #[must_use]
    pub fn from_reader(reader: RawInput, capacity: usize) -> Self {
        // Explicit cap bounds queued opaque bytes even for untrusted capacities.
        let (sender, receiver) = mpsc::channel(capacity.clamp(1, 256));
        let reader = RawReader::spawn(reader, move |packet| {
            let terminal = packet.is_err();
            sender.blocking_send(packet).is_ok() && !terminal
        });
        Self {
            receiver,
            reader: Some(reader),
        }
    }
    /// Receive an ordinary event or unchanged opaque packet, in read order.
    pub async fn recv(&mut self) -> Option<std::io::Result<RawInputPacket>> {
        self.receiver.recv().await
    }
    /// Stop admission and await reader ownership release, even under channel backpressure.
    pub async fn shutdown(&mut self) {
        self.receiver.close();
        if let Some(mut reader) = self.reader.take() {
            reader.shutdown().await;
        }
    }
}
#[cfg(unix)]
impl Drop for ManagedRawInput {
    fn drop(&mut self) {
        // Fail any pending delivery; the reader then stops and joins.
        self.receiver.close();
    }
}

/// Managed bounded terminal event stream.
pub struct ManagedTerminalInput {
    receiver: mpsc::BoundedReceiver<Result<Event, std::io::Error>>,
    shutdown: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
    colors: TerminalColorState,
}

impl ManagedTerminalInput {
    /// Open an opt-in sole raw packet owner. Legacy constructors are unchanged.
    /// Never combine this owner with another terminal reader.
    /// # Errors
    /// Returns tty identity/open errors.
    #[cfg(unix)]
    pub fn start_raw_packets(capacity: usize) -> std::io::Result<ManagedRawInput> {
        ManagedRawInput::start(capacity)
    }

    /// Start an asynchronous terminal reader with the requested bounded event capacity.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn start(capacity: usize) -> Self {
        let colors = TerminalColorState::default();
        #[cfg(unix)]
        let events = RawEventStream::open(capacity, Some(std::sync::Arc::clone(&colors)));
        #[cfg(not(unix))]
        let events = TerminalEventStream::new();
        Self::start_stream(capacity, events, colors)
    }

    /// Latest terminal-reported colors.
    ///
    /// Empty until the application writes
    /// [`bmux_tui::capabilities::TerminalColorReport::QUERY`] and the terminal
    /// answers; each change is announced by an [`Event::User`] carrying
    /// [`TERMINAL_COLORS_EVENT`]. Terminals that ignore the query leave every
    /// field `None`.
    #[must_use]
    pub fn terminal_colors(&self) -> bmux_tui::capabilities::TerminalColorReport {
        *self
            .colors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn start_stream<S>(capacity: usize, mut events: S, colors: TerminalColorState) -> Self
    where
        S: switchy_async::stream::Stream<Item = Result<Event, std::io::Error>>
            + Send
            + Unpin
            + 'static,
    {
        let (sender, receiver) = mpsc::channel(capacity.max(1));
        let (shutdown, mut shutdown_receiver) = watch::channel(false);
        let task = linked::spawn(async move {
            loop {
                let result = switchy_async::select! {
                    biased;
                    changed = shutdown_receiver.changed() => {
                        if changed.is_err() || *shutdown_receiver.borrow() {
                            break;
                        }
                        continue;
                    }
                    result = switchy_async::stream::StreamExt::next(&mut events) => match result {
                        Some(result) => result,
                        None => break,
                    },
                };
                let terminal = result.is_err();
                let sent = switchy_async::select! {
                    biased;
                    changed = shutdown_receiver.changed() => {
                        if changed.is_err() || *shutdown_receiver.borrow() {
                            false
                        } else {
                            continue;
                        }
                    }
                    sent = sender.send(result) => sent.is_ok(),
                };
                if !sent || terminal {
                    break;
                }
            }
        });
        Self {
            receiver,
            shutdown,
            task: Some(task),
            colors,
        }
    }

    /// Create a deterministic bounded input stream from already available events.
    ///
    /// Capacity is exactly the number of supplied entries, normalized to one when empty.
    ///
    /// # Panics
    ///
    /// Panics if the pre-sized channel cannot accept every supplied event.
    #[must_use]
    pub fn from_events(
        events: impl IntoIterator<Item = Result<Option<Event>, std::io::Error>>,
    ) -> Self {
        let events = events
            .into_iter()
            .filter_map(Result::transpose)
            .collect::<Vec<_>>();
        let (sender, receiver) = mpsc::channel(events.len().max(1));
        for event in events {
            sender
                .try_send(event)
                .expect("pre-sized deterministic terminal input channel");
        }
        drop(sender);
        let (shutdown, _) = watch::channel(false);
        Self {
            receiver,
            shutdown,
            task: None,
            colors: TerminalColorState::default(),
        }
    }

    /// Receive the next terminal event or reader error.
    pub async fn recv(&mut self) -> Option<Result<Option<Event>, std::io::Error>> {
        self.receiver.recv().await.map(|event| event.map(Some))
    }

    /// Request reader shutdown.
    pub fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    /// Request shutdown and await complete event-reader cancellation.
    pub async fn shutdown(&mut self) {
        self.request_shutdown();
        self.receiver.close();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }

    /// Return the configured channel capacity.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.receiver.max_capacity()
    }
}

impl Drop for ManagedTerminalInput {
    fn drop(&mut self) {
        self.request_shutdown();
        self.receiver.close();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Managed terminal input reader forwarding events directly into a runtime.
pub struct TerminalInput {
    shutdown: watch::Sender<bool>,
    #[cfg(unix)]
    finisher: Option<Finisher>,
    task: Option<JoinHandle<()>>,
    colors: TerminalColorsHandle,
}

impl TerminalInput {
    /// Start an event-driven input reader forwarding into bounded runtime admission.
    /// Backend errors are converted to an application message by `map_error`.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn start<P>(
        handle: RuntimeHandle<P::Message>,
        map_error: impl Fn(std::io::Error) -> P::Message + Send + 'static,
    ) -> Self
    where
        P: Program,
    {
        Self::start_with_colors::<P>(handle, map_error, TerminalColorsHandle::default())
    }

    /// Start like [`Self::start`], recording terminal color replies into `colors`.
    ///
    /// Lets applications create the shared handle before the runtime owns their
    /// program state.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn start_with_colors<P>(
        handle: RuntimeHandle<P::Message>,
        map_error: impl Fn(std::io::Error) -> P::Message + Send + 'static,
        colors: TerminalColorsHandle,
    ) -> Self
    where
        P: Program,
    {
        // Bounded like runtime admission: the reader waits rather than buffering.
        #[cfg(unix)]
        let mut input = Self::start_raw::<P>(
            handle,
            map_error,
            RawEventStream::open(64, Some(std::sync::Arc::clone(&colors.0))),
        );
        #[cfg(not(unix))]
        let mut input = Self::start_stream::<P, _>(handle, map_error, TerminalEventStream::new());
        input.colors = colors;
        input
    }

    #[cfg(unix)]
    fn start_raw<P: Program>(
        handle: RuntimeHandle<P::Message>,
        map_error: impl Fn(std::io::Error) -> P::Message + Send + 'static,
        events: RawEventStream,
    ) -> Self {
        let finisher = events.finisher();
        let mut input = Self::start_stream::<P, _>(handle, map_error, events);
        input.finisher = finisher;
        input
    }

    /// Shared view of terminal color replies, announced by [`TERMINAL_COLORS_EVENT`].
    #[must_use]
    pub fn terminal_colors(&self) -> TerminalColorsHandle {
        self.colors.clone()
    }

    /// Start private-capable ingress. `gate` routes before ordinary runtime admission.
    /// `map_private` must consume secret outcomes without persistence, tracing or cloning.
    /// Capture suppression must cover enclosing terminals; absent support fails closed.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn start_private<P>(
        handle: RuntimeHandle<P::Message>,
        map_error: impl Fn(std::io::Error) -> P::Message + Send + 'static,
        gate: super::private_input::PrivateInputGate,
        map_private: impl Fn(super::private_input::PrivateInputRoute) -> P::Message + Send + 'static,
    ) -> Self
    where
        P: Program,
    {
        Self::start_routed_stream::<P, _>(
            handle,
            map_error,
            TerminalEventStream::new(),
            Some((gate, Box::new(map_private))),
        )
    }

    fn start_stream<P, S>(
        handle: RuntimeHandle<P::Message>,
        map_error: impl Fn(std::io::Error) -> P::Message + Send + 'static,
        events: S,
    ) -> Self
    where
        P: Program,
        S: switchy_async::stream::Stream<Item = Result<Event, std::io::Error>>
            + Send
            + Unpin
            + 'static,
    {
        Self::start_routed_stream::<P, S>(handle, map_error, events, None)
    }

    fn start_routed_stream<P, S>(
        handle: RuntimeHandle<P::Message>,
        map_error: impl Fn(std::io::Error) -> P::Message + Send + 'static,
        mut events: S,
        private: Option<PrivateRouter<P::Message>>,
    ) -> Self
    where
        P: Program,
        S: switchy_async::stream::Stream<Item = Result<Event, std::io::Error>>
            + Send
            + Unpin
            + 'static,
    {
        let (shutdown, mut shutdown_receiver) = watch::channel(false);
        let task = linked::spawn(async move {
            loop {
                let event = switchy_async::select! {
                    biased;
                    changed = shutdown_receiver.changed() => {
                        if changed.is_err() || *shutdown_receiver.borrow() {
                            break;
                        }
                        continue;
                    }
                    result = switchy_async::stream::StreamExt::next(&mut events) => match result {
                        Some(Ok(event)) => event,
                        Some(Err(error)) => {
                            let message = map_error(error);
                            let _ = handle.send(message).await;
                            break;
                        }
                        None => break,
                    },
                };
                let event = if let Some((gate, map_private)) = &private {
                    match gate.route(event) {
                        super::private_input::PrivateInputRoute::Public(event) => event,
                        super::private_input::PrivateInputRoute::Consumed => continue,
                        outcome => {
                            if handle.send(map_private(outcome)).await.is_err() {
                                break;
                            }
                            continue;
                        }
                    }
                } else {
                    event
                };
                if matches!(
                    event,
                    Event::Resize(_)
                        | Event::Mouse(bmux_tui::event::MouseEvent {
                            kind: bmux_tui::event::MouseEventKind::Move,
                            ..
                        })
                ) {
                    if handle.send_latest_terminal(event).is_err() {
                        break;
                    }
                    continue;
                }
                let admitted = switchy_async::select! {
                    biased;
                    changed = shutdown_receiver.changed() => {
                        !(changed.is_err() || *shutdown_receiver.borrow())
                    }
                    result = handle.send_terminal(event) => result.is_ok(),
                };
                if !admitted {
                    break;
                }
            }
        });
        Self {
            shutdown,
            #[cfg(unix)]
            finisher: None,
            task: Some(task),
            colors: TerminalColorsHandle::default(),
        }
    }

    /// Request reader shutdown.
    pub fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    /// Request shutdown and await complete event-reader cancellation. What was read and is not yet
    /// admitted is dropped; [`Self::finish`] keeps it.
    pub async fn shutdown(&mut self) {
        self.request_shutdown();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }

    /// Stop reading, and return once the runtime has admitted everything that was read. What is
    /// typed from then on stays in the terminal for its next reader.
    ///
    /// For a runtime that hands its terminal over. It must go on running meanwhile, as admission
    /// is bounded; once it has ended, use [`Self::shutdown`].
    ///
    /// Admitted keys may still wait for the program. [`RuntimeHandle::send_terminal`] comes after
    /// them, so an [`Event::User`] sent that way tells the program that it has them all;
    /// [`RuntimeHandle::send`] has a queue of its own and may overtake them.
    ///
    /// Outside Unix this is [`Self::shutdown`]: the reader and what it decoded are shared with the
    /// next one, and only an event on its way to the runtime is dropped.
    pub async fn finish(&mut self) {
        #[cfg(unix)]
        if let Some(finisher) = &self.finisher {
            finisher.finish();
            if let Some(task) = self.task.as_mut() {
                let _ = task.await;
                self.task = None;
            }
            return;
        }
        self.shutdown().await;
    }
}

impl Drop for TerminalInput {
    fn drop(&mut self) {
        self.request_shutdown();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[cfg(unix)]
    #[test]
    fn color_replies_notify_only_when_the_report_changes() {
        let colors = super::TerminalColorState::default();
        let reply = b"\x1b]11;rgb:0000/0000/0000\x1b\\";
        assert!(super::observe_colors(&colors, reply));
        assert!(!super::observe_colors(&colors, reply), "unchanged reply");
        assert!(!super::observe_colors(&colors, b"\x1b]52;c;aGk=\x07"));
        assert!(super::observe_colors(
            &colors,
            b"\x1b]11;rgb:ffff/ffff/ffff\x07"
        ));
        let report = *colors.lock().unwrap();
        assert_eq!(
            report.background.map(|color| [color.r, color.g, color.b]),
            Some([255; 3])
        );
    }

    use bmux_keyboard::{KeyCode, KeyStroke};
    use bmux_tui::event::Event;
    use switchy_async::stream::StreamExt;

    use crate::{HeadlessPresenter, Program, Runtime, RuntimeConfig, RuntimeEvent, Update};

    use super::{ManagedTerminalInput, TerminalInput};

    #[switchy_async::test]
    async fn terminal_input_forwards_key_events_into_runtime() {
        struct ExitProgram;

        impl Program for ExitProgram {
            type Message = ();
            type Error = std::convert::Infallible;

            fn update(
                &mut self,
                event: RuntimeEvent<Self::Message>,
            ) -> Result<Update<Self::Message>, Self::Error> {
                Ok(match event {
                    RuntimeEvent::Terminal(Event::Key(stroke))
                        if stroke.key == KeyCode::Char('q') =>
                    {
                        Update::exit()
                    }
                    RuntimeEvent::Terminal(_)
                    | RuntimeEvent::Message(())
                    | RuntimeEvent::Timer(_) => Update::none(),
                })
            }
        }

        let (runtime, handle) = Runtime::new(
            ExitProgram,
            HeadlessPresenter::default(),
            RuntimeConfig::default(),
        );
        let events =
            switchy_async::stream::iter([Ok(Event::Key(KeyStroke::simple(KeyCode::Char('q'))))])
                .chain(switchy_async::stream::pending());
        let mut input = TerminalInput::start_stream::<ExitProgram, _>(handle, |_| (), events);

        let output = switchy_async::time::timeout(Duration::from_secs(1), runtime.run())
            .await
            .expect("key event should exit runtime")
            .unwrap_or_else(|_| panic!("infallible runtime failed"));
        input.shutdown().await;

        assert!(output.stats.updates_completed >= 1);
    }

    /// Keeps the typed characters, more slowly than they are read.
    #[cfg(target_os = "linux")]
    #[derive(Default)]
    struct SlowTypist(String);

    #[cfg(target_os = "linux")]
    impl Program for SlowTypist {
        type Message = ();
        type Error = std::convert::Infallible;

        fn update(
            &mut self,
            event: RuntimeEvent<Self::Message>,
        ) -> Result<Update<Self::Message>, Self::Error> {
            match event {
                RuntimeEvent::Terminal(Event::Key(stroke)) => {
                    if let KeyCode::Char(typed) = stroke.key {
                        std::thread::sleep(Duration::from_micros(200));
                        self.0.push(typed);
                    }
                }
                // Sent once the reading has finished.
                RuntimeEvent::Terminal(Event::User(_)) => return Ok(Update::exit()),
                RuntimeEvent::Terminal(_) | RuntimeEvent::Message(()) | RuntimeEvent::Timer(_) => {}
            }
            Ok(Update::none())
        }
    }

    /// A raw nonblocking terminal: what types into it, and the terminal itself.
    #[cfg(target_os = "linux")]
    fn terminal() -> (std::fs::File, std::fs::File) {
        use std::os::fd::{AsRawFd as _, FromRawFd as _};
        #[link(name = "util")]
        unsafe extern "C" {
            fn openpty(
                master: *mut i32,
                slave: *mut i32,
                name: *mut u8,
                termios: *const std::ffi::c_void,
                size: *const std::ffi::c_void,
            ) -> i32;
            fn fcntl(fd: i32, command: i32, ...) -> i32;
        }
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: valid descriptor outputs; optional configuration is omitted.
        let opened = unsafe {
            openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(opened, 0);
        // SAFETY: openpty returned distinct owned descriptors.
        let (master, slave) = unsafe {
            (
                std::fs::File::from_raw_fd(master),
                std::fs::File::from_raw_fd(slave),
            )
        };
        let path = format!("/proc/{}/fd/{}", std::process::id(), slave.as_raw_fd());
        let raw = std::process::Command::new("stty")
            .args(["-F", &path, "raw", "-echo"])
            .status();
        assert!(raw.unwrap().success());
        // SAFETY: a live Linux descriptor; F_SETFL=4, O_NONBLOCK=2048.
        assert_eq!(unsafe { fcntl(slave.as_raw_fd(), 4, 2048) }, 0);
        (master, slave)
    }

    /// The only reader of `terminal`, once another test has let go of the process's input.
    #[cfg(target_os = "linux")]
    async fn reader(terminal: &std::fs::File) -> super::RawInput {
        loop {
            if let Ok(reader) = super::RawInput::from_owned_tty(terminal.try_clone().unwrap()) {
                return reader;
            }
            switchy_async::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[switchy_async::test]
    async fn a_finished_reader_loses_nothing_that_was_typed() {
        use std::io::Write as _;
        for finish_after in [0, 1, 5, 20, 60] {
            let (mut keyboard, terminal) = terminal();
            let typed: String = ('a'..='z').cycle().take(1500).collect();
            keyboard.write_all(typed.as_bytes()).unwrap();
            let (runtime, handle) = Runtime::new(
                SlowTypist::default(),
                HeadlessPresenter::default(),
                RuntimeConfig::default(),
            );
            let events = super::RawEventStream::from_reader(reader(&terminal).await, 64, None);
            let mut input = TerminalInput::start_raw::<SlowTypist>(handle.clone(), |_| (), events);
            let hand_over = async {
                switchy_async::time::sleep(Duration::from_millis(finish_after)).await;
                input.finish().await;
                let last = Event::User("finished".to_owned());
                handle.send_terminal(last).await.unwrap();
            };
            let (output, ()) = switchy_async::join!(runtime.run(), hand_over);
            let mut seen = output
                .unwrap_or_else(|_| panic!("the runtime failed"))
                .program
                .0;

            keyboard.write_all(b"!").unwrap();
            let mut next = reader(&terminal).await;
            while !seen.ends_with('!') {
                if let Some(super::RawInputPacket::Event(Event::Key(stroke))) = next.wait().unwrap()
                    && let KeyCode::Char(typed) = stroke.key
                {
                    seen.push(typed);
                }
            }
            assert_eq!(seen, typed + "!", "finished after {finish_after} ms");
        }
    }

    #[switchy_async::test]
    async fn terminal_input_shutdown_cancels_pending_event_wait() {
        let (runtime, handle) = Runtime::new(
            ExitNeverProgram,
            HeadlessPresenter::default(),
            RuntimeConfig::default(),
        );
        let mut input = TerminalInput::start_stream::<ExitNeverProgram, _>(
            handle,
            |_| (),
            switchy_async::stream::pending(),
        );

        switchy_async::time::timeout(Duration::from_secs(1), input.shutdown())
            .await
            .expect("shutdown should cancel pending event wait");
        drop(runtime);
    }

    struct ExitNeverProgram;

    impl Program for ExitNeverProgram {
        type Message = ();
        type Error = std::convert::Infallible;

        fn update(
            &mut self,
            _event: RuntimeEvent<Self::Message>,
        ) -> Result<Update<Self::Message>, Self::Error> {
            Ok(Update::none())
        }
    }

    #[test]
    fn managed_input_normalizes_zero_capacity() {
        let input = ManagedTerminalInput::from_events([]);
        assert_eq!(input.capacity(), 1);
    }
}
