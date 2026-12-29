//! plug-rt: the author async facade, served by the host's single runtime.
//!
//! Plugin code spawns and sleeps through this module and never builds a
//! runtime. Author source is identical in both packaging modes:
//!
//! - **Bundled** (the default build): thin wrappers over the host runtime.
//!   Tasks spawned while the host polls plugin code join the activation's
//!   [`BackgroundTasks`](crate::background::BackgroundTasks) scope, and
//!   timers run on that scope's clock ([`clock`]).
//! - **Dynamic** (`--cfg bmux_plugin_dylib`, set by the plugin packager in its
//!   own target directory and never a Cargo feature, so a workspace build can
//!   never unify it into the host): every call goes through the host function
//!   table ([`abi::PlugRtV1`]) the host installed into the library. Plugin
//!   futures cross as `{data, poll, drop}`, timers are host timers by id, and
//!   real wakers flow both ways ([`abi::RtCx`]).
//!
//! `switchy_async::sync`, `select!`, `join!` and other runtime-agnostic primitives are
//! used directly in both modes. Sockets ([`net`]), child processes
//! ([`process`]) and signal listeners ([`signal`]) are host IO: the same API
//! in both modes, driven by the host with real wakers, and refused unless the
//! plugin declared the kind it uses ([`io::HostIo`]). Building a runtime, `block_in_place` and nested
//! `block_on` are forbidden in plugin code.

pub mod abi;
pub mod clock;
pub mod events;
pub mod guest;
// Always compiled: host crates can appear in a dynamic plugin's dependency
// graph, and the host side never depends on the packaging mode.
pub mod host;
mod host_io;
pub mod injected;
pub use host_io::HostDuplex;
mod inherited_signals;
pub mod io;
pub mod linked;
pub mod log;
pub mod net;
pub mod process;
#[cfg(feature = "quic")]
pub mod quic;
#[cfg(bmux_quic_local)]
mod quic_local;
#[cfg(all(bmux_quic_local, not(feature = "simulator")))]
pub(crate) mod quic_native;
#[cfg(all(bmux_quic_local, feature = "simulator"))]
pub(crate) mod quic_simulated;
pub(crate) mod quic_wire;
mod remote_io;
pub(crate) mod scope;
pub mod services;
pub mod signal;
mod task;
pub mod time;
mod waker;

#[cfg(any(bmux_plugin_dylib, test))]
pub use scope::{EnteredWithScopes, enter_with_scopes};
pub use scope::{ScopeGuard, current_instance, enter_instance};
#[cfg(bmux_plugin_dylib)]
pub(crate) use task::spawn_owned_named;
pub use task::{
    AbortHandle, JoinError, JoinHandle, spawn, spawn_blocking, spawn_blocking_for_operation,
    spawn_blocking_named, spawn_named, yield_now,
};

/// Whether the host runtime is reachable from the calling thread: inside a
/// runtime context (bundled) or with an installed host table (dynamic). When
/// it is not, [`spawn`] returns a handle that fails with an unavailable error.
#[must_use]
pub fn runtime_available() -> bool {
    #[cfg(bmux_plugin_dylib)]
    {
        guest::installed().is_some()
    }
    #[cfg(not(bmux_plugin_dylib))]
    {
        switchy_async::runtime::Handle::try_current().is_ok()
    }
}

/// The host runtime, captured on a thread that reaches it, so a thread that
/// does not (a plugin's own worker thread) can enter it and use plug-rt there.
///
/// Bundled, it holds the host runtime's handle; dynamic, the installed host
/// table already serves every thread and entering does nothing.
#[derive(Clone)]
pub struct RuntimeContext {
    #[cfg(not(bmux_plugin_dylib))]
    handle: switchy_async::runtime::Handle,
}

impl std::fmt::Debug for RuntimeContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeContext")
            .finish_non_exhaustive()
    }
}

impl RuntimeContext {
    /// The runtime reachable from the calling thread, if any.
    #[must_use]
    pub fn capture() -> Option<Self> {
        #[cfg(bmux_plugin_dylib)]
        {
            guest::installed().map(|_| Self {})
        }
        #[cfg(not(bmux_plugin_dylib))]
        {
            switchy_async::runtime::Handle::try_current()
                .ok()
                .map(|handle| Self { handle })
        }
    }

    /// The runtime behind a bundled runtime handle (hosts and tests that own one).
    #[cfg(not(bmux_plugin_dylib))]
    #[must_use]
    pub const fn from_handle(handle: switchy_async::runtime::Handle) -> Self {
        Self { handle }
    }

    /// Make plug-rt on this thread reach the captured runtime while the
    /// returned guard lives.
    #[must_use = "the runtime is entered only while the guard lives"]
    pub fn enter(&self) -> impl Sized + '_ {
        #[cfg(not(bmux_plugin_dylib))]
        {
            self.handle.enter()
        }
        #[cfg(bmux_plugin_dylib)]
        {
            self
        }
    }
}

/// Whether two runtime handles drive the same runtime (reactor).
///
/// In a dynamic plugin's image (`switchy_async`'s injected backend) every
/// handle is a view of the one executor plug-rt installs, so any two are the
/// same; elsewhere their runtime ids decide.
#[must_use]
pub fn same_runtime(
    first: &switchy_async::runtime::Handle,
    second: &switchy_async::runtime::Handle,
) -> bool {
    #[cfg(all(bmux_plugin_dylib, not(bmux_plugin_own_tokio)))]
    {
        let _ = (first, second);
        true
    }
    #[cfg(any(not(bmux_plugin_dylib), bmux_plugin_own_tokio))]
    {
        first.id() == second.id()
    }
}

/// Whether this build of the plugin runtime routes plug-rt through a host
/// table (a dynamic plugin build) rather than Tokio directly.
#[must_use]
pub const fn is_dynamic_build() -> bool {
    cfg!(bmux_plugin_dylib)
}

#[cfg(test)]
mod injected_tests;
#[cfg(test)]
mod io_tests;
#[cfg(test)]
mod linked_tests;
#[cfg(all(test, bmux_quic_local))]
mod quic_p2p_tests;
#[cfg(all(test, feature = "quic"))]
mod quic_tests;
#[cfg(test)]
mod tests;
