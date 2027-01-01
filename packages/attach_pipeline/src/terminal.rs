//! Shared outer-terminal ownership and buffered frame delivery.
//!
//! Input encoding, execution authority and application commands belong to the
//! consumer. Only a successfully written and flushed frame may be committed.
//!
//! CLI tmux pointer passthrough requires nonempty `TMUX`, explicit
//! `BMUX_POINTER_SHAPE_TMUX_PASSTHROUGH=1`, a supported outer host, and tmux's
//! `allow-passthrough` enabled by the user. BMUX never changes tmux configuration.
//! The selected route is retained for setters and lease cleanup; nested BMUX
//! uses ordinary OSC 22 rather than tmux DCS wrapping.

use std::io::{self, Write};

use bmux_terminal::event::{
    ChangeKeyboardEnhancementFlags, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture,
    EnableBracketedPaste, EnableFocusChange, EnableMouseCapture, Event, EventStream,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use bmux_terminal::queue;
use bmux_terminal::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use switchy_async::stream::StreamExt;

use crate::pointer_capabilities::PointerShapeCapability;
use bmux_terminal_protocol::pointer_output::PointerOutput;
use bmux_terminal_protocol::pointer_shape::PointerShape;

/// Modes owned by one frontend. Keyboard enhancement is opt-in and negotiated
/// with the outer terminal after entering raw mode, as in ordinary attach.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Independent terminal modes are acquired and restored individually.
pub struct TerminalOptions {
    pub keyboard_enhanced: bool,
    pub mouse_capture: bool,
    pub bracketed_paste: bool,
    pub focus_reporting: bool,
    pub alternate_screen: bool,
    pub disable_wrap: bool,
}

/// How the owned keyboard protocol reports keys ([`TerminalIo::set_key_events`]).
#[derive(Clone, Copy, Debug)]
struct KeyEvents {
    /// Repeats and releases too, and not only presses.
    on: bool,
    /// That changed since the last flush.
    unsent: bool,
}

/// An exclusively owned terminal input backend with a real decoder/raw barrier.
///
/// Implementations must not wrap the shared `bmux_terminal` input reader: dropping its
/// event stream does not discard the global decoder or platform read thread.
pub trait FencedTerminalInput: Send {
    /// Poll one event without blocking or recording its contents.
    /// # Errors
    /// Returns terminal or decoding failures, without private input in diagnostics.
    fn poll_event(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<Option<Event>>>;
    /// Pause reads, wipe decoded/pending events and flush raw input. Remain paused
    /// on failure. The caller serializes its own application queue with this call.
    /// # Errors
    /// Returns failure when the drain/reset proof cannot be established.
    fn drain_and_reset(&mut self) -> io::Result<()>;
    /// Resume only after the application has fenced all prior-generation work.
    /// # Errors
    /// Returns failure when the backend cannot resume the fenced generation.
    fn resume(&mut self) -> io::Result<()>;
}

/// Whether the terminal's input is read by a thread of its own ([`RawFencedInput`]).
#[cfg(not(feature = "simulator"))]
const fn has_input_thread() -> bool {
    cfg!(target_os = "linux")
}

/// Whether the simulated system is one where a thread of its own reads the terminal's input.
#[cfg(feature = "simulator")]
fn has_input_thread() -> bool {
    use switchy_process::simulator::host::{Personality, personality};

    personality() == Personality::Linux
}

/// Maximum decoded events queued between the dedicated TTY reader thread and
/// the async consumer before backpressure pauses further reads.
#[cfg(any(target_os = "linux", feature = "simulator"))]
const RAW_INPUT_QUEUE_CAPACITY: usize = 256;

#[cfg(any(target_os = "linux", feature = "simulator"))]
enum ReaderCommand {
    DrainAndReset,
    Resume,
}

#[cfg(any(target_os = "linux", feature = "simulator"))]
struct RawInputState {
    queue: std::collections::VecDeque<io::Result<Event>>,
    task_waker: Option<std::task::Waker>,
    reader_paused: bool,
    command: Option<ReaderCommand>,
    command_result: Option<io::Result<()>>,
    stop: bool,
    closed: bool,
}

#[cfg(any(target_os = "linux", feature = "simulator"))]
struct RawInputShared {
    state: switchy_thread::sync::Mutex<RawInputState>,
    reader_cv: switchy_thread::sync::Condvar,
    caller_cv: switchy_thread::sync::Condvar,
}

#[cfg(any(target_os = "linux", feature = "simulator"))]
impl RawInputShared {
    fn new() -> Self {
        Self {
            state: switchy_thread::sync::Mutex::new(RawInputState {
                queue: std::collections::VecDeque::with_capacity(32),
                task_waker: None,
                reader_paused: false,
                command: None,
                command_result: None,
                stop: false,
                closed: false,
            }),
            reader_cv: switchy_thread::sync::Condvar::new(),
            caller_cv: switchy_thread::sync::Condvar::new(),
        }
    }

    fn state(&self) -> switchy_thread::sync::MutexGuard<'_, RawInputState> {
        self.state
            .lock()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
    }

    fn wait_reader<'a>(
        &self,
        guard: switchy_thread::sync::MutexGuard<'a, RawInputState>,
    ) -> switchy_thread::sync::MutexGuard<'a, RawInputState> {
        self.reader_cv
            .wait(guard)
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
    }

    fn wait_caller<'a>(
        &self,
        guard: switchy_thread::sync::MutexGuard<'a, RawInputState>,
    ) -> switchy_thread::sync::MutexGuard<'a, RawInputState> {
        self.caller_cv
            .wait(guard)
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
    }
}

#[cfg(any(target_os = "linux", feature = "simulator"))]
struct ReaderExitGuard<'a>(&'a RawInputShared);

#[cfg(any(target_os = "linux", feature = "simulator"))]
impl Drop for ReaderExitGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.closed = true;
        self.0.caller_cv.notify_all();
        let waker = state.task_waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

#[cfg(any(target_os = "linux", feature = "simulator"))]
fn wait_until_active(
    reader: &mut bmux_tui::terminal_io::input::RawInput,
    shared: &RawInputShared,
) -> bool {
    let mut state = shared.state();
    loop {
        if state.stop {
            drop(state);
            return false;
        }
        if let Some(command) = state.command.take() {
            match command {
                ReaderCommand::DrainAndReset => {
                    state.reader_paused = true;
                    state.queue.clear();
                    drop(state);
                    let result = reader.drain_and_reset();
                    state = shared.state();
                    state.queue.clear();
                    state.reader_paused = true;
                    state.command_result = Some(result);
                    shared.caller_cv.notify_all();
                    continue;
                }
                ReaderCommand::Resume => {
                    state.reader_paused = false;
                    state.command_result = Some(Ok(()));
                    drop(state);
                    shared.caller_cv.notify_all();
                    return true;
                }
            }
        }
        if state.reader_paused {
            state = shared.wait_reader(state);
            continue;
        }
        drop(state);
        return true;
    }
}

