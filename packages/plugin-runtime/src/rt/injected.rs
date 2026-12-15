//! `switchy_async`'s executor inside a dynamic plugin, over the host table.
//!
//! A dynamic plugin's image builds `switchy_async` with its `injected`
//! backend (plug-rt enables the feature for `--cfg bmux_plugin_dylib` builds
//! only), so code that spawns, sleeps or reads the clock through
//! `switchy_async` directly (`switchy_connect`'s links, say) needs an
//! executor installed before it runs. [`HostExecutor`] is that executor over
//! the plug-rt client of the installed [`PlugRtV1`](super::abi::PlugRtV1)
//! table, and [`install`] installs it when the host installs the table:
//!
//! - a task is a host task ([`Client::spawn_owned`]): the host polls it on
//!   its runtime with real wakers and drops it through the plugin, which
//!   `switchy_async` reports to the task's `JoinHandle` as a cancellation.
//!   Aborts stay on `switchy_async`'s side (an aborted task completes at its
//!   next poll). The host never admits the task into an activation scope, as
//!   a bundled build's `switchy_async` tasks (plain Tokio tasks) are not, so
//!   teardown neither refuses nor aborts it; it still runs inside the scope
//!   it was spawned from, so plug-rt calls it makes keep that instance's host
//!   IO declarations and ports;
//! - a blocking job is a host blocking job, owned the same way;
//! - the clock is the host's (`now_ns`), mapped onto `std::time::Instant`
//!   from one reading of both clocks, so a host with a paused clock pauses
//!   the image's too, and a timer is a host timer by id.
//!
//! The adapter is compiled in every build, so tests drive it over an
//! in-process host table; only dynamic builds implement
//! `switchy_async::injected::Executor` with it and install it.
use super::guest::{
    Client,
    time::{Instant as HostInstant, Sleep},
};
use super::scope;
use super::task::JoinHandle;
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

/// What host diagnostics call `switchy_async`'s tasks of a dynamic plugin.
const TASK_NAME: &str = "switchy-task";
/// What host diagnostics call `switchy_async`'s blocking jobs of a dynamic plugin.
const JOB_NAME: &str = "switchy-blocking";

/// One reading of the host clock and `std::time::Instant` together: maps
/// instants between them.
#[derive(Debug, Clone, Copy)]
struct Origin {
    std: Instant,
    host: u64,
}

impl Origin {
    /// The `std` instant of host clock reading `host`.
    fn to_std(self, host: u64) -> Instant {
        if host >= self.host {
            let ahead = Duration::from_nanos(host - self.host);
            self.std.checked_add(ahead).unwrap_or(self.std)
        } else {
            let behind = Duration::from_nanos(self.host - host);
            self.std.checked_sub(behind).unwrap_or(self.std)
        }
    }

    /// The host clock reading of `std` instant `at`, saturating at the ends
    /// of the host clock.
    fn to_host(self, at: Instant) -> u64 {
        at.checked_duration_since(self.std).map_or_else(
            || {
                let behind = self.std.duration_since(at).as_nanos();
                self.host
                    .saturating_sub(u64::try_from(behind).unwrap_or(u64::MAX))
            },
            |ahead| {
                self.host
                    .saturating_add(u64::try_from(ahead.as_nanos()).unwrap_or(u64::MAX))
            },
        )
    }
}

/// `switchy_async`'s executor over a plug-rt host table (see the module docs).
#[derive(Clone, Copy)]
pub struct HostExecutor {
    client: &'static Client,
    origin: Origin,
}

impl std::fmt::Debug for HostExecutor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostExecutor")
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl HostExecutor {
    /// An executor over `client`'s table, its clock mapping taken now.
    #[must_use]
    pub fn new(client: &'static Client) -> Self {
        let std = Instant::now();
        let host = client.now().nanos();
        Self {
            client,
            origin: Origin { std, host },
        }
    }

    /// Runs `future` as a host task, inside the scope entered on the calling
    /// thread but not admitted into it (what `Executor::spawn` does with a
    /// task). The handle reports a host drop as a cancellation; dropping it
    /// detaches the task.
    pub fn spawn_future<F>(&self, future: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.client
            .spawn_owned(scope::current_remote(), TASK_NAME, future)
    }

    /// Runs `job` as a host blocking job, owned like [`Self::spawn_future`]'s
    /// tasks (what `Executor::spawn_blocking` does with a job).
    pub fn spawn_job<W>(&self, job: W) -> JoinHandle<()>
    where
        W: FnOnce() + Send + 'static,
    {
        self.client
            .spawn_blocking_for_operation(scope::current_remote(), JOB_NAME, job)
    }

    /// The host clock, as a `std::time::Instant`.
    #[must_use]
    pub fn now(&self) -> Instant {
        self.origin.to_std(self.client.now().nanos())
    }

    /// A host timer firing at `deadline` on the host clock.
    #[must_use]
    pub fn timer(&self, deadline: Instant) -> HostTimer {
        HostTimer {
            sleep: self
                .client
                .sleep_until(HostInstant::from_nanos(self.origin.to_host(deadline))),
            origin: self.origin,
        }
    }
}

