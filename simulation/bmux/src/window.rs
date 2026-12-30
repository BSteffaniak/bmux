//! A terminal window: the program in it, and what its screen shows.

use std::{
    collections::BTreeSet,
    io::{self, Read as _, Write as _},
    time::Duration,
};

use bmux_terminal_grid::{
    Color, GridLimits, PhysicalRow, ProtocolState, SequenceHeader, SequenceObserver, TerminalGrid,
    TerminalGridStream, TerminalProtocolTracker, visible_text_lines,
};
use bmux_terminal_protocol::{ProtocolProfile, TerminalProtocolEngine};
use switchy_pty::{ChildExit, PtyChild, PtyInput, PtyMaster, PtyPair, PtySize, SpawnCommand};
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// How often someone looks at the screen while they wait for something on it.
const GLANCE: Duration = Duration::from_millis(20);

/// A window someone runs a program in.
pub struct Window {
    master: PtyMaster,
    keyboard: PtyInput,
    child: PtyChild,
    screen: Arc<Mutex<Screen>>,
}

/// What a window shows.
struct Screen {
    stream: TerminalGridStream,
    modes: TerminalProtocolTracker,
    answers: Answers,
    /// Whether the window was closed.
    closed: bool,
    /// Whether everything its program drew is on it: the program ended.
    complete: bool,
}

/// Answers a program's questions as a terminal does.
struct Answers {
    engine: TerminalProtocolEngine,
    replies: Vec<u8>,
    /// What its program copied through it last, as it was sent (OSC 52).
    copied: Option<Vec<u8>>,
}

impl Window {
    /// Open one of `size` with `command` in it.
    pub fn open(command: &SpawnCommand, size: PtySize) -> io::Result<Self> {
        let PtyPair { master, slave } = PtyPair::open(size)?;
        let child = slave.spawn(command)?;
        drop(slave);
        let limits = GridLimits {
            scrollback_rows: 1000,
        };
        let screen = Arc::new(Mutex::new(Screen {
            stream: TerminalGridStream::new(size.cols, size.rows, limits)
                .map_err(|error| io::Error::other(format!("{error:?}")))?,
            modes: TerminalProtocolTracker::new(),
            answers: Answers {
                engine: TerminalProtocolEngine::new(ProtocolProfile::Xterm),
                replies: Vec::new(),
                copied: None,
            },
            closed: false,
            complete: false,
        }));
        let mut reader = master.try_clone_reader()?;
        let mut replies = master.clone_writer()?;
        let shown = Arc::clone(&screen);
        switchy_thread::thread::Builder::new()
            .name("window".to_owned())
            .spawn(move || {
                let mut buffer = [0; 4096];
                loop {
                    // The terminal hangs up once nothing has it open any more, this included.
                    if lock(&shown).closed {
                        return;
                    }
                    if matches!(reader.wait_readable(GLANCE), Ok(false)) {
                        continue;
                    }
                    // The end is an error on some systems.
                    let Ok(read @ 1..) = reader.read(&mut buffer) else {
                        lock(&shown).complete = true;
                        return;
                    };
                    let answers = lock(&shown).show(&buffer[..read]);
                    // Not read any more once the program ended; what it drew before still is.
                    let _ = replies.write_all(&answers);
                }
            })?;
        Ok(Self {
            // Not `take_writer`, which types an end of file as it is dropped.
            keyboard: master.clone_writer()?,
            master,
            child,
            screen,
        })
    }

    /// Type `keys`, as a terminal sends them.
    pub fn press(&mut self, keys: &str) -> io::Result<()> {
        self.keyboard.write_all(keys.as_bytes())
    }

    /// Make the window another size.
    pub fn resize(&self, size: PtySize) -> io::Result<()> {
        let resized = lock(&self.screen).stream.resize(size.cols, size.rows);
        resized.map_err(|error| io::Error::other(format!("{error:?}")))?;
        self.master.resize(size)
    }

    /// How many columns it has.
    pub fn width(&self) -> usize {
        lock(&self.screen).stream.grid().width()
    }

    /// How many rows it has.
    pub fn height(&self) -> usize {
        lock(&self.screen).stream.grid().height()
    }

