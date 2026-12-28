//! Input of a simulated process's terminal.

use std::io;
use std::time::Duration;

use switchy_process::simulator::host::{Terminal, TerminalInput};
use switchy_time::Instant;

use super::Event;
use super::reader::{InternalEvent, Source, Waker};
use super::unix_parse::Parser;
use crate::sys::simulated::raw_mode_enabled;

const READ_BUFFER_SIZE: usize = 1024;

/// Reads the process's terminal, its resizes, and wakeups.
pub struct SimulatedSource {
    terminal: Terminal,
    parser: Parser,
}

impl SimulatedSource {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            terminal: Terminal::open()?,
            parser: Parser::default(),
        })
    }
}

impl Source for SimulatedSource {
    fn try_read(&mut self, timeout: Option<Duration>) -> io::Result<Option<InternalEvent>> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        loop {
            if let Some(event) = self.parser.next() {
                return Ok(Some(event));
            }
            let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            let mut buffer = [0; READ_BUFFER_SIZE];
            match self.terminal.wait(&mut buffer, left) {
                TerminalInput::Read(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "terminal input closed",
                    ));
                }
                TerminalInput::Read(count) => self.parser.advance(
                    &buffer[..count],
                    count == READ_BUFFER_SIZE,
                    raw_mode_enabled(),
                ),
                TerminalInput::Resized => {
                    let size = self.terminal.size()?;
                    let resize = Event::Resize(size.cols, size.rows);
                    return Ok(Some(InternalEvent::Event(resize)));
                }
                TerminalInput::Woken => {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "terminal input wait was woken",
                    ));
                }
                TerminalInput::TimedOut => return Ok(None),
            }
        }
    }

    fn waker(&self) -> Waker {
        let waker = self.terminal.waker();
        Waker::new(move || waker.wake())
    }
}
