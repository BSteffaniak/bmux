//! This process's terminal as the screen and keyboard of a command on a host
//! (`bmux remote exec --terminal`).
//!
//! bmux only passes bytes on and never draws: the command there talks to the
//! terminal here, as over SSH. What it leaves switched on is switched off at
//! the end, so whichever way it ended the terminal is as it was.
use super::exec::next;
use super::stdio::{self, To, Writer};
use bmux_plugin_sdk::rt::signal::{Signal, SignalKind};
use bmux_plugin_sdk::rt::{self, time};
use bmux_remote_transport::command::client::{Event, Input, Output, Screen, Stopper};
use bmux_remote_transport::command::{Ending, Size, Stop, Terminal};
use bmux_terminal::terminal;
use bmux_terminal_grid::TerminalProtocolTracker;
use std::io;
use std::time::Duration;
use switchy_async::sync::mpsc;
use switchy_process::IsTerminal as _;
use switchy_thread::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use switchy_thread::sync::{Arc, Mutex, PoisonError};

/// A host that said nothing for so long is asked whether it is there.
const PING_AFTER: Duration = Duration::from_secs(3);
/// How long it may take to answer before the user is told.
const ANSWER: Duration = Duration::from_secs(5);
/// How long a program gets to notice a size before the right one follows.
const REDRAW: Duration = Duration::from_millis(50);
/// Where the system doesn't tell of a new size, it is looked up this often.
const LOOK: Duration = Duration::from_millis(500);
/// Typed bytes that wait for the host; whoever pastes more waits too.
const TYPED: usize = 256 * 1024;
/// How long a terminal may take to show the rest when there is no more to come.
const SHOWING: Duration = Duration::from_secs(2);
/// Who types nothing for so long is done with a paste.
const PAUSE: Duration = Duration::from_secs(1);
/// What a terminal sends around a paste for programs that asked for it.
const PASTED: &[u8] = b"\x1b[201~";
/// What nobody sees or minds if it is off already, and bmux doesn't follow: the
/// cursor is shown, and keys, the mouse and changes of size or colors are told
/// as they usually are.
const USUAL: &[u8] = b"\x1b[?25h\x1b[>4m\x1b[?1016l\x1b[?2031l\x1b[?2048l";
/// What else a program tidies up itself, unless it was cut off: keyboard flags,
/// the lines that scroll (around which the cursor stays), inserting, wrapping,
/// charset and cursor shape.
const UNTIDY: &[u8] = b"\x1b[=0u\x1b7\x1b[r\x1b8\x1b[4l\x1b[?7h\x1b(B\x0f\x1b[0 q";
/// What programs look at to know a terminal, besides `TERM`.
const DESCRIBES: [&str; 3] = ["COLORTERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION"];

fn size() -> Size {
    terminal::size().map_or_default(|(columns, rows)| Size { columns, rows })
}

/// The terminal this process has.
///
/// # Errors
///
/// It has none, or not for both its input and its output. Going on without one
/// would mix up a program's output and errors, or have it wait for keys nobody
/// can type: who wants no terminal does not ask for one.
pub fn here() -> Result<Terminal, String> {
    if !switchy_process::stdin().is_terminal() || !switchy_process::stdout().is_terminal() {
        return Err(
            "--terminal needs a terminal here, and the input or the output is none; leave it out \
             to use pipes and files"
                .to_owned(),
        );
    }
    // Its console gives keys as events, not as the bytes a terminal there takes.
    if cfg!(windows) {
        return Err("--terminal does not work on Windows yet".to_owned());
    }
    Ok(Terminal {
        size: size(),
        kind: switchy_env::var("TERM").ok(),
        environment: DESCRIBES
            .into_iter()
            .filter_map(|name| Some((name.to_owned(), switchy_env::var(name).ok()?)))
            .collect(),
    })
}

/// Raw mode, until it is dropped or this process panics.
struct Raw;

impl Raw {
    fn enter() -> io::Result<Self> {
        panics::undone();
        // Dropped if this fails, too.
        let raw = Self;
        terminal::enable_raw_mode()?;
        Ok(raw)
    }
}

