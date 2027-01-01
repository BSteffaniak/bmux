//! The processes of the simulation run. How much each uses is made up: it follows from which
//! process it is and from the run's time, so a sample never draws from the run's randomness.

use std::collections::BTreeSet;
use std::time::UNIX_EPOCH;

use switchy_pty::simulator::{ProcessState, snapshot};

use super::ProcessFigures;

const PROCESSORS: u16 = 8;
const MIB: u64 = 1024 * 1024;
const TOTAL_MEMORY: u64 = 16 * 1024 * MIB;
/// What of the memory no process of the run holds.
const SYSTEM_MEMORY: u64 = 2 * 1024 * MIB;

pub fn processors() -> usize {
    usize::from(PROCESSORS)
}

/// The run's processes as the last refresh found them.
#[derive(Default)]
pub struct Machine {
    processes: Vec<(u32, Option<u32>, Use)>,
}

/// What one process uses.
#[derive(Clone, Copy)]
struct Use {
    /// Of one processor, in percent.
    cpu: u16,
    memory: u64,
}

impl Use {
    /// What the run's process number `serial` uses in this `second`.
    #[allow(clippy::cast_possible_truncation)] // At most 100.
    const fn of(serial: u64, second: u64) -> Self {
        let mixed = (serial << 32 ^ second).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mixed = mixed ^ (mixed >> 29);
        // Most do little; one in eight keeps a processor busy.
        let most = if mixed.trailing_zeros() >= 3 { 101 } else { 4 };
        Self {
            cpu: ((mixed >> 8) % most) as u16,
            memory: (1 + (mixed >> 20) % 64) * MIB,
        }
    }
}

impl Machine {
    // As the native one, which can fail.
    #[allow(clippy::unnecessary_wraps)]
    pub fn new() -> Result<Self, String> {
        Ok(Self::default())
    }

    /// Read the run's processes; the figures of all are current.
    pub fn refresh(&mut self, _roots: Option<&BTreeSet<u32>>) -> Option<BTreeSet<u32>> {
        let second = switchy_time::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.processes = snapshot()
            .processes
            .into_iter()
            .filter(|process| process.state == ProcessState::Running)
            .map(|process| {
                let used = Use::of(process.serial, second);
                (process.pid, process.parent, used)
            })
            .collect();
        None
    }

    pub fn cpu_usage(&self) -> f32 {
        let all: f32 = self.uses().map(|used| f32::from(used.cpu)).sum();
        (all / f32::from(PROCESSORS)).min(100.0)
    }

    pub fn used_memory(&self) -> u64 {
        let all = self.uses().map(|used| used.memory).sum::<u64>();
        (SYSTEM_MEMORY + all).min(TOTAL_MEMORY)
    }

    // As the native one, which asks its system.
    #[allow(clippy::unused_self)]
    pub const fn total_memory(&self) -> u64 {
        TOTAL_MEMORY
    }

    fn uses(&self) -> impl Iterator<Item = Use> {
        self.processes.iter().map(|(_, _, used)| *used)
    }

    pub fn processes(&self) -> impl Iterator<Item = ProcessFigures> {
        self.processes
            .iter()
            .map(|(pid, parent, used)| ProcessFigures {
                pid: *pid,
                parent: *parent,
                cpu_usage: f32::from(used.cpu),
                memory: used.memory,
            })
    }
}
