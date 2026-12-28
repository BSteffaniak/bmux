//! Watching a process of the simulation run, by more than its id.

use bmux_error::Result;
use switchy_pty::simulator::{ProcessState, serial_of, snapshot};

/// A process that runs, or none if none had the id.
pub struct ProcessObservation(Option<u64>);

impl ProcessObservation {
    #[expect(clippy::unnecessary_wraps, reason = "as the operating systems' own")]
    pub fn open(pid: u32) -> Result<Self> {
        Ok(Self(serial_of(pid)))
    }

    #[expect(clippy::unnecessary_wraps, reason = "as the operating systems' own")]
    pub fn exited(&self) -> Result<bool> {
        Ok(self.0.is_none_or(|serial| {
            !snapshot()
                .processes
                .iter()
                .any(|process| process.serial == serial && process.state == ProcessState::Running)
        }))
    }
}