#[cfg(any(target_os = "linux", feature = "simulator"))]
fn run_raw_input_reader(
    mut reader: bmux_tui::terminal_io::input::RawInput,
    shared: &RawInputShared,
) {
    loop {
        // Handle stop, synchronous fence/resume commands, or paused state
        // before entering a blocking kernel poll on the TTY descriptor.
        if !wait_until_active(&mut reader, shared) {
            return;
        }

        // Kernel-driven poll(2) on (tty_fd, wake_fd): infinite timeout when
        // idle, exact remaining ESC disambiguation deadline when a partial
        // escape sequence is buffered, plus SIGWINCH resize notifications.
        let item = match reader.wait_item() {
            Ok(Some(item)) => {
                let Some(event) = item.into_terminal_event() else {
                    continue;
                };
                Ok(event)
            }
            Ok(None) => continue,
            Err(error) => Err(error),
        };

        let mut state = shared.state();
        while state.queue.len() >= RAW_INPUT_QUEUE_CAPACITY
            && !state.stop
            && !state.reader_paused
            && state.command.is_none()
        {
            state = shared.wait_reader(state);
        }
        // Discard any in-flight event if a stop or fence arrived while reading
        // or waiting for queue space so nothing can leak across a barrier.
        if state.stop || state.reader_paused || state.command.is_some() {
            continue;
        }
        let is_error = item.is_err();
        state.queue.push_back(item);
        if is_error {
            state.reader_paused = true;
        }
        let waker = state.task_waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// Event-driven Linux [`FencedTerminalInput`] backed by a dedicated
/// `bmux-tty-input` OS thread blocked in `poll(2)` on the TTY and wake pipe.
#[cfg(any(target_os = "linux", feature = "simulator"))]
pub struct RawFencedInput {
    paused: bool,
    waker: bmux_tui::terminal_io::input::InputWaker,
    shared: switchy_thread::sync::Arc<RawInputShared>,
    thread: Option<switchy_thread::thread::JoinHandle<()>>,
}

#[cfg(any(target_os = "linux", feature = "simulator"))]
impl RawFencedInput {
    /// Open the stdout TTY and start the dedicated `bmux-tty-input` reader thread.
    ///
    /// # Errors
    /// Returns TTY open errors or thread-spawn failures.
    pub fn open_stdout_tty() -> io::Result<Self> {
        Self::open_stdout_tty_with_thread_init(|| {})
    }

    /// Open the stdout TTY and start `bmux-tty-input`, invoking `on_thread_start`
    /// once on the reader thread before it begins polling.
    ///
    /// # Errors
    /// Returns TTY open errors or thread-spawn failures.
    pub fn open_stdout_tty_with_thread_init<F>(on_thread_start: F) -> io::Result<Self>
    where
        F: FnOnce() + Send + 'static,
    {
        let reader = bmux_tui::terminal_io::input::RawInput::open_stdout_tty()?;
        Self::from_raw_input_with_thread_init(reader, on_thread_start)
    }

    /// Adopt an owned [`bmux_tui::terminal_io::input::RawInput`] on a dedicated
    /// `bmux-tty-input` reader thread.
    ///
    /// # Errors
    /// Returns thread-spawn failures.
    pub fn from_raw_input(reader: bmux_tui::terminal_io::input::RawInput) -> io::Result<Self> {
        Self::from_raw_input_with_thread_init(reader, || {})
    }

    /// Adopt an owned [`bmux_tui::terminal_io::input::RawInput`] on `bmux-tty-input`,
    /// invoking `on_thread_start` once on the reader thread before polling.
    ///
    /// # Errors
    /// Returns thread-spawn failures.
    pub fn from_raw_input_with_thread_init<F>(
        reader: bmux_tui::terminal_io::input::RawInput,
        on_thread_start: F,
    ) -> io::Result<Self>
    where
        F: FnOnce() + Send + 'static,
    {
        let waker = reader.waker();
        let shared = switchy_thread::sync::Arc::new(RawInputShared::new());
        let thread_shared = switchy_thread::sync::Arc::clone(&shared);
        let thread = switchy_thread::thread::Builder::new()
            .name("bmux-tty-input".to_owned())
            .spawn(move || {
                let _exit_guard = ReaderExitGuard(&thread_shared);
                on_thread_start();
                run_raw_input_reader(reader, &thread_shared);
            })?;
        Ok(Self {
            paused: false,
            waker,
            shared,
            thread: Some(thread),
        })
    }

    fn send_command(&self, command: ReaderCommand) -> io::Result<()> {
        {
            let mut state = self.shared.state();
            if state.closed {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "terminal input reader stopped",
                ));
            }
            if matches!(command, ReaderCommand::DrainAndReset) {
                state.reader_paused = true;
                state.queue.clear();
            }
            state.command = Some(command);
            state.command_result = None;
            drop(state);
            self.shared.reader_cv.notify_one();
        }
        self.waker.wake();

        let mut state = self.shared.state();
        loop {
            if let Some(result) = state.command_result.take() {
                return result;
            }
            if state.closed {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "terminal input reader stopped",
                ));
            }
            state = self.shared.wait_caller(state);
        }
    }
}

#[cfg(any(target_os = "linux", feature = "simulator"))]
impl FencedTerminalInput for RawFencedInput {
    fn poll_event(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<Option<Event>>> {
        if self.paused {
            return std::task::Poll::Pending;
        }
        let mut state = self.shared.state();
        if let Some(item) = state.queue.pop_front() {
            if state.queue.len() == RAW_INPUT_QUEUE_CAPACITY - 1 {
                self.shared.reader_cv.notify_one();
            }
            drop(state);
            return match item {
                Ok(event) => std::task::Poll::Ready(Ok(Some(event))),
                Err(error) => {
                    self.paused = true;
                    std::task::Poll::Ready(Err(error))
                }
            };
        }
        if state.closed {
            return std::task::Poll::Ready(Ok(None));
        }
        if !state
            .task_waker
            .as_ref()
            .is_some_and(|existing| existing.will_wake(cx.waker()))
        {
            state.task_waker = Some(cx.waker().clone());
        }
        std::task::Poll::Pending
    }

    fn drain_and_reset(&mut self) -> io::Result<()> {
        self.paused = true;
        self.send_command(ReaderCommand::DrainAndReset)
    }

    fn resume(&mut self) -> io::Result<()> {
        self.send_command(ReaderCommand::Resume)?;
        self.paused = false;
        Ok(())
    }
}

#[cfg(any(target_os = "linux", feature = "simulator"))]
impl Drop for RawFencedInput {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state();
            state.stop = true;
            state.queue.clear();
            drop(state);
            self.shared.reader_cv.notify_one();
        }
        self.waker.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Async input and output share one explicit outer-terminal lifetime.
pub struct TerminalIo<W: Write> {
    writer: W,
    events: Option<EventStream>,
    fenced_input: Option<Box<dyn FencedTerminalInput>>,
    #[cfg(any(target_os = "linux", feature = "simulator"))]
    input_thread_init: Option<Box<dyn FnOnce() + Send>>,
    input_generation: u64,
    input_paused: bool,
    owned: Option<TerminalOptions>,
    key_events: KeyEvents,
    raw_owned: bool,
    pointer_output: PointerOutput,
}

impl<W: Write> TerminalIo<W> {
    /// The writer this terminal's output goes to.
    pub const fn writer(&self) -> &W {
        &self.writer
    }

    /// The writer this terminal's output goes to.
    pub const fn writer_mut(&mut self) -> &mut W {
        &mut self.writer
    }

    #[must_use]
    pub const fn new(writer: W) -> Self {
        Self {
            writer,
            events: None,
            fenced_input: None,
            #[cfg(any(target_os = "linux", feature = "simulator"))]
            input_thread_init: None,
            input_generation: 0,
            input_paused: false,
            owned: None,
            key_events: KeyEvents {
                on: false,
                unsent: false,
            },
            raw_owned: false,
            pointer_output: PointerOutput::new(false),
        }
    }

    /// Select a pointer-only transport for this terminal lifetime. This never
    /// establishes host capability: unsupported hosts still receive no output.
    /// Nested BMUX uses the default direct OSC route. Tmux requires explicit
    /// user opt-in and an already enabled `allow-passthrough` setting; this API
    /// does not inspect or rewrite tmux configuration.
    #[must_use]
    pub const fn new_with_pointer_tmux_passthrough(writer: W, enabled: bool) -> Self {
        let mut terminal = Self::new(writer);
        terminal.pointer_output = PointerOutput::new(enabled);
        terminal
    }