    /// The backgrounds of what it shows, in red, green and blue.
    pub fn backgrounds(&self) -> BTreeSet<(u8, u8, u8)> {
        let screen = lock(&self.screen);
        let grid = screen.stream.grid();
        let styles = grid.palette().styles();
        let rows = grid.display_rows(0, grid.height());
        let backgrounds = rows
            .iter()
            .flat_map(PhysicalRow::cells)
            .filter_map(|cell| match styles.get(cell.style().0 as usize)?.bg? {
                Color::Rgb { r, g, b } => Some((r, g, b)),
                Color::Indexed(_) => None,
            })
            .collect();
        drop(screen);
        backgrounds
    }

    /// The lines it shows.
    pub fn lines(&self) -> Vec<String> {
        let screen = lock(&self.screen);
        let grid = screen.stream.grid();
        let lines = visible_text_lines(grid, 0, grid.height());
        drop(screen);
        lines
            .iter()
            .map(|line| line.trim_end().to_owned())
            .collect()
    }

    /// Look at the screen until `text` is on it. False if that takes longer than `patience`, or
    /// the program ends first.
    pub async fn shows(&mut self, text: &str, patience: Duration) -> bool {
        let deadline = switchy_time::Instant::now() + patience;
        loop {
            if self.lines().iter().any(|line| line.contains(text)) {
                return true;
            }
            if deadline.remaining().is_zero() || !matches!(self.child.try_wait(), Ok(None)) {
                return false;
            }
            switchy_async::time::sleep(GLANCE).await;
        }
    }

    /// How its program ends, once all it drew is shown, or `None` if that takes longer than
    /// `patience`.
    pub async fn ends(&mut self, patience: Duration) -> io::Result<Option<ChildExit>> {
        let deadline = switchy_time::Instant::now() + patience;
        loop {
            // Only then: how it ended is told once.
            let shown = lock(&self.screen).complete;
            let ended = if shown { self.child.try_wait()? } else { None };
            if ended.is_some() || deadline.remaining().is_zero() {
                return Ok(ended);
            }
            switchy_async::time::sleep(GLANCE).await;
        }
    }

    /// Whether `text` is what its program copied through the window last.
    pub fn copied(&self, text: &str) -> bool {
        let sent = bmux_tui::clipboard::osc52_copy(text);
        let copied = lock(&self.screen).answers.copied.clone();
        copied.is_some_and(|copied| {
            sent.is_some_and(|sent| sent == [b"\x1b]52;c;", copied.as_slice(), b"\x07"].concat())
        })
    }

    /// What a program that is done has left changed about the terminal.
    pub fn left_changed(&self) -> Option<String> {
        let screen = lock(&self.screen);
        let modes = screen.modes.protocol_state();
        if screen.modes.alternate_screen() {
            Some("the alternate screen".to_owned())
        } else if modes != ProtocolState::default() {
            Some(format!("{modes:?}"))
        } else {
            None
        }
    }

    /// Close the window: its program is told that the terminal hung up. How that ends is for
    /// [`Self::ends`]'s caller to wait for, on what this returns.
    pub fn close(self) -> PtyChild {
        lock(&self.screen).closed = true;
        self.child
    }
}

impl Screen {
    /// Show `bytes`, and return the terminal's answers to what they ask.
    fn show(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.stream.process_observed(bytes, &mut self.answers);
        self.modes.process(bytes);
        std::mem::take(&mut self.answers.replies)
    }
}

impl SequenceObserver for Answers {
    fn csi(&mut self, grid: &TerminalGrid, sequence: &SequenceHeader<'_>) {
        if let Some(values) = sequence.values() {
            self.engine.answer_csi(
                &values,
                sequence.intermediates(),
                sequence.action(),
                grid,
                &mut self.replies,
            );
        }
    }

    fn osc(&mut self, _grid: &TerminalGrid, params: &[&[u8]], _bell_terminated: bool) {
        if let [b"52", _, text] = params {
            self.copied = Some(text.to_vec());
        }
        self.engine.answer_osc(params, &mut self.replies);
    }

    fn wants_dcs(&mut self, introducer: &SequenceHeader<'_>) -> bool {
        introducer.values().is_some_and(|values| {
            TerminalProtocolEngine::wants_dcs(
                &values,
                introducer.intermediates(),
                introducer.action(),
            )
        })
    }

    fn dcs(&mut self, grid: &TerminalGrid, intermediates: &[u8], _action: char, data: &[u8]) {
        self.engine
            .answer_dcs(intermediates, data, grid, &mut self.replies);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
