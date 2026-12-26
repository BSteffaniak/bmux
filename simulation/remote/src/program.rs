//! A program on one of the run's machines: an executor of its own, every task of which runs as
//! that machine, so what they bind and dial is the machine's.

use std::{future::Future, time::Duration};

use bmux_plugin_runtime::{background::BackgroundTasks, rt::io::HostIo};
use switchy_async::runtime::Runtime;
use switchy_thread::sync::{
    Arc,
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

/// A running program. Clones are the same program.
#[derive(Clone)]
pub struct Program {
    runtime: Runtime,
    ended: Arc<AtomicBool>,
}

impl Program {
    /// Start one on machine `node`.
    #[must_use]
    pub fn on(node: &str) -> Self {
        let program = Self {
            runtime: Runtime::new(),
            ended: Arc::new(AtomicBool::new(false)),
        };
        let pumped = program.clone();
        // On the run's executor, not the program's: it is the program's processor.
        drop(switchy_async::task::spawn(switchy_network::in_node(
            node,
            async move {
                while !pumped.has_ended() && !pumped.runtime.is_shut_down() {
                    pumped.runtime.tick();
                    switchy_async::task::yield_now().await;
                }
            },
        )));
        program
    }

    /// Whether it was ended.
    #[must_use]
    pub fn has_ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    /// Run `work` in it, granted the network as a program of bmux's own is.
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
        let working = self
            .runtime
            .handle()
            .spawn(async move { granted.scoped(work).await });
        working.await.map_err(|error| {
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
        self.runtime.shutdown_now();
    }
}