/// Raw mode, where a shell changed the terminal for itself while this process was
/// stopped. Whoever holds [`Raw`] asks for it.
fn raw_again() {
    let _ = terminal::disable_raw_mode();
    let _ = terminal::enable_raw_mode();
}

impl Drop for Raw {
    fn drop(&mut self) {
        panics::expect(None);
        let _ = terminal::disable_raw_mode();
    }
}

/// A panic ends this process, whichever thread it was in, and leaves the
/// terminal as it was: without that thread the rest may never end. Its message
/// is to be read, so raw mode ends before.
#[cfg(not(feature = "simulator"))]
mod panics {
    use super::terminal;
    use std::io::Write as _;
    use std::sync::{Mutex, Once, PoisonError}; // simulation-safe: not built into simulations

    /// While the terminal is raw: what switches off all that is on.
    static UNDO: Mutex<Option<Vec<u8>>> = Mutex::new(None);

    pub(super) fn expect(undo: Option<Vec<u8>>) {
        *UNDO.lock().unwrap_or_else(PoisonError::into_inner) = undo;
    }

    pub(super) fn undone() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |panic| {
                let undo = UNDO.lock().unwrap_or_else(PoisonError::into_inner).take();
                // Kept to the end: nothing that still waits is shown after it.
                let mut output = switchy_process::stdout().lock();
                if let Some(undo) = &undo {
                    let _ = output.write_all(undo).and_then(|()| output.flush());
                    let _ = terminal::disable_raw_mode();
                }
                previous(panic);
                if undo.is_some() {
                    std::process::exit(super::super::exec::FAILED); // simulation-safe: not built into simulations
                }
            }));
        });
        expect(Some(Vec::new()));
    }
}

/// A simulation's processes share one hook, which is not theirs to change.
#[cfg(feature = "simulator")]
mod panics {
    pub(super) fn expect(_undo: Option<Vec<u8>>) {}
    pub(super) const fn undone() {}
}

/// What gives the terminal back as it was, after a program that wrote what
/// `modes` followed, and any escape sequence at all if it was `styled`. `whole`
/// when it came to its own end: then it left the cursor where it wants.
fn give_back(modes: &TerminalProtocolTracker, styled: bool, whole: bool) -> Vec<u8> {
    let mut last = Vec::new();
    if styled {
        let undo = undo(modes);
        if !whole || !undo.is_empty() {
            // First whatever was cut off in the middle, last the colors.
            last.push(0x18);
            last.extend(undo);
            last.extend_from_slice(b"\x1b[0m");
        }
        last.extend_from_slice(USUAL);
        if !whole {
            last.extend_from_slice(UNTIDY);
        }
    }
    if !whole {
        last.extend_from_slice(b"\r\n");
    }
    last
}

/// What switches off all that a program left on, of what bmux follows.
fn undo(modes: &TerminalProtocolTracker) -> Vec<u8> {
    let state = modes.protocol_state();
    let alternate = modes.alternate_screen();
    let mut undo = Vec::new();
    let mut when = |on: bool, bytes: &[u8]| {
        if on {
            undo.extend_from_slice(bytes);
        }
    };
    let pops = |alternate: bool| match state.keyboard_modes.stack(alternate).entries().len() {
        0 => String::new(),
        count => format!("\x1b[<{count}u"),
    };
    when(modes.synchronized_update(), b"\x1b[?2026l");
    when(state.mouse_x10, b"\x1b[?9l");
    when(state.mouse_press_release, b"\x1b[?1000l");
    when(state.mouse_button_motion, b"\x1b[?1002l");
    when(state.mouse_any_motion, b"\x1b[?1003l");
    when(state.mouse_utf8, b"\x1b[?1005l");
    when(state.mouse_sgr, b"\x1b[?1006l");
    when(state.mouse_urxvt, b"\x1b[?1015l");
    when(state.alternate_scroll_off, b"\x1b[?1007h");
    when(state.focus_events, b"\x1b[?1004l");
    when(state.bracketed_paste, b"\x1b[?2004l");
    when(state.application_cursor, b"\x1b[?1l");
    when(state.application_keypad, b"\x1b>");
    when(alternate, pops(true).as_bytes());
    when(alternate, b"\x1b[?1049l");
    when(true, pops(false).as_bytes());
    undo
}

