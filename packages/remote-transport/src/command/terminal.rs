//! The host's side of a command on a terminal of its own ([`super::Ask::Terminal`]).
//!
//! [`bmux_pty`] runs it, as it does what runs in a pane. What is here carries
//! the terminal over a stream, within what the device can take of it.
use super::host::{Asked, Chunk, Leader, OWN_VARIABLES, supervise};
use super::wire::{Frame, Kind, MAX_DATA};
use super::{Ending, INPUT_WINDOW, Size, Stopped, Terminal};
use bmux_plugin_runtime::rt::process::{Command, Signal, Stdio};
use bmux_plugin_runtime::rt::{self, time};
use bmux_pty::{PtyCommand, PtyControl, PtyEvent, PtyExit, PtyProcess, PtySize};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::pin::pin;
use std::time::Duration;
use switchy_async::sync::{Semaphore, mpsc, watch};
use switchy_thread::sync::Arc;

/// A terminal's size when the device does not know its own.
const USUAL_SIZE: Size = Size {
    columns: 80,
    rows: 24,
};
/// What a terminal of an unknown kind is said to be: every system knows it, and
/// today's terminals understand it.
const USUAL_KIND: &str = "xterm-256color";
/// What this process's own terminal, if it had one, says of itself to those
/// that run in it: the command's terminal is another.
const OWN_TERMINAL: [&str; 24] = [
    "BMUX_IMAGE_PROTOCOL",
    "BMUX_NESTED_SHARE",
    "BMUX_PANE",
    "BMUX_PANE_ID",
    "BMUX_SESSION_ID",
    "COLORTERM",
    "COLUMNS",
    "ITERM_SESSION_ID",
    "KITTY_LISTEN_ON",
    "KITTY_PID",
    "KITTY_WINDOW_ID",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "LINES",
    "STY",
    "TERMCAP",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TMUX",
    "TMUX_PANE",
    "VTE_VERSION",
    "WEZTERM_PANE",
    "WINDOWID",
    "WT_SESSION",
];
/// How often what only polling tells is looked at.
const POLL: Duration = Duration::from_millis(10);
/// How long a program gets to notice a size before the one it had before follows:
/// a program that finds the size unchanged has nothing to draw.
const NOTICE: Duration = Duration::from_millis(50);
/// How long the host's list of terminal kinds may take to answer.
const LOOKUP: Duration = Duration::from_secs(2);

const fn pty_size(size: Size) -> PtySize {
    if size.columns == 0 || size.rows == 0 {
        return PtySize::new(USUAL_SIZE.columns, USUAL_SIZE.rows);
    }
    PtySize::new(size.columns, size.rows)
}

/// Whether this machine knows terminals of `kind`; `None` when it can't tell.
async fn knows(kind: &str) -> Option<bool> {
    if kind == USUAL_KIND {
        return Some(true);
    }
    if kind.starts_with('-')
        || !kind
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_+.".contains(&byte))
    {
        return Some(false);
    }
    let mut command = Command::new("infocmp");
    command
        .arg(kind)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut lookup = command.spawn().ok()?;
    let status = time::timeout(LOOKUP, lookup.wait()).await.ok()?.ok()?;
    Some(status.success())
}

/// Start `program` on a terminal like `terminal`.
pub(super) async fn spawn(
    program: &str,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
    directory: Option<&Path>,
    terminal: &Terminal,
) -> io::Result<PtyProcess> {
    let mut command = PtyCommand::new(program).args(arguments);
    for name in OWN_VARIABLES.iter().chain(&OWN_TERMINAL) {
        command = command.env_remove(name);
    }
    if let Some(kind) = terminal.kind.as_deref().filter(|kind| !kind.is_empty()) {
        let known = knows(kind).await != Some(false);
        command = command.env("TERM", if known { kind } else { USUAL_KIND });
    }
    for (name, value) in terminal.environment.iter().chain(environment) {
        command = command.env(name, value);
    }
    if let Some(directory) = directory {
        command = command.current_dir(directory);
    }
    command.spawn(pty_size(terminal.size))
}

/// The size a device wants its terminal to have.
#[derive(Clone, Copy)]
struct Wanted {
    size: PtySize,
    /// Another one it wanted before that, and how often it changed its mind:
    /// going back to the first size asks the program to draw itself again.
    before: PtySize,
    changes: u64,
}

/// What a device does to a command's terminal, besides typing.
pub(super) struct Screen {
    /// Output the device takes more of. Closed once it takes none ever.
    room: Arc<Semaphore>,
    size: watch::Sender<Wanted>,
    /// Answers whether this host is there.
    frames: mpsc::BoundedSender<Frame>,
}

/// The other end of a [`Screen`].
pub(super) struct Shown {
    room: Arc<Semaphore>,
    /// What the terminal began with.
    began: PtySize,
    size: watch::Receiver<Wanted>,
}

