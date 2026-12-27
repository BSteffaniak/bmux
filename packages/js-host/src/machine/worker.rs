//! The thread that works for all connections. It starts when a script first needs it; a few more
//! only look up names, which the system does no other way.

use std::cell::RefCell;
use std::future::Future;
use std::io;

use switchy_async::net_runtime::runtime::{Handle, Runtime};
use switchy_async::net_runtime::task::JoinHandle;
use switchy_async::{Builder, net_runtime};

/// Threads for what blocks: looking up names, and on Windows also connecting.
const BLOCKING: u16 = if cfg!(windows) { 256 } else { 4 };

pub struct Worker {
    /// Gone at the end, without waiting for its threads.
    runtime: RefCell<Option<Runtime>>,
    handle: Handle,
}

impl Worker {
    pub fn new() -> io::Result<Self> {
        let mut builder = Builder::new_multi_thread();
        builder
            .worker_threads(1)
            .max_blocking_threads(BLOCKING)
            .thread_name("bmux-js-network");
        // (`builder.build()` makes one of the selected backend, which in a plugin is that of its host.)
        let runtime = net_runtime::build(&builder).map_err(io::Error::other)?;
        Ok(Self {
            handle: runtime.handle(),
            runtime: RefCell::new(Some(runtime)),
        })
    }

    pub fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) -> JoinHandle<()> {
        self.handle.spawn(work)
    }

    /// Calls `make`, which makes a socket for this thread.
    pub fn within<T>(&self, make: impl FnOnce() -> T) -> T {
        let _entered = self.handle.enter();
        make()
    }
}

impl Worker {
    /// Ends its thread, and drops what it works on.
    pub fn end(&self) {
        let runtime = self.runtime.take();
        if let Some(runtime) = runtime {
            runtime.shutdown_background();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.end();
    }
}