/// What the user sees: the command's output, and bmux's own words in between.
struct Display {
    pieces: mpsc::UnboundedSender<Vec<u8>>,
    modes: TerminalProtocolTracker,
    /// Whether it wrote any escape sequence.
    styled: bool,
    /// Told once nobody looks any more.
    closed: mpsc::BoundedReceiver<()>,
    done: rt::JoinHandle<()>,
}

impl Display {
    /// The queue is as short as what the host may send before `screen` says
    /// that something was shown.
    fn new(screen: Screen) -> Self {
        let (pieces, mut queued) = mpsc::unbounded_channel::<Vec<u8>>();
        let (close, closed) = mpsc::channel(1);
        let done = rt::spawn_named("remote-exec-display", async move {
            let writer = Writer::new();
            // Told in larger pieces, and always when the host may wait for it.
            let mut shown = 0;
            while let Some(piece) = queued.recv().await {
                let length = piece.len();
                if !writer.write(To::Output, piece).await {
                    let _ = close.send(()).await;
                    return;
                }
                shown += length;
                if shown >= command_window() / 4 {
                    let _ = screen.shown(shown).await;
                    shown = 0;
                }
            }
            writer.finish().await;
        });
        Self {
            pieces,
            modes: TerminalProtocolTracker::new(),
            styled: false,
            closed,
            done,
        }
    }

    fn show(&mut self, output: Vec<u8>) {
        self.modes.process(&output);
        self.styled |= output.contains(&0x1b);
        panics::expect(Some(give_back(&self.modes, self.styled, false)));
        let _ = self.pieces.send(output);
    }

    /// Everything is shown, and the terminal is as it was before ([`give_back`]).
    async fn finish(self, whole: bool) {
        let last = give_back(&self.modes, self.styled, whole);
        if !last.is_empty() {
            let _ = self.pieces.send(last);
        }
        drop(self.pieces);
        if whole {
            let _ = self.done.await;
        } else {
            let _ = time::timeout(SHOWING, self.done).await;
        }
    }
}

const fn command_window() -> usize {
    bmux_remote_transport::command::OUTPUT_WINDOW
}

/// Whether what is typed asks to interrupt: Ctrl-C as a byte, or as the longer
/// sequence of a keyboard mode that a program there switched on.
fn interrupts(typed: &[u8]) -> bool {
    let sequence = |start: &[u8], end: u8| {
        typed.windows(start.len()).enumerate().any(|(at, window)| {
            window == start
                && typed[at + start.len()..]
                    .iter()
                    .find(|byte| byte.is_ascii_alphabetic() || **byte == b'~')
                    == Some(&end)
        })
    };
    typed.contains(&0x03) || sequence(b"\x1b[99;5", b'u') || sequence(b"\x1b[27;5;99", b'~')
}

/// Follows the marks around a paste, a byte at a time.
#[derive(Default)]
struct Paste {
    /// How much of a mark was read, and whether it is the first one.
    read: usize,
    first: bool,
    open: bool,
}

impl Paste {
    /// Whether a paste ended with `byte`.
    fn follow(&mut self, byte: u8) -> bool {
        let read = std::mem::take(&mut self.read);
        match (read, byte) {
            (0..4, _) if byte == PASTED[read] => self.read = read + 1,
            (4, b'0' | b'1') => {
                self.read = 5;
                self.first = byte == b'0';
            }
            (5, b'~') => {
                self.open = self.first;
                return !self.first;
            }
            (_, 0x1b) => self.read = 1,
            _ => {}
        }
        false
    }
}

/// What is typed, on its way to the host. When some of it has to be dropped, all
/// that belongs to it is: half a paste with a hole in it may do anything there.
#[derive(Default)]
struct Typing {
    paste: Paste,
    dropping: bool,
    /// The host got the first mark of a paste and not the last.
    unclosed: bool,
}