    /// Register a callback invoked once on the dedicated terminal input reader
    /// thread (`bmux-tty-input`) before it begins polling (for example, to
    /// elevate OS scheduling priority).
    ///
    /// Ignored on platforms without a dedicated raw input thread, or when a
    /// custom [`FencedTerminalInput`] is installed via
    /// [`Self::install_fenced_input`].
    #[must_use]
    pub fn with_input_thread_init<F>(self, on_thread_start: F) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        #[cfg(any(target_os = "linux", feature = "simulator"))]
        {
            let mut this = self;
            this.input_thread_init = Some(Box::new(on_thread_start));
            this
        }
        #[cfg(not(any(target_os = "linux", feature = "simulator")))]
        {
            let _ = on_thread_start;
            self
        }
    }

    /// Install the sole fence-capable reader before entering terminal modes.
    /// # Errors
    /// Rejects replacement after any terminal/input owner has been initialized.
    pub fn install_fenced_input(
        &mut self,
        input: impl FencedTerminalInput + 'static,
    ) -> io::Result<()> {
        if self.raw_owned
            || self.events.is_some()
            || self.fenced_input.is_some()
            || self.owned.is_some()
        {
            return Err(io::Error::other("terminal input already initialized"));
        }
        self.fenced_input = Some(Box::new(input));
        Ok(())
    }

    /// Pause and drain the actual reader before acknowledging an application barrier.
    /// # Errors
    /// Legacy/unknown backends fail closed. Failure preserves paused admission.
    pub fn fence_input(&mut self) -> io::Result<u64> {
        self.input_paused = true;
        self.input_generation = self
            .input_generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("terminal input generation exhausted"))?;
        self.fenced_input
            .as_mut()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "terminal reader has no acknowledged drain barrier",
                )
            })?
            .drain_and_reset()?;
        Ok(self.input_generation)
    }

    /// Resume only the exact generation whose application queue was discarded.
    /// # Errors
    /// Rejects stale generations or unsupported/unacknowledged backends.
    pub fn resume_input(&mut self, generation: u64) -> io::Result<()> {
        if !self.input_paused || generation != self.input_generation {
            return Err(io::Error::other("stale terminal input barrier"));
        }
        let input = self.fenced_input.as_mut().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "terminal reader has no acknowledged drain barrier",
            )
        })?;
        input.drain_and_reset()?;
        input.resume()?;
        self.input_paused = false;
        Ok(())
    }

    /// Run `run` while the fenced background TTY input reader (when active) is
    /// synchronously paused so direct terminal query/reply probes on the TTY
    /// cannot race with the background reader thread.
    ///
    /// On backends without a fenced background input reader, `run` executes
    /// directly without altering input pause state.
    ///
    /// # Errors
    /// Reports failure to pause or resume an active fenced input reader.
    pub fn with_input_paused<T>(&mut self, run: impl FnOnce() -> T) -> io::Result<T> {
        if self.fenced_input.is_none() || self.input_paused {
            return Ok(run());
        }
        let generation = self.fence_input()?;
        let output = run();
        self.resume_input(generation)?;
        Ok(output)
    }

    /// Enter raw mode and acquire the requested outer-terminal modes.
    ///
    /// # Errors
    /// Reports entry failures and any failure to restore partially acquired modes.
    #[allow(unused_mut)] // Only non-Linux backends probe protocol negotiation.
    pub fn enter(&mut self, mut options: TerminalOptions) -> io::Result<()> {
        if self.raw_owned || self.owned.is_some() {
            return Err(io::Error::other("terminal modes already owned"));
        }
        if self.pointer_output.is_uncertain() {
            return Err(io::Error::other(
                "cannot resume uncertain pointer stack ownership",
            ));
        }
        enable_raw_mode()?;
        self.raw_owned = true;
        if options.keyboard_enhanced && !has_input_thread() {
            options.keyboard_enhanced =
                bmux_terminal::terminal::supports_keyboard_enhancement().unwrap_or(false);
        }
        // Mark requested modes before writing: a partial write can enable any
        // prefix, and every requested mode must then be undone during repair.
        self.owned = Some(options);
        self.key_events = KeyEvents {
            on: true,
            unsent: false,
        };
        if let Err(entry) =
            queue_entry(&mut self.writer, options).and_then(|()| self.writer.flush())
        {
            return match self.restore() {
                Ok(()) => Err(entry),
                Err(restore) => Err(io::Error::other(format!(
                    "terminal entry failed: {entry}; restoration failed: {restore}"
                ))),
            };
        }
        if self.fenced_input.is_none() {
            if has_input_thread() {
                self.start_input_thread()?;
            } else {
                self.events = Some(EventStream::new());
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", feature = "simulator"))]
    fn start_input_thread(&mut self) -> io::Result<()> {
        let input = match self.input_thread_init.take() {
            Some(on_thread_start) => {
                RawFencedInput::open_stdout_tty_with_thread_init(on_thread_start)?
            }
            None => RawFencedInput::open_stdout_tty()?,
        };
        self.fenced_input = Some(Box::new(input));
        Ok(())
    }

    // As where there is one, which can fail and changes the terminal.
    #[cfg(not(any(target_os = "linux", feature = "simulator")))]
    #[allow(clippy::unused_self, clippy::needless_pass_by_ref_mut)]
    fn start_input_thread(&mut self) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Present a resolved visible pointer on the terminal transport only.
    /// One stack entry is acquired per lease; shape changes replace its top.
    ///
    /// # Errors
    /// Reports failed output, including ambiguous stack ownership. An ambiguous
    /// push/pop is never retried: the caller must report incomplete restoration.
    pub fn present_pointer_shape(
        &mut self,
        capability: PointerShapeCapability,
        shape: PointerShape,
    ) -> io::Result<()> {
        if capability == PointerShapeCapability::Unsupported {
            return self.restore_pointer_shape();
        }
        self.pointer_output
            .present(&mut self.writer, capability, shape)
    }

    /// Ring the bell and show notifications as `admitted` says, in the way
    /// the terminal supports (`capability`).
    ///
    /// # Errors
    /// Reports failed output.
    pub fn alert(
        &mut self,
        admitted: &crate::alerts::AdmittedAlerts,
        capability: bmux_terminal_protocol::notification_output::NotificationCapability,
    ) -> io::Result<()> {
        let notifications = admitted
            .notifications
            .iter()
            .map(|notification| (notification.title.as_str(), notification.body.as_str()))
            .collect::<Vec<_>>();
        let bytes = bmux_terminal_protocol::notification_output::encode_alerts(
            admitted.bell,
            &notifications,
            capability,
        );
        if bytes.is_empty() {
            return Ok(());
        }
        self.writer.write_all(&bytes)?;
        self.writer.flush()
    }

    /// Release only this lease's pointer state. Uncertain stack operations are
    /// deliberately not replayed by explicit cleanup or Drop.
    ///
    /// # Errors
    /// Reports failed output or ambiguous stack ownership.
    pub fn restore_pointer_shape(&mut self) -> io::Result<()> {
        self.pointer_output.restore(&mut self.writer)
    }

    /// Whether the explicitly requested keyboard protocol was negotiated.
    #[must_use]
    pub fn keyboard_enhanced(&self) -> bool {
        self.owned.is_some_and(|options| options.keyboard_enhanced)
    }

    /// Await one unmodified outer-terminal event, without a repaint timer.
    ///
    /// # Errors
    /// Reports an uninitialized or failed terminal event stream.
    pub async fn next_event(&mut self) -> io::Result<Option<Event>> {
        if self.input_paused {
            return Err(io::Error::other("terminal input is fenced"));
        }
        if let Some(input) = self.fenced_input.as_mut() {
            return std::future::poll_fn(|cx| input.poll_event(cx)).await;
        }
        let events = self
            .events
            .as_mut()
            .ok_or_else(|| io::Error::other("terminal input not initialized"))?;
        events.next().await.transpose()
    }

    /// Current physical terminal geometry; callers own resize acknowledgment.
    ///
    /// # Errors
    /// Reports terminal geometry query errors.
    #[allow(clippy::unused_self)] // Geometry belongs to the terminal backend interface, not consumer policy.
    pub fn geometry(&self) -> io::Result<(u16, u16)> {
        bmux_terminal::terminal::size()
    }

    /// Take or release the mouse while the modes are owned. Without owned modes nothing happens.
    ///
    /// # Errors
    /// Reports output failures. The mouse is then released with the other modes.
    pub fn set_mouse_capture(&mut self, enabled: bool) -> io::Result<()> {
        let Some(options) = &mut self.owned else {
            return Ok(());
        };
        if options.mouse_capture == enabled {
            return Ok(());
        }
        // Owned before it is taken and until it is released: a partial write can do either.
        options.mouse_capture = true;
        if enabled {
            queue!(self.writer, EnableMouseCapture)?;
        } else {
            queue!(self.writer, DisableMouseCapture)?;
        }
        self.writer.flush()?;
        if let Some(options) = &mut self.owned {
            options.mouse_capture = enabled;
        }
        Ok(())
    }

    /// Have the terminal report repeats and releases of keys, or presses only, where the
    /// keyboard protocol is owned (on entry it reports them). Written with whatever is flushed
    /// next, such as a frame; `flush` sends it now, also if it was left waiting before.
    ///
    /// # Errors
    /// Reports output failures. The mode ends with the protocol's level either way.
    pub fn set_key_events(&mut self, enabled: bool, flush: bool) -> io::Result<()> {
        if self.keyboard_enhanced() && self.key_events.on != enabled {
            queue!(
                self.writer,
                ChangeKeyboardEnhancementFlags {
                    flags: KeyboardEnhancementFlags::REPORT_EVENT_TYPES,
                    enabled,
                }
            )?;
            self.key_events = KeyEvents {
                on: enabled,
                unsent: true,
            };
        }
        if flush && std::mem::take(&mut self.key_events.unsent) {
            self.writer.flush()?;
        }
        Ok(())
    }

    /// Restore all owned modes, attempting raw-mode cleanup even if output fails.
    /// Failed ownership remains tracked so drop can retry; success is explicit.
    ///
    /// # Errors
    /// Reports output/flush and raw-mode restoration failures.
    pub fn restore(&mut self) -> io::Result<()> {
        self.events = None;
        self.fenced_input = None;
        self.input_paused = true;
        let pointer = self.restore_pointer_shape();
        let modes = self.owned.map_or(Ok(()), |options| {
            queue_restore(&mut self.writer, options).and_then(|()| self.writer.flush())
        });
        if modes.is_ok() {
            self.owned = None;
        }
        let display = match (pointer, modes) {
            (Err(pointer), Err(modes)) => Err(io::Error::other(format!(
                "pointer restoration failed: {pointer}; mode restoration failed: {modes}"
            ))),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Ok(()), Ok(())) => Ok(()),
        };
        let raw = if self.raw_owned {
            disable_raw_mode()
        } else {
            Ok(())
        };
        if raw.is_ok() {
            self.raw_owned = false;
        }
        match (display, raw) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(display), Err(raw)) => Err(io::Error::other(format!(
                "terminal output restoration failed: {display}; raw-mode restoration failed: {raw}"
            ))),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        }
    }
}

