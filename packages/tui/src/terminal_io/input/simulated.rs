//! The terminal of a simulated process.

use std::io;
use std::time::Duration;

use switchy_process::IsTerminal as _;
use switchy_process::simulator::host::{Terminal, TerminalInput, TerminalWaker};

use super::Waited;
use crate::geometry::Size;

/// Wakes a [`RawInput::wait`](super::RawInput::wait) blocked on another thread, which then
/// returns `Ok(None)` so its owner can check whether to stop.
#[derive(Debug, Clone)]
pub struct InputWaker(TerminalWaker);

impl InputWaker {
    /// Interrupt the reader's current or next wait.
    pub fn wake(&self) {
        self.0.wake();
    }
}

pub(super) struct Tty(Terminal);

impl Tty {
    pub(super) fn open_stdout() -> io::Result<Self> {
        if !switchy_process::stdout().is_terminal() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "stdout is not tty",
            ));
        }
        Terminal::open().map(Self)
    }

    pub(super) fn waker(&self) -> InputWaker {
        InputWaker(self.0.waker())
    }

    /// Wait for input, which goes to `buffer`, or a wake: at most `timeout`.
    pub(super) fn wait(
        &mut self,
        buffer: &mut [u8],
        timeout: Option<Duration>,
    ) -> io::Result<Waited> {
        match self.0.wait(buffer, timeout) {
            TerminalInput::Read(0) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "terminal closed",
            )),
            TerminalInput::Read(count) => Ok(Waited::Read(count)),
            TerminalInput::Resized | TerminalInput::Woken => Ok(Waited::Woken),
            TerminalInput::TimedOut => Ok(Waited::Elapsed),
        }
    }

    /// Read what the terminal has; `None` when nothing is there.
    pub(super) fn read(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        Ok(match self.wait(buffer, Some(Duration::ZERO))? {
            Waited::Read(count) => Some(count),
            Waited::Woken | Waited::Elapsed => None,
        })
    }

    pub(super) fn size(&self) -> io::Result<Size> {
        let size = self.0.size()?;
        Ok(Size::new(size.cols, size.rows))
    }

    /// Drop what was typed and not read yet.
    pub(super) fn discard_input(&self) -> io::Result<()> {
        self.0.discard_input()
    }
}