/// One host timer of a [`HostExecutor`]. Dropping it releases the host timer.
#[derive(Debug)]
pub struct HostTimer {
    sleep: Sleep,
    origin: Origin,
}

impl HostTimer {
    /// `Poll::Ready(())` once the deadline has passed; otherwise registers
    /// `cx`'s waker with the host timer.
    pub fn poll_elapsed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        Pin::new(&mut self.sleep).poll(cx)
    }

    /// Moves the deadline to `deadline`.
    pub fn reset(&mut self, deadline: Instant) {
        let deadline = HostInstant::from_nanos(self.origin.to_host(deadline));
        Pin::new(&mut self.sleep).reset(deadline);
    }

    /// The deadline, on the host clock mapped to `std::time::Instant`.
    #[must_use]
    pub fn deadline(&self) -> Instant {
        self.origin.to_std(self.sleep.deadline().nanos())
    }
}

#[cfg(bmux_plugin_dylib)]
mod dynamic {
    use super::{HostExecutor, HostTimer};
    use crate::rt::abi::{RT_INCOMPATIBLE, RT_RUNTIME_MISMATCH, RtStatus};
    use crate::rt::guest::Client;
    use std::{
        sync::OnceLock,
        task::{Context, Poll},
        time::Instant,
    };
    use switchy_async::injected::{self, BlockingJob, Executor, InstallError, Task, Timer};

    impl Executor for HostExecutor {
        fn spawn(&self, task: Task) {
            drop(self.spawn_future(task));
        }

        fn spawn_blocking(&self, job: BlockingJob) {
            drop(self.spawn_job(move || job.run()));
        }

        fn now(&self) -> Instant {
            Self::now(self)
        }

        fn timer(&self, deadline: Instant) -> Box<dyn Timer> {
            Box::new(Self::timer(self, deadline))
        }
    }

    impl Timer for HostTimer {
        fn poll_elapsed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
            Self::poll_elapsed(self, cx)
        }

        fn reset(&mut self, deadline: Instant) {
            Self::reset(self, deadline);
        }
    }

    static EXECUTOR: OnceLock<HostExecutor> = OnceLock::new();

    /// Installs `client`'s executor as this image's `switchy_async` executor.
    ///
    /// Installing it again (the host installing the same table twice) is
    /// accepted. Another executor installed first, or an image that does not
    /// run `switchy_async` on its injected backend (unless it runs its own
    /// Tokio: the `dylib-tokio` feature, or a Windows image), refuses the table: the image's
    /// `switchy_async` tasks would go to a runtime it does not have.
    pub(crate) fn install(client: &'static Client) -> Result<(), RtStatus> {
        let executor: &'static HostExecutor = EXECUTOR.get_or_init(|| HostExecutor::new(client));
        match injected::install(executor) {
            Ok(()) => Ok(()),
            Err(InstallError::AlreadyInstalled)
                if injected::installed().is_some_and(|installed| {
                    std::ptr::addr_eq(std::ptr::from_ref(installed), std::ptr::from_ref(executor))
                }) =>
            {
                Ok(())
            }
            Err(error @ InstallError::AlreadyInstalled) => {
                switchy_log::error!(
                    %error,
                    "another switchy_async executor was installed into this dynamic plugin before plug-rt's"
                );
                Err(RT_INCOMPATIBLE)
            }
            // The image runs `switchy_async` on Tokio by design (the
            // `dylib-tokio` feature, or any Windows image: see build.rs):
            // only plug-rt's own API is the host's.
            Err(InstallError::NotSelected) if cfg!(bmux_plugin_own_tokio) => {
                switchy_log::debug!(
                    "this dynamic plugin runs switchy_async on its own Tokio backend (dylib-tokio or Windows); plug-rt's executor is not installed"
                );
                Ok(())
            }
            Err(error @ InstallError::NotSelected) => {
                switchy_log::error!(
                    %error,
                    "this dynamic plugin was built with switchy_async's `tokio` or `simulator` feature enabled, which overrides plug-rt's injected executor; find what enables it with `cargo tree -e features -i switchy_async` under `--cfg bmux_plugin_dylib` (or, for an image that runs on Tokio by design, enable bmux_plugin_sdk's `dylib-tokio` feature)"
                );
                Err(RT_RUNTIME_MISMATCH)
            }
        }
    }
}

#[cfg(bmux_plugin_dylib)]
pub(crate) use dynamic::install;