impl Screen {
    /// Of a terminal that has `size`.
    pub(super) fn new(frames: mpsc::BoundedSender<Frame>, size: PtySize) -> (Self, Shown) {
        let room = Arc::new(Semaphore::new(super::OUTPUT_WINDOW));
        let (sender, receiver) = watch::channel(Wanted {
            size,
            before: size,
            changes: 0,
        });
        (
            Self {
                room: Arc::clone(&room),
                size: sender,
                frames,
            },
            Shown {
                room,
                began: size,
                size: receiver,
            },
        )
    }

    /// Take a frame only a device with a terminal sends; false for any other.
    pub(super) fn take(&self, frame: &Frame) -> bool {
        match frame.kind {
            // Also one for a command that just ended: the device can't know yet, and
            // what follows still has to be read, or its end is lost.
            Kind::Resize => frame.resized().is_ok_and(|size| {
                let size = pty_size(size);
                self.size.send_if_modified(|wanted| {
                    let changed = wanted.size != size;
                    if changed {
                        *wanted = Wanted {
                            size,
                            before: wanted.size,
                            changes: wanted.changes + 1,
                        };
                    }
                    changed
                });
                true
            }),
            Kind::Credit => frame.credited().is_ok_and(|credit| {
                // More than was sent is not believed.
                let owed = super::OUTPUT_WINDOW.saturating_sub(self.room.available_permits());
                self.room.add_permits(credit.min(owed));
                true
            }),
            Kind::Ping => {
                // Never waited for: when there is no room for it, output is on
                // the way, which tells the device as much.
                let _ = self.frames.try_send(Frame::new(Kind::Pong, Vec::new()));
                true
            }
            _ => false,
        }
    }
}

impl Drop for Screen {
    /// Nobody looks any more: output is dropped, so that the command can end.
    fn drop(&mut self) {
        self.room.close();
    }
}

/// Ends the command when this is dropped before it ended.
struct Running {
    control: PtyControl,
    ended: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.ended {
            let _ = self.control.signal(Signal::Kill);
        }
    }
}

impl Leader for Running {
    /// As a terminal's window that closes: an interactive shell heeds nothing
    /// else, and tells its jobs.
    const LOST: Signal = Signal::Hangup;

    fn signal_group(&mut self, signal: Signal) -> io::Result<()> {
        self.control.signal(signal)
    }

    async fn wait(&mut self) -> io::Result<Ending> {
        loop {
            if let Some(exit) = self.control.exit_status() {
                self.ended = true;
                return Ok(ending(exit));
            }
            time::sleep(POLL).await;
        }
    }

    /// What the first process leaves has as long as it to end by itself: an
    /// editor saves what was not. `supervise` ends the wait.
    async fn wait_ending_group(&mut self) -> io::Result<Ending> {
        let ending = self.wait().await?;
        while bmux_pty::behavior().process_groups && self.control.is_held() {
            time::sleep(POLL).await;
        }
        Ok(ending)
    }
}

const fn ending(exit: PtyExit) -> Ending {
    match (exit.code(), exit.signal()) {
        (Some(code), _) => Ending::Exited { code },
        (None, Some(signal)) => Ending::Signalled { signal },
        (None, None) => Ending::Unknown,
    }
}

/// Carry the terminal of `process` until it ended.
pub(super) async fn serve(
    process: PtyProcess,
    chunks: mpsc::UnboundedReceiver<Chunk>,
    shown: Shown,
    frames: &mpsc::BoundedSender<Frame>,
    stops: &mut mpsc::UnboundedReceiver<Asked>,
) -> (Ending, Option<Stopped>) {
    let control = process.control();
    let mut running = Running {
        control: control.clone(),
        ended: false,
    };
    let Shown { room, began, size } = shown;
    let events = events(process);
    let mut around = pin!(async {
        switchy_async::join!(
            feed(&control, chunks, frames),
            resize(began, size, |size| {
                if let Err(error) = control.resize(size) {
                    switchy_log::debug!(error = %error, "remote.command.not_resized");
                }
            })
        );
        std::future::pending::<()>().await;
    });
    switchy_async::select! {
        end = supervise(&mut running, pump(events, &room, frames), stops) => end,
        () = &mut around => unreachable!("it never ends"),
    }
}

/// What happens to `process`, from a thread of its own: it waits for them.
fn events(mut process: PtyProcess) -> mpsc::BoundedReceiver<PtyEvent> {
    let (send, events) = mpsc::channel(2);
    drop(rt::spawn_blocking_named("remote-terminal", move || {
        while let Some(event) = process.next_event() {
            if send.blocking_send(event).is_err() {
                return;
            }
        }
    }));
    events
}

/// Send what the command writes, as the device has room for it, until it ended.
async fn pump(
    mut events: mpsc::BoundedReceiver<PtyEvent>,
    room: &Semaphore,
    frames: &mpsc::BoundedSender<Frame>,
) {
    while let Some(PtyEvent::Output(bytes) | PtyEvent::Stdout(bytes)) = events.recv().await {
        for part in bytes.chunks(MAX_DATA) {
            let Ok(length) = u32::try_from(part.len()) else {
                return;
            };
            let Ok(taken) = room.acquire_many(length).await else {
                continue;
            };
            taken.forget();
            let _ = frames.send(Frame::new(Kind::Output, part.to_vec())).await;
        }
    }
}

