//! What the machine says of itself: how busy its processors are, its memory, and its processes.
//!
//! In a simulation these are of the run: its processes, with figures that follow from which one
//! it is and from the run's time.

#[cfg(not(feature = "simulator"))]
#[path = "machine/native.rs"]
mod backend;
#[cfg(feature = "simulator")]
#[path = "machine/simulated.rs"]
mod backend;
#[cfg(not(feature = "simulator"))]
#[path = "machine/process_scope.rs"]
mod process_scope;

pub use backend::{Machine, processors};

/// One process, as the last refresh read it.
pub struct ProcessFigures {
    pub pid: u32,
    pub parent: Option<u32>,
    /// Of one processor, in percent: more than 100 with several threads.
    pub cpu_usage: f32,
    /// What it holds in memory, in bytes.
    pub memory: u64,
}
