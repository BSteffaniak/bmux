//! A program on one of the run's machines: an executor of its own, every task of which runs as
//! that machine, so what they bind and dial is the machine's, and in a process of its own.

use std::{future::Future, time::Duration};

use bmux_plugin_runtime::{
    background::BackgroundTasks, rt::io::HostIo, run_shared::SimulatedProcess,
};
use switchy_async::runtime::Runtime;
use switchy_fs::simulator::{Filesystem, current_filesystem, with_filesystem};
use switchy_thread::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
};

/// How long a program may take over anything it always finishes.
pub const SETTLE: Duration = Duration::from_mins(2);

/// What became of work given to a program.
#[derive(Debug)]
pub enum Unfinished {
    /// The program ended first.
    Ended,
    /// The work panicked.
    Panicked(String),
}

impl std::fmt::Display for Unfinished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ended => f.write_str("the program ended"),
            Self::Panicked(what) => write!(f, "panicked: {what}"),
        }
    }
}

/// Work that stops when this is dropped.
struct Interrupted<T>(switchy_async::task::JoinHandle<T>);

impl<T> Drop for Interrupted<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A running program. Clones are the same program.
#[derive(Clone)]
pub struct Program {
    node: Arc<str>,
    disk: Arc<Filesystem>,
    process: SimulatedProcess,
    runtime: Runtime,
    /// How many tasks its processor polls in a millisecond.
    speed: usize,
    ended: Arc<AtomicBool>,
}

/// Tasks polled in a millisecond, on machines from overloaded to fast.
const SPEEDS: [usize; 3] = [20, 200, 1_000];

/// The run's programs, and whether something drives them.
#[derive(Default)]
struct Programs {
    running: Vec<Program>,
    driven: bool,
}

fn draw(bound: usize) -> usize {
    let drawn = switchy_simulation::stream("programs")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(bound as u64);
    usize::try_from(drawn).unwrap_or(0)
}

/// Drive every program while any runs: each works for a millisecond, in an order of the
/// seed's. One task does it for all, so they work at once, not one after another.
async fn drive(programs: Arc<Mutex<Programs>>) {
    loop {
        let mut turn = {
            let mut programs = programs.lock().unwrap_or_else(PoisonError::into_inner);
            programs
                .running
                .retain(|program| !program.has_ended() && !program.runtime.is_shut_down());
            if programs.running.is_empty() {
                programs.driven = false;
                return;
            }
            programs.running.clone()
        };
        while !turn.is_empty() {
            let program = turn.swap_remove(draw(turn.len()));
            program.enter(|| program.runtime.run_ready(program.speed));
        }
        switchy_async::task::yield_now().await;
    }
}

impl Program {
    /// Start one on machine `node`, whose disk is the one in use here.
    #[must_use]
    pub fn on(node: &str) -> Self {
        Self::on_disk(node, current_filesystem())
    }

    /// Start one on machine `node`, which has a `disk` of its own.
    #[must_use]
    pub fn on_disk(node: &str, disk: Arc<Filesystem>) -> Self {
        let program = Self {
            node: node.into(),
            disk,
            process: SimulatedProcess::default(),
            runtime: Runtime::new(),
            speed: SPEEDS[draw(SPEEDS.len())],
            ended: Arc::new(AtomicBool::new(false)),
        };
        let programs = switchy_simulation::state::<Mutex<Programs>>();
        let driven = {
            let mut programs = programs.lock().unwrap_or_else(PoisonError::into_inner);
            programs.running.push(program.clone());
            std::mem::replace(&mut programs.driven, true)
        };
        if !driven {
            // On the run's executor, not a program's: it is their processors.
            drop(switchy_async::task::spawn(drive(programs)));
        }
        program
    }

    /// Do `work` as this program: on its machine, with its disk and its process's state.
    pub fn enter<R>(&self, work: impl FnOnce() -> R) -> R {
        self.process
            .enter(|| with_filesystem(&self.disk, || switchy_network::with_node(&*self.node, work)))
    }

    /// Whether it was ended.
    #[must_use]
    pub fn has_ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    /// Run `work` in it, granted the network as a program of bmux's own is. It stops when the
    /// caller waits no more, as a command does whose owner interrupts it.
    ///
    /// # Errors
    ///
    /// * If the program ends first, or `work` panics
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Result<T, Unfinished> {
        if self.has_ended() {
            return Err(Unfinished::Ended);
        }
        let granted = BackgroundTasks::new().with_host_io(
            [HostIo::Quic, HostIo::TcpConnect, HostIo::Udp]
                .iter()
                .collect(),
        );
        let mut working = Interrupted(
            self.runtime
                .handle()
                .spawn(async move { granted.scoped(work).await }),
        );
        (&mut working.0).await.map_err(|error| {
            if self.has_ended() {
                Unfinished::Ended
            } else {
                Unfinished::Panicked(error.to_string())
            }
        })
    }

    /// End it where it is: its tasks stop and what they held closes.
    pub fn end(&self) {
        self.ended.store(true, Ordering::SeqCst);
        self.enter(|| self.runtime.shutdown_now());
    }
}
