//! The figures the operating system keeps, read with `sysinfo`.

use std::collections::BTreeSet;

use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

use super::{ProcessFigures, process_scope::ProcessScope};

/// How many processors there are.
pub fn processors() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

/// The system handle and which processes a refresh reads.
pub struct Machine {
    system: System,
    processes: ProcessScope,
}

impl Machine {
    pub fn new() -> Result<Self, String> {
        let system = System::new_with_specifics(RefreshKind::nothing())
            .map_err(|error| format!("failed initializing system metrics: {error}"))?;
        Ok(Self {
            system,
            processes: ProcessScope::default(),
        })
    }

    /// Refresh exactly what a snapshot reads: global CPU usage, RAM, and—only
    /// when there are `roots`—the CPU and memory of the processes in their
    /// trees (parent links come with every process refresh; see
    /// [`super::process_scope`]). Command lines, environments, executables, disk and
    /// GPU usage are never read. Returns the processes whose figures are
    /// current, or `None` when every process's are.
    pub fn refresh(&mut self, roots: Option<&BTreeSet<u32>>) -> Option<BTreeSet<u32>> {
        self.system
            .refresh_cpu_specifics(CpuRefreshKind::nothing().with_usage());
        self.system
            .refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
        roots.and_then(|roots| self.processes.refresh(&mut self.system, roots))
    }

    /// How busy all processors together are, in percent.
    pub fn cpu_usage(&self) -> f32 {
        self.system.global_cpu_usage()
    }

    pub fn used_memory(&self) -> u64 {
        self.system.used_memory()
    }

    pub fn total_memory(&self) -> u64 {
        self.system.total_memory()
    }

    pub fn processes(&self) -> impl Iterator<Item = ProcessFigures> {
        self.system
            .processes()
            .iter()
            .map(|(pid, process)| ProcessFigures {
                pid: pid.as_u32(),
                parent: process.parent().map(sysinfo::Pid::as_u32),
                cpu_usage: process.cpu_usage(),
                memory: process.memory(),
            })
    }
}