impl Typing {
    /// What of `chunk` to send, if there is `room`, and whether some is lost.
    /// `paused` when nothing was typed for a while before it.
    fn take(&mut self, chunk: &[u8], room: bool, paused: bool) -> (Vec<u8>, bool) {
        let (mut send, mut lost, mut rest) = (Vec::new(), false, chunk);
        if self.dropping && paused {
            self.paste = Paste::default();
            self.go_on(&mut send);
        }
        loop {
            if self.dropping {
                lost = true;
                let Some(end) = rest.iter().position(|byte| self.paste.follow(*byte)) else {
                    break;
                };
                rest = &rest[end + 1..];
                self.go_on(&mut send);
            }
            if rest.is_empty() {
                break;
            }
            if room {
                for byte in rest {
                    self.paste.follow(*byte);
                }
                self.unclosed = self.paste.open;
                send.extend_from_slice(rest);
                break;
            }
            self.dropping = true;
        }
        (send, lost)
    }

    /// What was dropped is over. A program that waits for the end of a paste gets
    /// it, or it would take all that follows for more of it.
    fn go_on(&mut self, send: &mut Vec<u8>) {
        self.dropping = false;
        if std::mem::take(&mut self.unclosed) {
            send.extend_from_slice(PASTED);
        }
    }
}

/// How the keyboard and the rest of the relay know of each other.
#[derive(Default)]
struct Line {
    /// The host does not answer.
    silent: AtomicBool,
    /// Some of what was typed meanwhile was dropped.
    lost: AtomicBool,
}

/// Send what is typed. While the host is silent, Ctrl-C is for bmux instead,
/// which `leave` is told.
async fn keyboard(mut input: Input, line: Arc<Line>, leave: mpsc::BoundedSender<()>) {
    let stopper = input.stopper();
    let waiting = Arc::new(AtomicUsize::new(0));
    let (typed, mut queued) = mpsc::unbounded_channel::<Vec<u8>>();
    let backlog = Arc::clone(&waiting);
    let sending = async move {
        while let Some(chunk) = queued.recv().await {
            if input.write(&chunk).await.is_err() {
                return;
            }
            backlog.fetch_sub(chunk.len(), Ordering::SeqCst);
        }
    };
    let reading = async move {
        let silent = || line.silent.load(Ordering::SeqCst);
        let full = || waiting.load(Ordering::SeqCst) >= TYPED;
        let mut chunks = stdio::input();
        let mut typing = Typing::default();
        let mut before = time::Instant::now();
        while let Some(Ok(chunk)) = chunks.recv().await {
            let paused = before.elapsed() >= PAUSE;
            before = time::Instant::now();
            if silent() && interrupts(&chunk) {
                let _ = leave.send(()).await;
                return;
            }
            while full() && !silent() {
                time::sleep(Duration::from_millis(5)).await;
            }
            // Only a silent host leaves no room: what no one takes is dropped,
            // so that a later Ctrl-C is heard.
            let (send, lost) = typing.take(&chunk, !full(), paused);
            if lost {
                line.lost.store(true, Ordering::SeqCst);
            }
            if !send.is_empty() {
                waiting.fetch_add(send.len(), Ordering::SeqCst);
                let _ = typed.send(send);
            }
        }
        // The input of a terminal ends when it is closed.
        let _ = stopper.stop(Stop::Hangup).await;
    };
    switchy_async::join!(sending, reading);
}

/// Look at the size here, which is `known` then; whether it is another. Only one
/// looks at a time: a size read before another's is not kept after it.
fn look(known: &Mutex<Size>) -> Option<Size> {
    let mut known = known.lock().unwrap_or_else(PoisonError::into_inner);
    let now = size();
    (std::mem::replace(&mut *known, now) != now).then_some(now)
}

/// Tell the terminal there of every size this one gets after it was `known`.
async fn sizes(screen: Screen, known: Arc<Mutex<Size>>) {
    let mut signal = Signal::new(SignalKind::WindowChange).ok();
    loop {
        if let Some(now) = look(&known)
            && screen.resize(now).await.is_err()
        {
            return;
        }
        let told = match &mut signal {
            Some(signal) => signal.recv().await.is_some(),
            None => false,
        };
        if !told {
            signal = None;
            time::sleep(LOOK).await;
        }
    }
}