impl<W: Write> Write for TerminalIo<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.writer.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.key_events.unsent = false;
        self.writer.flush()
    }
}

impl<W: Write> Drop for TerminalIo<W> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn queue_entry<W: Write>(writer: &mut W, options: TerminalOptions) -> io::Result<()> {
    if options.alternate_screen {
        queue!(writer, EnterAlternateScreen)?;
    }
    if options.keyboard_enhanced {
        // Without alternate keys, Ctrl+_ would arrive as Ctrl+Shift+`-`, which does not say
        // what the key types with Shift.
        queue!(
            writer,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                    | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
            )
        )?;
    }
    if options.mouse_capture {
        queue!(writer, EnableMouseCapture)?;
    }
    if options.bracketed_paste {
        queue!(writer, EnableBracketedPaste)?;
    }
    if options.focus_reporting {
        queue!(writer, EnableFocusChange)?;
    }
    if options.disable_wrap {
        writer.write_all(b"\x1b[?7l")?;
    }
    Ok(())
}

fn queue_restore<W: Write>(writer: &mut W, options: TerminalOptions) -> io::Result<()> {
    if options.mouse_capture {
        queue!(writer, DisableMouseCapture)?;
    }
    if options.bracketed_paste {
        queue!(writer, DisableBracketedPaste)?;
    }
    if options.focus_reporting {
        queue!(writer, DisableFocusChange)?;
    }
    if options.keyboard_enhanced {
        queue!(writer, PopKeyboardEnhancementFlags)?;
    }
    if options.disable_wrap {
        writer.write_all(b"\x1b[?7h")?;
    }
    if options.alternate_screen {
        // The terminal's own cursor style and color again (panes may have set others).
        writer.write_all(b"\x1b[?2026l\x1b[0m\x1b[0 q\x1b]112\x1b\\\x1b[?25h")?;
        queue!(writer, LeaveAlternateScreen)?;
    }
    Ok(())
}

