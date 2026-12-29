//! This process's terminal as the screen and keyboard of a command on a host
//! (`bmux remote exec --terminal`).
//!
//! bmux only passes bytes on and never draws: the command there talks to the
//! terminal here, as over SSH. What it leaves switched on is switched off at
//! the end, so whichever way it ended the terminal is as it was.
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
                if let Some(undo) = &undo {
                    let mut output = switchy_process::stdout().lock();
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

/// What switches off all that a program left on.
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
            closed,
            done,
        }
    }

    fn show(&mut self, output: Vec<u8>) {
        self.modes.process(&output);
        panics::expect(Some(undo(&self.modes)));
        let _ = self.pieces.send(output);
    }

    /// Everything is shown, and the terminal is as it was before. `whole` when
    /// the command came to its own end: then it left the cursor where it wants.
    async fn finish(self, whole: bool) {
        let mut last = undo(&self.modes);
        if !whole || !last.is_empty() {
            // First whatever was cut off in the middle, last the cursor and
            // colors, which many programs change.
            last.insert(0, 0x18);
            last.extend_from_slice(b"\x1b[0m\x1b[?25h");
        }
        if !whole {
            // Nor did it tidy up what bmux doesn't follow: the lines that scroll
            // (around which the cursor stays), wrapping, charset, cursor shape.
            last.extend_from_slice(b"\x1b7\x1b[r\x1b8\x1b[?7h\x1b(B\x0f\x1b[0 q\r\n");
        }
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

/// Send what is typed. While the host is `silent`, Ctrl-C is for bmux instead,
/// which `leave` is told.
async fn keyboard(mut input: Input, silent: Arc<AtomicBool>, leave: mpsc::BoundedSender<()>) {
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
        let mut chunks = stdio::input();
        while let Some(Ok(chunk)) = chunks.recv().await {
            if silent.load(Ordering::SeqCst) && interrupts(&chunk) {
                let _ = leave.send(()).await;
                return;
            }
            while waiting.load(Ordering::SeqCst) >= TYPED && !silent.load(Ordering::SeqCst) {
                time::sleep(Duration::from_millis(5)).await;
            }
            // Only a silent host gets there: what no one takes is dropped, so
            // that a later Ctrl-C is heard.
            if waiting.load(Ordering::SeqCst) < TYPED {
                waiting.fetch_add(chunk.len(), Ordering::SeqCst);
                let _ = typed.send(chunk);
            }
        }
        // The input of a terminal ends when it is closed.
        let _ = stopper.stop(Stop::Hangup).await;
    };
    switchy_async::join!(sending, reading);
}

/// Tell the terminal there of every size this one gets after it was `known`.
async fn sizes(screen: Screen, known: Arc<Mutex<Size>>) {
    let mut signal = Signal::new(SignalKind::WindowChange).ok();
    loop {
        let now = size();
        let changed = {
            let mut known = known.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::replace(&mut *known, now) != now
        };
        if changed && screen.resize(now).await.is_err() {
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

/// Have what runs there draw itself again: bmux wrote over it. It does for a
/// new size, so it gets one for a moment.
async fn redraw(screen: &Screen, size: Size) {
    let other = if size.rows > 1 {
        Size {
            rows: size.rows - 1,
            ..size
        }
    } else {
        Size {
            columns: size.columns.saturating_add(1),
            ..size
        }
    };
    let _ = screen.resize(other).await;
    time::sleep(REDRAW).await;
    let _ = screen.resize(size).await;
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
    let silent = Arc::new(AtomicBool::new(false));
    let known = Arc::new(Mutex::new(began));
    let stopper = input.stopper();
    drop(rt::spawn_named(
        "remote-exec-signals",
        signals(stopper.clone(), gave_up),
    ));
    drop(rt::spawn_named(
        "remote-exec-input",
        keyboard(input, Arc::clone(&silent), leave),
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
        silent,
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
    silent: Arc<AtomicBool>,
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
                self.silent.store(true, Ordering::SeqCst);
                self.say(display, "does not answer; waiting for it, Ctrl-C ends this");
                Heard::Silent
            }
            Heard::Silent => Heard::Silent,
        }
    }

    fn back(&self, display: &Display) {
        self.silent.store(false, Ordering::SeqCst);
        self.say(display, "answers again");
        let (screen, known) = (self.screen.clone(), Arc::clone(&self.known));
        drop(rt::spawn_named("remote-exec-redraw", async move {
            let size = *known.lock().unwrap_or_else(PoisonError::into_inner);
            redraw(&screen, size).await;
        }));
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

    /// The part of the next test that panics, in a process of its own.
    #[cfg(unix)]
    #[test]
    fn a_panic_on_a_terminal() {
        if switchy_env::var("BMUX_TEST_PANIC").is_err() {
            return;
        }
        // Without unwinding nothing is dropped.
        std::mem::forget(Raw::enter().unwrap());
        panics::expect(Some(b"\x1b[?1049l".to_vec()));
        let _ = std::thread::spawn(|| panic!("on purpose")).join();
        switchy_process::println!("it went on");
    }

    #[cfg(unix)]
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
        for part in ["\x1b[?1049l", "on purpose", "code=255", "restored"] {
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