/// Have what runs there draw itself again: something else wrote over it. It does
/// for a new size, so it gets one for a moment, and then the one that is `known`
/// by then.
async fn redraw(screen: Screen, known: Arc<Mutex<Size>>) {
    let current = || *known.lock().unwrap_or_else(PoisonError::into_inner);
    let mut other = current();
    if other.rows > 1 {
        other.rows -= 1;
    } else {
        other.columns = other.columns.saturating_add(1);
    }
    let _ = screen.resize(other).await;
    time::sleep(REDRAW).await;
    loop {
        let size = current();
        // If it changed while this was sent, it may have come before this.
        if screen.resize(size).await.is_err() || current() == size {
            return;
        }
    }
}

/// How long the host said nothing, and what was done about it.
enum Heard {
    Lately,
    Asked,
    /// The user was told.
    Silent,
}

/// Be the terminal of a command on `host` until it ends. `signals` passes on
/// what asks this process to end, and tells when that is given up.
///
/// The terminal is as it was before when this returns.
///
/// # Errors
///
/// * The connection was lost, or the user did not wait for it any longer
pub async fn relay<S: rt::io::Duplex, F: Future<Output = ()> + Send + 'static>(
    host: &str,
    began: Size,
    input: Input,
    screen: Screen,
    output: Output<S>,
    signals: impl FnOnce(Stopper, mpsc::BoundedSender<()>) -> F,
) -> io::Result<Ending> {
    let raw = Raw::enter()?;
    let (gave_up, giving_up) = mpsc::channel(1);
    let (leave, leaving) = mpsc::channel(1);
    let line = Arc::<Line>::default();
    let known = Arc::new(Mutex::new(began));
    let stopper = input.stopper();
    drop(rt::spawn_named(
        "remote-exec-signals",
        signals(stopper.clone(), gave_up),
    ));
    drop(rt::spawn_named(
        "remote-exec-input",
        keyboard(input, Arc::clone(&line), leave),
    ));
    drop(rt::spawn_named(
        "remote-exec-size",
        sizes(screen.clone(), Arc::clone(&known)),
    ));
    let mut display = Display::new(screen.clone());
    let ending = Relay {
        host,
        screen,
        known,
        stopper,
        line,
        giving_up,
        leaving,
    }
    .until_the_end(output, &mut display)
    .await;
    let whole = matches!(ending, Ok(Ending::Exited { .. }));
    display.finish(whole).await;
    drop(raw);
    ending
}

struct Relay<'a> {
    host: &'a str,
    screen: Screen,
    known: Arc<Mutex<Size>>,
    stopper: Stopper,
    line: Arc<Line>,
    giving_up: mpsc::BoundedReceiver<()>,
    leaving: mpsc::BoundedReceiver<()>,
}