/// Deliver an already buffered frame. Commit cursor, damage and render baselines
/// only after this returns success; invalidate them on any error.
///
/// # Errors
/// Reports either a partial/failed write or a failed flush.
pub fn write_frame<W: Write + ?Sized>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(bytes)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmux_pointer_lease_wraps_push_set_and_pop_with_escaped_terminators() {
        let mut terminal = TerminalIo::new_with_pointer_tmux_passthrough(Vec::new(), true);
        terminal
            .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Text)
            .unwrap();
        terminal
            .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Pointer)
            .unwrap();
        terminal
            .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Pointer)
            .unwrap();
        terminal.restore().unwrap();
        terminal.restore().unwrap();
        assert_eq!(
            terminal.writer,
            concat!(
                "\x1bPtmux;\x1b\x1b]22;>text\x1b\x1b\\\x1b\\",
                "\x1bPtmux;\x1b\x1b]22;pointer\x1b\x1b\\\x1b\\",
                "\x1bPtmux;\x1b\x1b]22;<\x1b\x1b\\\x1b\\",
            )
            .as_bytes()
        );
    }

    #[test]
    fn tmux_set_only_cleanup_and_unsupported_hosts_keep_capability_semantics() {
        let mut terminal = TerminalIo::new_with_pointer_tmux_passthrough(Vec::new(), true);
        terminal
            .present_pointer_shape(PointerShapeCapability::Unsupported, PointerShape::Text)
            .unwrap();
        terminal.restore().unwrap();
        assert_eq!(terminal.writer, [] as [u8; 0]);
        terminal
            .present_pointer_shape(PointerShapeCapability::Set, PointerShape::Text)
            .unwrap();
        terminal.restore().unwrap();
        assert_eq!(
            terminal.writer,
            concat!(
                "\x1bPtmux;\x1b\x1b]22;text\x1b\x1b\\\x1b\\",
                "\x1bPtmux;\x1b\x1b]22;\x1b\x1b\\\x1b\\",
            )
            .as_bytes()
        );
    }

    #[test]
    fn tmux_ambiguous_push_and_pop_are_not_replayed() {
        let mut terminal =
            TerminalIo::new_with_pointer_tmux_passthrough(PointerWriter::default(), true);
        terminal.writer.remaining = Some(5);
        assert!(
            terminal
                .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Text)
                .is_err()
        );
        let bytes = terminal.writer.bytes.clone();
        terminal.writer.remaining = None;
        assert!(terminal.restore().is_err());
        assert_eq!(terminal.writer.bytes, bytes);
        let mut terminal =
            TerminalIo::new_with_pointer_tmux_passthrough(PointerWriter::default(), true);
        terminal
            .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Text)
            .unwrap();
        terminal.writer.fail_flush = true;
        assert!(terminal.restore().is_err());
        let bytes = terminal.writer.bytes.clone();
        terminal.writer.fail_flush = false;
        assert!(terminal.restore().is_err());
        assert_eq!(terminal.writer.bytes, bytes);
    }

    #[test]
    fn shared_output_presents_every_shape_with_one_balanced_lease() {
        let mut terminal = TerminalIo::new(PointerWriter::default());
        let mut expected = Vec::new();
        for (index, shape) in PointerShape::ALL.into_iter().enumerate() {
            terminal
                .present_pointer_shape(PointerShapeCapability::Stack, shape)
                .unwrap();
            if index == 0 {
                bmux_terminal_protocol::pointer_shape::encode_pointer_shape_push(
                    shape,
                    &mut expected,
                );
            } else {
                bmux_terminal_protocol::pointer_shape::encode_pointer_shape_set(
                    Some(shape),
                    &mut expected,
                );
            }
        }
        terminal.restore_pointer_shape().unwrap();
        bmux_terminal_protocol::pointer_shape::encode_pointer_shape_pop(&mut expected);
        assert_eq!(terminal.writer.bytes, expected);
        terminal.restore_pointer_shape().unwrap();
        assert_eq!(terminal.writer.bytes, expected);
    }

    #[test]
    fn pointer_stack_is_bounded_balanced_and_reacquired_after_restore() {
        let mut terminal = TerminalIo::new(Vec::new());
        for _ in 0..2 {
            terminal
                .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Text)
                .unwrap();
            terminal
                .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Text)
                .unwrap();
            terminal
                .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Pointer)
                .unwrap();
            terminal.restore().unwrap();
            terminal.restore().unwrap();
        }
        assert_eq!(
            terminal.writer,
            b"\x1b]22;>text\x1b\\\x1b]22;pointer\x1b\\\x1b]22;<\x1b\\\x1b]22;>text\x1b\\\x1b]22;pointer\x1b\\\x1b]22;<\x1b\\"
        );
    }

    #[derive(Default)]
    struct PointerWriter {
        bytes: Vec<u8>,
        remaining: Option<usize>,
        fail_flush: bool,
    }

    impl Write for PointerWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let count = bytes.len().min(self.remaining.unwrap_or(usize::MAX));
            if count == 0 {
                return Err(io::Error::other("injected partial pointer write"));
            }
            self.bytes.extend_from_slice(&bytes[..count]);
            if let Some(remaining) = &mut self.remaining {
                *remaining -= count;
            }
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                Err(io::Error::other("injected pointer flush failure"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn ambiguous_push_is_never_replayed_or_popped() {
        for writer in [
            PointerWriter {
                remaining: Some(3),
                ..PointerWriter::default()
            },
            PointerWriter {
                fail_flush: true,
                ..PointerWriter::default()
            },
        ] {
            let mut terminal = TerminalIo::new(writer);
            assert!(
                terminal
                    .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Text)
                    .is_err()
            );
            assert!(terminal.pointer_output.is_uncertain());
            let bytes = terminal.writer.bytes.clone();
            terminal.writer.remaining = None;
            terminal.writer.fail_flush = false;
            assert!(
                terminal
                    .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Text)
                    .is_err()
            );
            assert!(terminal.restore().is_err());
            assert_eq!(terminal.writer.bytes, bytes);
        }
    }

    #[test]
    fn ambiguous_pop_is_never_replayed() {
        let mut terminal = TerminalIo::new(PointerWriter::default());
        terminal
            .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Text)
            .unwrap();
        terminal.writer.fail_flush = true;
        assert!(terminal.restore().is_err());
        let bytes = terminal.writer.bytes.clone();
        terminal.writer.fail_flush = false;
        assert!(terminal.restore().is_err());
        assert_eq!(terminal.writer.bytes, bytes);
        assert!(terminal.pointer_output.is_uncertain());
    }

    #[test]
    fn failed_set_invalidates_cache_and_can_be_retried_without_stack_growth() {
        let mut terminal = TerminalIo::new(PointerWriter::default());
        terminal
            .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Text)
            .unwrap();
        terminal.writer.fail_flush = true;
        assert!(
            terminal
                .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Pointer)
                .is_err()
        );
        assert!(!terminal.pointer_output.is_uncertain());
        terminal.writer.fail_flush = false;
        terminal
            .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Pointer)
            .unwrap();
        terminal.restore().unwrap();
        assert_eq!(
            terminal.writer.bytes,
            b"\x1b]22;>text\x1b\\\x1b]22;pointer\x1b\\\x1b]22;pointer\x1b\\\x1b]22;<\x1b\\"
        );
    }

    #[test]
    fn drop_releases_only_a_confirmed_lease() {
        #[derive(Clone, Default)]
        struct SharedWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for SharedWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let writer = SharedWriter::default();
        {
            let mut terminal = TerminalIo::new(writer.clone());
            terminal
                .present_pointer_shape(PointerShapeCapability::Stack, PointerShape::Text)
                .unwrap();
        }
        assert_eq!(
            *writer.0.lock().unwrap(),
            b"\x1b]22;>text\x1b\\\x1b]22;<\x1b\\"
        );
        {
            let _terminal = TerminalIo::new(writer.clone());
        }
        assert_eq!(
            *writer.0.lock().unwrap(),
            b"\x1b]22;>text\x1b\\\x1b]22;<\x1b\\"
        );
    }

    #[test]
    fn set_only_and_unsupported_never_pop_an_unowned_stack() {
        let mut terminal = TerminalIo::new(Vec::new());
        terminal
            .present_pointer_shape(PointerShapeCapability::Unsupported, PointerShape::Text)
            .unwrap();
        terminal.restore().unwrap();
        assert_eq!(terminal.writer, [] as [u8; 0]);
        terminal
            .present_pointer_shape(PointerShapeCapability::Set, PointerShape::Text)
            .unwrap();
        terminal.restore().unwrap();
        assert_eq!(terminal.writer, b"\x1b]22;text\x1b\\\x1b]22;\x1b\\");
    }

    #[test]
    fn the_mouse_can_change_hands_while_the_modes_are_owned() {
        let mut terminal = TerminalIo::new(Vec::new());
        terminal.set_mouse_capture(true).unwrap();
        assert!(terminal.writer.is_empty(), "no modes are owned");
        terminal.owned = Some(TerminalOptions::default());
        let take = |terminal: &mut TerminalIo<Vec<u8>>, enabled| {
            terminal.writer.clear();
            terminal.set_mouse_capture(enabled).unwrap();
            String::from_utf8(terminal.writer.clone()).unwrap()
        };
        assert!(take(&mut terminal, true).contains("\x1b[?1006h"));
        assert_eq!(take(&mut terminal, true), "");
        assert!(take(&mut terminal, false).contains("\x1b[?1006l"));
        terminal.writer.clear();
        terminal.restore().unwrap();
        assert!(terminal.writer.is_empty(), "nothing is left to give back");
    }

    #[test]
    fn ownership_modes_restore_only_acquired_controls() {
        let options = TerminalOptions {
            bracketed_paste: true,
            ..TerminalOptions::default()
        };
        let mut bytes = Vec::new();
        queue_entry(&mut bytes, options).unwrap();
        queue_restore(&mut bytes, options).unwrap();
        assert_eq!(bytes, b"\x1b[?2004h\x1b[?2004l");
        bytes.clear();
        queue_restore(&mut bytes, TerminalOptions::default()).unwrap();
        assert_eq!(bytes, [] as [u8; 0]);
    }

    /// Escape codes, releases and alternate keys: what the input decoder needs to name a key.
    #[test]
    fn enhanced_keyboard_asks_for_alternate_keys_and_is_popped() {
        let options = TerminalOptions {
            keyboard_enhanced: true,
            ..TerminalOptions::default()
        };
        let mut bytes = Vec::new();
        queue_entry(&mut bytes, options).unwrap();
        assert_eq!(bytes, b"\x1b[>7u");
        bytes.clear();
        queue_restore(&mut bytes, options).unwrap();
        assert_eq!(bytes, b"\x1b[<1u");
    }

    /// The level pushed on entry is changed in place, only when the wanted value differs, and
    /// popped once however often it changed.
    #[test]
    fn key_events_change_in_place_and_only_when_they_differ() {
        let mut terminal = TerminalIo::new(Vec::new());
        terminal.set_key_events(false, true).unwrap();
        assert_eq!(terminal.writer, b"", "nothing is owned");
        terminal.owned = Some(TerminalOptions {
            keyboard_enhanced: true,
            ..TerminalOptions::default()
        });
        terminal.key_events.on = true;
        for enabled in [true, false, false, true, true] {
            terminal.set_key_events(enabled, true).unwrap();
        }
        assert_eq!(terminal.writer, b"\x1b[=2;3u\x1b[=2;2u");
        terminal.writer.clear();
        terminal.restore().unwrap();
        terminal.set_key_events(false, true).unwrap();
        terminal.restore().unwrap();
        assert_eq!(terminal.writer, b"\x1b[<1u");
    }

    /// A change waits for the frame after it, and goes alone when there is none.
    #[test]
    fn key_events_travel_with_the_next_frame() {
        #[derive(Default)]
        struct Host {
            buffered: Vec<u8>,
            sent: Vec<Vec<u8>>,
        }
        impl Write for Host {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.buffered.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.sent.push(std::mem::take(&mut self.buffered));
                Ok(())
            }
        }
        let mut terminal = TerminalIo::new(Host::default());
        terminal.owned = Some(TerminalOptions {
            keyboard_enhanced: true,
            ..TerminalOptions::default()
        });
        terminal.key_events.on = true;
        terminal.set_key_events(false, false).unwrap();
        write_frame(&mut terminal, b"frame").unwrap();
        // Nothing is left to send.
        terminal.set_key_events(false, true).unwrap();
        terminal.set_key_events(true, false).unwrap();
        terminal.set_key_events(true, true).unwrap();
        assert_eq!(
            terminal.writer.sent,
            [b"\x1b[=2;3uframe".to_vec(), b"\x1b[=2;2u".to_vec()]
        );
        terminal.owned = None;
    }

    #[test]
    fn undecorated_modes_restore_wrap_focus_and_screen_without_keyboard_push() {
        let options = TerminalOptions {
            alternate_screen: true,
            disable_wrap: true,
            focus_reporting: true,
            mouse_capture: true,
            bracketed_paste: true,
            keyboard_enhanced: false,
        };
        let mut bytes = Vec::new();
        queue_entry(&mut bytes, options).unwrap();
        queue_restore(&mut bytes, options).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        for control in [
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\x1b[?7l",
            "\x1b[?7h",
            "\x1b[?1004l",
            "\x1b[?25h",
        ] {
            assert!(text.contains(control));
        }
        assert!(!text.contains("\x1b[>"));
    }

    #[test]
    fn failed_restoration_retains_ownership_and_is_not_success() {
        struct FailWrite;
        impl Write for FailWrite {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("terminal disconnected"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        // Inject only display ownership; this test never changes process tty modes.
        let mut terminal = TerminalIo::new(FailWrite);
        terminal.owned = Some(TerminalOptions {
            bracketed_paste: true,
            ..TerminalOptions::default()
        });
        assert!(terminal.restore().is_err());
        assert!(terminal.owned.is_some());
        assert!(!terminal.raw_owned);
    }

    #[test]
    fn frame_delivery_reports_partial_write_failure() {
        struct PartialWrite(bool);
        impl Write for PartialWrite {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::other("partial frame"));
                }
                self.0 = true;
                Ok(bytes.len().min(1))
            }
            fn flush(&mut self) -> io::Result<()> {
                panic!("failed write must not flush")
            }
        }
        assert!(write_frame(&mut PartialWrite(false), b"frame").is_err());
    }

    #[test]
    fn frame_delivery_reports_flush_failure() {
        struct FailFlush(Vec<u8>);
        impl Write for FailFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("flush failed"))
            }
        }
        let mut writer = FailFlush(Vec::new());
        assert!(write_frame(&mut writer, b"frame").is_err());
        assert_eq!(writer.0, b"frame");
    }

    // Not in simulator builds: these read real terminals.
    #[cfg(all(target_os = "linux", not(feature = "simulator")))]
    mod linux_raw_fenced_input_tests {
        use super::*;
        use bmux_terminal::event::KeyCode;
        use bmux_test_support::wait::HANG_GUARD;
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::time::{Duration, Instant};

        /// `RawInput` holds process-wide exclusive TTY ownership: serialize PTY tests
        /// when run in a single test binary (e.g. `cargo test`).
        static PTY_OWNER: std::sync::LazyLock<switchy_async::sync::Mutex<()>> =
            std::sync::LazyLock::new(|| switchy_async::sync::Mutex::new(()));

        fn raw_pty(
            cols: u16,
            rows: u16,
        ) -> (std::fs::File, bmux_tui::terminal_io::input::RawInput) {
            let mut master = -1;
            let mut slave = -1;
            // SAFETY: valid output pointers; optional termios/winsize omitted.
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &raw mut master,
                        &raw mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            // SAFETY: `openpty` succeeded and returned owned descriptors.
            let master = unsafe { std::fs::File::from_raw_fd(master) };
            // SAFETY: `openpty` succeeded and returned owned descriptors.
            let slave = unsafe { std::fs::File::from_raw_fd(slave) };

            let mut attrs = std::mem::MaybeUninit::<libc::termios>::uninit();
            // SAFETY: live exclusive PTY slave descriptor and valid termios output.
            assert_eq!(
                unsafe { libc::tcgetattr(slave.as_raw_fd(), attrs.as_mut_ptr()) },
                0
            );
            // SAFETY: `tcgetattr` initialized `attrs`.
            let mut attrs = unsafe { attrs.assume_init() };
            // SAFETY: initialized termios and live exclusive PTY slave descriptor.
            unsafe {
                libc::cfmakeraw(&raw mut attrs);
                assert_eq!(
                    libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &raw const attrs),
                    0
                );
            }
            // SAFETY: live exclusive PTY slave descriptor.
            assert_eq!(
                unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
                0
            );

            let size = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: initialized winsize and live PTY master descriptor.
            assert_eq!(
                unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) },
                0
            );

            (
                master,
                bmux_tui::terminal_io::input::RawInput::from_owned_tty(slave).unwrap(),
            )
        }

        fn read_voluntary_ctxt_switches(tid: libc::c_long) -> u64 {
            let status = std::fs::read_to_string(format!("/proc/self/task/{tid}/status"))
                .expect("read reader thread proc status");
            status
                .lines()
                .find_map(|line| {
                    line.strip_prefix("voluntary_ctxt_switches:")
                        .map(|value| value.trim().parse::<u64>().expect("parse ctxt switches"))
                })
                .expect("voluntary_ctxt_switches line present")
        }

        async fn next_fenced_event(input: &mut RawFencedInput) -> io::Result<Option<Event>> {
            std::future::poll_fn(|cx| input.poll_event(cx)).await
        }

        /// Write a key and a lone ESC together, and return once the key arrived and the reader
        /// (thread `tid`) sleeps again: it read both at once, so it now holds the ESC and
        /// waits for the rest of its sequence.
        async fn write_key_and_pending_escape(
            master: &mut std::fs::File,
            input: &mut RawFencedInput,
            tid: libc::c_long,
        ) {
            master.write_all(b"x\x1b").unwrap();
            let key = switchy_async::time::timeout(HANG_GUARD, next_fenced_event(input))
                .await
                .expect("the key before the ESC")
                .unwrap();
            assert!(
                matches!(key, Some(Event::Key(key)) if key.code == KeyCode::Char('x')),
                "expected 'x', got {key:?}"
            );
            bmux_test_support::wait::until("the reader to wait for the ESC's sequence", || {
                std::fs::read_to_string(format!("/proc/self/task/{tid}/status"))
                    .expect("read reader thread proc status")
                    .lines()
                    .any(|line| line.starts_with("State:\tS"))
            });
        }

        #[switchy_async::test]
        async fn zero_idle_wakeups_and_immediate_wakeup_on_keypress() {
            let _owner = PTY_OWNER.lock().await;
            let (mut master, reader) = raw_pty(80, 24);
            let (init_tx, init_rx) = std::sync::mpsc::channel();

            let mut input = RawFencedInput::from_raw_input_with_thread_init(reader, move || {
                // SAFETY: `SYS_gettid` is a side-effect-free Linux syscall.
                let tid = unsafe { libc::syscall(libc::SYS_gettid) };
                let name = std::thread::current().name().map(str::to_owned);
                let _ = init_tx.send((tid, name));
            })
            .unwrap();

            let (tid, thread_name) = init_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("thread init hook should run");
            assert_eq!(thread_name.as_deref(), Some("bmux-tty-input"));

            // Consume the initial geometry resize event.
            let initial =
                switchy_async::time::timeout(Duration::from_secs(1), next_fenced_event(&mut input))
                    .await
                    .expect("initial resize should arrive")
                    .unwrap();
            assert_eq!(initial, Some(Event::Resize(80, 24)));

            // Let the reader thread settle into blocking `poll(2)` with timeout -1.
            std::thread::sleep(Duration::from_millis(25));
            let before = read_voluntary_ctxt_switches(tid);
            std::thread::sleep(Duration::from_millis(120));
            let after = read_voluntary_ctxt_switches(tid);
            assert_eq!(
                after - before,
                0,
                "idle reader thread must perform zero wakeups (before={before}, after={after})"
            );

            // Writing one byte wakes the async task directly via kernel readiness.
            let started = Instant::now();
            master.write_all(b"x").unwrap();
            let event =
                switchy_async::time::timeout(Duration::from_secs(1), next_fenced_event(&mut input))
                    .await
                    .expect("keypress should wake reader immediately")
                    .unwrap();
            let elapsed = started.elapsed();
            assert!(
                matches!(event, Some(Event::Key(key)) if key.code == KeyCode::Char('x')),
                "unexpected event: {event:?}"
            );
            assert!(
                elapsed < Duration::from_millis(50),
                "keypress wakeup took too long: {elapsed:?}"
            );
        }

        #[switchy_async::test]
        async fn fence_drain_and_resume_barrier_wipes_queued_decoded_and_kernel_input() {
            let _owner = PTY_OWNER.lock().await;
            let (mut master, reader) = raw_pty(90, 30);
            let mut terminal = TerminalIo::new(Vec::new());
            terminal
                .install_fenced_input(RawFencedInput::from_raw_input(reader).unwrap())
                .unwrap();

            assert_eq!(
                switchy_async::time::timeout(Duration::from_secs(1), terminal.next_event())
                    .await
                    .unwrap()
                    .unwrap(),
                Some(Event::Resize(90, 30))
            );

            master.write_all(b"a").unwrap();
            assert!(matches!(
                switchy_async::time::timeout(Duration::from_secs(1), terminal.next_event())
                    .await
                    .unwrap()
                    .unwrap(),
                Some(Event::Key(key)) if key.code == KeyCode::Char('a')
            ));

            // Feed both a complete key (queued in channel) and an incomplete paste
            // (held in decoder), then fence.
            master.write_all(b"b\x1b[200~secret-before-fence").unwrap();
            std::thread::sleep(Duration::from_millis(15));
            let generation = terminal.fence_input().unwrap();

            // Polling while fenced fails closed.
            assert!(terminal.next_event().await.is_err());

            // Bytes arriving while fenced must not be read before resume's drain.
            master.write_all(b"during-fence-canary").unwrap();
            std::thread::sleep(Duration::from_millis(15));

            // Stale generation is rejected.
            assert!(terminal.resume_input(generation + 1).is_err());

            terminal.resume_input(generation).unwrap();

            // Fresh key arrives cleanly with zero pre-fence or during-fence leakage.
            master.write_all(b"z").unwrap();
            let event = switchy_async::time::timeout(Duration::from_secs(1), terminal.next_event())
                .await
                .expect("fresh key after resume")
                .unwrap();
            assert!(
                matches!(event, Some(Event::Key(key)) if key.code == KeyCode::Char('z')),
                "expected fresh 'z', got {event:?}"
            );
        }

        #[switchy_async::test]
        async fn lone_escape_disambiguation_split_csi_and_immediate_fence_interrupt() {
            let _owner = PTY_OWNER.lock().await;
            let (mut master, reader) = raw_pty(80, 24);
            let mut input = RawFencedInput::from_raw_input(reader).unwrap();

            // Consume initial resize.
            assert_eq!(
                switchy_async::time::timeout(HANG_GUARD, next_fenced_event(&mut input))
                    .await
                    .unwrap()
                    .unwrap(),
                Some(Event::Resize(80, 24))
            );

            // Lone ESC resolves to KeyCode::Esc once the 30ms disambiguation window elapses.
            let esc_started = Instant::now();
            master.write_all(b"\x1b").unwrap();
            let esc = switchy_async::time::timeout(HANG_GUARD, next_fenced_event(&mut input))
                .await
                .expect("lone ESC should resolve")
                .unwrap();
            assert!(
                matches!(esc, Some(Event::Key(key)) if key.code == KeyCode::Esc),
                "expected Esc, got {esc:?}"
            );
            assert!(
                esc_started.elapsed() >= Duration::from_millis(25),
                "lone ESC resolved too early: {:?}",
                esc_started.elapsed()
            );

            drop(input);

            // From here the window outlasts the test, so nothing below can come of its end.
            let (mut master, reader) = raw_pty(80, 24);
            let (tid_tx, tid_rx) = std::sync::mpsc::channel();
            let mut input = RawFencedInput::from_raw_input_with_thread_init(
                reader.with_escape_wait(HANG_GUARD * 30),
                move || {
                    // SAFETY: `SYS_gettid` is a side-effect-free Linux syscall.
                    let _ = tid_tx.send(unsafe { libc::syscall(libc::SYS_gettid) });
                },
            )
            .unwrap();
            let tid = tid_rx.recv_timeout(HANG_GUARD).expect("reader thread id");
            assert_eq!(
                switchy_async::time::timeout(HANG_GUARD, next_fenced_event(&mut input))
                    .await
                    .unwrap()
                    .unwrap(),
                Some(Event::Resize(80, 24))
            );

            // Split CSI sequence arrives within the window as one Up arrow key.
            write_key_and_pending_escape(&mut master, &mut input, tid).await;
            master.write_all(b"[A").unwrap();
            let arrow = switchy_async::time::timeout(HANG_GUARD, next_fenced_event(&mut input))
                .await
                .expect("split CSI should resolve to Up")
                .unwrap();
            assert!(
                matches!(arrow, Some(Event::Key(key)) if key.code == KeyCode::Up),
                "expected Up, got {arrow:?}"
            );

            // Fencing while a lone ESC timer is armed wakes poll(2) instead of waiting for
            // the timer, which is an hour away, and discards the pending ESC byte.
            write_key_and_pending_escape(&mut master, &mut input, tid).await;
            let (fenced_tx, fenced_rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let result = input.drain_and_reset();
                let _ = fenced_tx.send((input, result));
            });
            let (mut input, fenced) = fenced_rx
                .recv_timeout(HANG_GUARD)
                .expect("a fence must interrupt the pending ESC wait, not wait it out");
            fenced.unwrap();
            input.resume().unwrap();

            master.write_all(b"k").unwrap();
            let key = switchy_async::time::timeout(HANG_GUARD, next_fenced_event(&mut input))
                .await
                .expect("fresh key after ESC fence")
                .unwrap();
            assert!(
                matches!(key, Some(Event::Key(key)) if key.code == KeyCode::Char('k')),
                "expected 'k', got {key:?}"
            );
        }

        #[switchy_async::test]
        async fn drop_joins_idle_reader_thread_and_releases_tty_ownership() {
            let _owner = PTY_OWNER.lock().await;
            let (_master1, reader1) = raw_pty(80, 24);
            let mut input1 = RawFencedInput::from_raw_input(reader1).unwrap();
            assert_eq!(
                switchy_async::time::timeout(
                    Duration::from_secs(1),
                    next_fenced_event(&mut input1),
                )
                .await
                .unwrap()
                .unwrap(),
                Some(Event::Resize(80, 24))
            );
            std::thread::sleep(Duration::from_millis(15));

            let drop_started = Instant::now();
            drop(input1);
            assert!(
                drop_started.elapsed() < Duration::from_millis(200),
                "dropping idle RawFencedInput should join promptly, took {:?}",
                drop_started.elapsed()
            );

            // Exclusive RawInput ownership must already be released on drop return.
            let (_master2, reader2) = raw_pty(80, 24);
            let input2 = RawFencedInput::from_raw_input(reader2).unwrap();
            drop(input2);
        }

        #[switchy_async::test]
        async fn backpressure_does_not_deadlock_fence_or_drop() {
            let _owner = PTY_OWNER.lock().await;
            let (mut master, reader) = raw_pty(80, 24);
            let mut input = RawFencedInput::from_raw_input(reader).unwrap();

            // Fill past queue capacity so the reader thread blocks on `reader_cv`.
            let flood = vec![b'a'; RAW_INPUT_QUEUE_CAPACITY + 64];
            master.write_all(&flood).unwrap();
            bmux_test_support::wait::until("reader queue reaches backpressure cap", || {
                input.shared.state().queue.len() >= RAW_INPUT_QUEUE_CAPACITY
            });

            // Fence must wake the backpressured reader, drain everything, and never deadlock.
            input.drain_and_reset().unwrap();
            assert!(input.shared.state().queue.is_empty());
            input.resume().unwrap();

            master.write_all(b"q").unwrap();
            let event =
                switchy_async::time::timeout(Duration::from_secs(1), next_fenced_event(&mut input))
                    .await
                    .expect("key after backpressure fence")
                    .unwrap();
            assert!(
                matches!(event, Some(Event::Key(key)) if key.code == KeyCode::Char('q')),
                "expected 'q', got {event:?}"
            );

            // Refill to backpressure and verify Drop also unwinds without deadlock.
            master.write_all(&flood).unwrap();
            bmux_test_support::wait::until("reader queue refills to backpressure cap", || {
                input.shared.state().queue.len() >= RAW_INPUT_QUEUE_CAPACITY
            });
            drop(input);
        }

        #[switchy_async::test]
        async fn with_input_paused_prevents_reader_thread_from_stealing_startup_probe_reply() {
            use std::io::Read as _;
            use std::os::fd::{AsRawFd as _, FromRawFd as _};

            let _owner = PTY_OWNER.lock().await;
            let mut master_fd = -1;
            let mut slave_fd = -1;
            // SAFETY: valid out-pointers with null optional termios/winsize.
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &raw mut master_fd,
                        &raw mut slave_fd,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            // SAFETY: `master_fd` and `slave_fd` are newly opened descriptors.
            let mut master = unsafe { std::fs::File::from_raw_fd(master_fd) };
            // SAFETY: `slave_fd` is a newly opened PTY slave descriptor.
            let slave = unsafe { std::fs::File::from_raw_fd(slave_fd) };
            // SAFETY: `slave` is a live file descriptor.
            let probe_fd = unsafe { libc::dup(slave.as_raw_fd()) };
            assert!(probe_fd >= 0, "dup slave fd failed");
            // SAFETY: `probe_fd` is a newly duplicated descriptor.
            let mut probe_file = unsafe { std::fs::File::from_raw_fd(probe_fd) };
            let mut attrs = std::mem::MaybeUninit::<libc::termios>::zeroed();
            // SAFETY: `slave` is a live PTY slave and `attrs` is valid writable memory.
            assert_eq!(
                unsafe { libc::tcgetattr(slave.as_raw_fd(), attrs.as_mut_ptr()) },
                0
            );
            // SAFETY: `tcgetattr` succeeded and initialized `attrs`.
            let mut attrs = unsafe { attrs.assume_init() };
            // SAFETY: initialized termios and live PTY slave descriptor.
            unsafe {
                libc::cfmakeraw(&raw mut attrs);
                assert_eq!(
                    libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &raw const attrs),
                    0
                );
            }
            // SAFETY: live PTY slave descriptor.
            assert_eq!(
                unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
                0
            );

            let reader = bmux_tui::terminal_io::input::RawInput::from_owned_tty(slave).unwrap();
            let mut terminal = TerminalIo::new(Vec::<u8>::new());
            terminal
                .install_fenced_input(RawFencedInput::from_raw_input(reader).unwrap())
                .unwrap();

            // Simulate a startup DECRPM + DA1 probe reply arriving while the
            // background reader is paused: all bytes must be read by the probe
            // without any being stolen by `bmux-tty-input`.
            let probe_reply = b"\x1b[?69;2$y\x1b[?62;4c";
            let read_back = terminal
                .with_input_paused(|| {
                    master.write_all(probe_reply).unwrap();
                    let mut received = Vec::new();
                    let deadline = Instant::now() + Duration::from_secs(1);
                    while received.len() < probe_reply.len() && Instant::now() < deadline {
                        let mut buf = [0u8; 64];
                        match probe_file.read(&mut buf) {
                            Ok(n) if n > 0 => received.extend_from_slice(&buf[..n]),
                            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            other => panic!("unexpected probe read result: {other:?}"),
                        }
                    }
                    received
                })
                .unwrap();
            assert_eq!(read_back, probe_reply);

            // After resuming, normal interactive keys are delivered promptly
            // (skipping any initial Resize notification from RawInput).
            master.write_all(b"x").unwrap();
            let mut key_received = false;
            for _ in 0..2 {
                let event =
                    switchy_async::time::timeout(Duration::from_secs(1), terminal.next_event())
                        .await
                        .expect("event after startup probe")
                        .unwrap();
                match event {
                    Some(Event::Resize(_, _)) => {}
                    Some(Event::Key(key)) if key.code == KeyCode::Char('x') => {
                        key_received = true;
                        break;
                    }
                    other => panic!("expected 'x' after probe resume, got {other:?}"),
                }
            }
            assert!(key_received, "expected 'x' after probe resume");
        }
    }
}