/// Type what the device sends. It is credited in larger pieces: a key then costs
/// one packet each way, its own and what it shows.
async fn feed(
    control: &PtyControl,
    mut chunks: mpsc::UnboundedReceiver<Chunk>,
    frames: &mpsc::BoundedSender<Frame>,
) {
    let Ok(writer) = control.writer() else {
        return;
    };
    let mut owed = Vec::new();
    let mut bytes = 0;
    while let Some(chunk) = chunks.recv().await {
        loop {
            match writer.try_write(chunk.bytes()) {
                Ok(true) => break,
                // What runs there does not read, or not as fast.
                Ok(false) => time::sleep(POLL).await,
                Err(_) => return,
            }
        }
        bytes += chunk.bytes().len();
        owed.push(chunk);
        if bytes >= INPUT_WINDOW / 4 {
            bytes = 0;
            let credit = std::mem::take(&mut owed)
                .into_iter()
                .map(Chunk::credited)
                .sum();
            if frames.send(Frame::credit(credit)).await.is_err() {
                return;
            }
        }
    }
}

/// Only the newest size counts. When that is the one the program has, because it
/// was another only for a moment, the program is given that moment: its device asks
/// for a redraw that way, and both sizes can arrive at once after an outage.
async fn resize(
    began: PtySize,
    mut wanted: watch::Receiver<Wanted>,
    mut apply: impl FnMut(PtySize),
) {
    let mut has = began;
    // What it had before that, for as long as it may not have noticed.
    let mut had: Option<(PtySize, time::Instant)> = None;
    let mut heeded = 0;
    while wanted.changed().await.is_ok() {
        let Wanted {
            size,
            before,
            changes,
        } = *wanted.borrow_and_update();
        if changes == heeded {
            continue;
        }
        if size == has {
            apply(before);
            time::sleep(NOTICE).await;
        } else if let Some((_, since)) = had.filter(|(had, _)| *had == size) {
            time::sleep(NOTICE.saturating_sub(since.elapsed())).await;
        }
        // It may be yet another one by now.
        let now = *wanted.borrow_and_update();
        heeded = now.changes;
        apply(now.size);
        had = Some((has, time::Instant::now()));
        has = now.size;
    }
}

// Not in simulator builds: their clock cannot be paused.
#[cfg(all(test, not(feature = "simulator")))]
mod tests {
    use super::*;

    const fn size(columns: u16, rows: u16) -> Size {
        Size { columns, rows }
    }

    /// The sizes a program that had 100x30 is given, with when, for what a device
    /// sends: sizes, each after a pause.
    async fn given(sent: &[(u64, Size)]) -> Vec<(u16, u16, u64)> {
        let (frames, _answers) = mpsc::channel(1);
        let (screen, shown) = Screen::new(frames, PtySize::new(100, 30));
        let began = time::Instant::now();
        let mut given = Vec::new();
        {
            let apply = |size: PtySize| {
                let at = u64::try_from(began.elapsed().as_millis()).unwrap();
                given.push((size.cols, size.rows, at));
            };
            let sending = async {
                for (pause, size) in sent {
                    if *pause > 0 {
                        time::sleep(Duration::from_millis(*pause)).await;
                    }
                    assert!(screen.take(&Frame::resize(*size)));
                }
                time::sleep(Duration::from_secs(1)).await;
                drop(screen);
            };
            switchy_async::join!(sending, resize(shown.began, shown.size, apply));
        }
        given
    }

    /// The device asks for a redraw with another size for a moment. After an outage
    /// both arrive at once, and a program there would have heard of neither.
    #[switchy_async::test(start_paused = true)]
    async fn a_moment_of_another_size_is_one_for_the_program_too() {
        let (other, own) = (size(100, 29), size(100, 30));
        let noticed = vec![(100, 29, 0), (100, 30, 50)];
        assert_eq!(given(&[(0, other), (0, own)]).await, noticed);
        // Not quite at once.
        assert_eq!(given(&[(0, other), (1, own)]).await, noticed);
        // As they were sent.
        let sent = given(&[(0, other), (50, own)]).await;
        assert_eq!(sent, noticed);
    }

    #[switchy_async::test(start_paused = true)]
    async fn only_the_newest_size_counts() {
        let many: Vec<_> = (10..200).map(|columns| (0, size(columns, 9))).collect();
        assert_eq!(given(&many).await, [(199, 9, 0)]);
        // The one it has is no news.
        assert_eq!(given(&[(0, size(100, 30))]).await, []);
        // One that changes while the program is given its moment.
        let sizes = [(0, size(100, 29)), (0, size(100, 30)), (20, size(7, 5))];
        assert_eq!(given(&sizes).await, [(100, 29, 0), (7, 5, 50)]);
        // Any other follows at once.
        let sizes = [(0, size(90, 30)), (10, size(80, 30))];
        assert_eq!(given(&sizes).await, [(90, 30, 0), (80, 30, 10)]);
    }
}