impl Relay<'_> {
    async fn until_the_end<S: rt::io::Duplex>(
        mut self,
        mut output: Output<S>,
        display: &mut Display,
    ) -> io::Result<Ending> {
        let mut heard = Heard::Lately;
        let mut looked_at = true;
        let mut continued = Signal::new(SignalKind::Continue).ok();
        loop {
            let patience = match heard {
                Heard::Lately => PING_AFTER,
                Heard::Asked | Heard::Silent => ANSWER,
            };
            let event = switchy_async::select! {
                event = output.next() => event?,
                () = time::sleep(patience) => {
                    heard = self.unheard(&heard, display);
                    continue;
                }
                () = next(&mut continued) => {
                    self.go_on();
                    continue;
                }
                Some(()) = self.leaving.recv() => {
                    return Err(io::Error::other("you did not wait for it any longer"));
                }
                Some(()) = self.giving_up.recv() => {
                    return Err(io::Error::other("the host did not confirm the end"));
                }
                Some(()) = display.closed.recv(), if looked_at => {
                    looked_at = false;
                    let _ = self.stopper.stop(Stop::Hangup).await;
                    continue;
                }
            };
            if matches!(heard, Heard::Silent) {
                self.back(display);
            }
            heard = Heard::Lately;
            match event {
                Event::Output(bytes) | Event::Error(bytes) => display.show(bytes),
                Event::Alive => {}
                Event::Ended(ending) => return Ok(ending),
            }
        }
    }

    /// Nothing came for a while. Nothing here waits: the connection may be stuck.
    fn unheard(&self, heard: &Heard, display: &Display) -> Heard {
        match heard {
            Heard::Lately => {
                let screen = self.screen.clone();
                drop(rt::spawn_named("remote-exec-ping", async move {
                    let _ = screen.ping().await;
                }));
                Heard::Asked
            }
            Heard::Asked => {
                self.line.silent.store(true, Ordering::SeqCst);
                self.say(display, "does not answer; waiting for it, Ctrl-C ends this");
                Heard::Silent
            }
            Heard::Silent => Heard::Silent,
        }
    }

    fn back(&self, display: &Display) {
        self.line.silent.store(false, Ordering::SeqCst);
        let lost = self.line.lost.swap(false, Ordering::SeqCst);
        self.say(
            display,
            if lost {
                "answers again; not all that was typed meanwhile was kept"
            } else {
                "answers again"
            },
        );
        self.redraw();
    }

    /// This process was stopped, and goes on: a shell had the terminal, and its
    /// size may have changed without a word.
    fn go_on(&self) {
        raw_again();
        look(&self.known);
        self.redraw();
    }

    fn redraw(&self) {
        drop(rt::spawn_named(
            "remote-exec-redraw",
            redraw(self.screen.clone(), Arc::clone(&self.known)),
        ));
    }

    /// Its own words, on a line of their own.
    fn say(&self, display: &Display, what: &str) {
        let host = bmux_cli_output::printable_line(self.host);
        let line = format!("\r\n\x1b[0mbmux: {host} {what}\r\n");
        let _ = display.pieces.send(line.into_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_a_program_left_on_is_switched_off() {
        let mut modes = TerminalProtocolTracker::new();
        assert_eq!(undo(&modes), Vec::<u8>::new());
        let on = "\x1b[?1h\x1b=\x1b[>1u\x1b[?1049h\x1b[>5u\x1b[>7u\x1b[?1000h\x1b[?1002h\x1b[?1003h\
                  \x1b[?1006h\x1b[?1004h\x1b[?2004h\x1b[?1007l\x1b[?2026h";
        modes.process(on.as_bytes());
        let last = undo(&modes);
        modes.process(&last);
        assert!(!modes.alternate_screen() && !modes.synchronized_update());
        assert_eq!(
            modes.protocol_state(),
            TerminalProtocolTracker::new().protocol_state(),
            "{}",
            last.escape_ascii()
        );
        // One that cleaned up after itself is left alone.
        assert_eq!(undo(&modes), Vec::<u8>::new());
    }

    #[test]
    fn what_bmux_does_not_follow_is_switched_off_too() {
        let modes = TerminalProtocolTracker::new();
        let holds = |last: &[u8], part: &[u8]| last.windows(part.len()).any(|at| at == part);
        for whole in [true, false] {
            let last = give_back(&modes, true, whole);
            for part in ["?25h", ">4m", "?1016l", "?2031l", "?2048l"] {
                let part = format!("\x1b[{part}");
                assert!(holds(&last, part.as_bytes()), "{whole} {part:?}");
            }
            assert_eq!(holds(&last, b"\x1b[r"), !whole);
        }
        // Nothing to give back, and the terminal may know no such sequences.
        assert_eq!(give_back(&modes, false, true), b"");
        assert_eq!(give_back(&modes, false, false), b"\r\n");
    }

    #[test]
    fn a_paste_is_kept_up_to_a_point_and_then_dropped_to_its_end() {
        let take = |typing: &mut Typing, chunk: &str, room, paused| {
            let (send, lost) = typing.take(chunk.as_bytes(), room, paused);
            (String::from_utf8(send).unwrap(), lost)
        };
        let kept = |text: &str| (text.to_owned(), false);
        let some = |text: &str| (text.to_owned(), true);
        let mut typing = Typing::default();
        assert_eq!(
            take(&mut typing, "\x1b[200~ab", true, false),
            kept("\x1b[200~ab")
        );
        assert_eq!(take(&mut typing, "cd", false, false), some(""));
        // There is room again, but what comes is the rest of it.
        assert_eq!(take(&mut typing, "ef\x1b[20", true, false), some(""));
        assert_eq!(
            take(&mut typing, "1~next", true, false),
            some("\x1b[201~next")
        );
        assert_eq!(take(&mut typing, "more", true, false), kept("more"));

        // Without marks it ends when nothing comes for a while.
        assert_eq!(take(&mut typing, "x", false, false), some(""));
        assert_eq!(take(&mut typing, "y", true, false), some(""));
        assert_eq!(take(&mut typing, "z", true, true), kept("z"));

        // One that was dropped from its first mark on leaves no mark.
        assert_eq!(take(&mut typing, "a\x1b[200~b", false, false), some(""));
        assert_eq!(take(&mut typing, "c\x1b[201~d", true, false), some("d"));
        // A mark that never comes keeps nobody from typing.
        assert_eq!(
            take(&mut typing, "\x1b[200~", true, false),
            kept("\x1b[200~")
        );
        assert_eq!(take(&mut typing, "a", false, false), some(""));
        assert_eq!(take(&mut typing, "b", true, true), kept("\x1b[201~b"));
    }

    /// The part of the next test that panics, in a process of its own, and not in
    /// simulator builds either.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[test]
    fn a_panic_on_a_terminal() {
        if switchy_env::var("BMUX_TEST_PANIC").is_err() {
            return;
        }
        // Without unwinding nothing is dropped.
        std::mem::forget(Raw::enter().unwrap());
        let mut modes = TerminalProtocolTracker::new();
        modes.process(b"\x1b[?1049h");
        panics::expect(Some(give_back(&modes, true, false)));
        let _ = std::thread::spawn(|| panic!("on purpose")).join();
        switchy_process::println!("it went on");
    }

    /// Not in simulator builds: it runs this program under a real shell on a real terminal.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[test]
    fn a_panic_ends_bmux_and_gives_the_terminal_back() {
        let script = r#"before=$(stty -g)
BMUX_TEST_PANIC=1 "$0" --exact cli::screen::tests::a_panic_on_a_terminal --nocapture
echo "code=$?"; [ "$(stty -g)" = "$before" ] && echo restored"#;
        let mut process = bmux_pty::PtyCommand::new("/bin/sh")
            .args(["-c", script])
            .arg(std::env::current_exe().unwrap())
            .spawn(bmux_pty::PtySize::new(100, 30))
            .unwrap();
        let mut said = Vec::new();
        loop {
            match process.next_event_timeout(Duration::from_mins(1)) {
                Some(bmux_pty::PtyEvent::Exited(_)) => break,
                Some(bmux_pty::PtyEvent::Output(bytes)) => said.extend(bytes),
                other => panic!("{other:?}: {}", said.escape_ascii()),
            }
        }
        let said = String::from_utf8_lossy(&said);
        for part in [
            "\x1b[?1049l",
            "\x1b[?25h",
            "\x1b[r",
            "\x1b[>4m",
            "on purpose",
            "code=255",
            "restored",
        ] {
            assert!(said.contains(part), "{part:?} is missing: {said:?}");
        }
        assert!(!said.contains("it went on"), "{said:?}");
    }

    #[test]
    fn ctrl_c_is_known_in_every_keyboard_mode() {
        for typed in [
            "\x03",
            "ab\x03",
            "\x1b[99;5u",
            "\x1b[99;5:1u",
            "\x1b[27;5;99~",
        ] {
            assert!(interrupts(typed.as_bytes()), "{typed:?}");
        }
        for typed in ["c", "\x1b[A", "\x1b[99;2u", "\x1b[99;5", "\x1b[99u", ""] {
            assert!(!interrupts(typed.as_bytes()), "{typed:?}");
        }
    }
}
