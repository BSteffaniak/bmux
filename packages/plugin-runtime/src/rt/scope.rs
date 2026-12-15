//! The activation scope that owns work spawned through plug-rt.
//!
//! The host enters a scope while it polls plugin code; tasks spawned from that
//! code join the scope and re-enter it on every poll, so nested spawns inherit
//! it. Bundled builds carry the host's [`BackgroundTasks`] directly. Inside a
//! dylib the scope is the instance handle the host registered it under; the
//! host resolves it to the same [`BackgroundTasks`].
use crate::background::BackgroundTasks;
use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

#[derive(Clone)]
pub(crate) enum Current {
    #[cfg_attr(bmux_plugin_dylib, allow(dead_code))] // Bundled builds only.
    Local(BackgroundTasks),
    Remote(u64),
}

// simulation-safe: the scope entered for the poll running on this thread, restored when it returns
thread_local! {
    // The initializer is const already; on Android, whose `thread_local!` uses the
    // OS-keyed implementation, clippy still reports it as one that can be made const.
    #[allow(clippy::missing_const_for_thread_local)]
    static CURRENT: RefCell<Option<Current>> = const { RefCell::new(None) };
}

/// Restores the previously entered scope on drop.
#[must_use = "the scope is entered only while the guard lives"]
pub struct ScopeGuard {
    previous: Option<Current>,
    /// The image's own Tokio runtime, entered with the scope (dropped after the
    /// scope is restored, so nested guards unwind in order).
    #[cfg(bmux_plugin_own_tokio)]
    _runtime: own_tokio::Entered,
}
impl Drop for ScopeGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        let _ = CURRENT.try_with(|current| *current.borrow_mut() = previous);
    }
}

pub(crate) fn enter(scope: Current) -> ScopeGuard {
    let previous = CURRENT
        .try_with(|current| current.borrow_mut().replace(scope))
        .ok()
        .flatten();
    ScopeGuard {
        previous,
        #[cfg(bmux_plugin_own_tokio)]
        _runtime: own_tokio::enter(),
    }
}

/// A guard that leaves the scope entered on this thread as it is.
#[cfg(bmux_plugin_dylib)]
pub(crate) fn keep() -> ScopeGuard {
    ScopeGuard {
        previous: current(),
        #[cfg(bmux_plugin_own_tokio)]
        _runtime: None,
    }
}

/// The Tokio runtime of a dynamic plugin image that runs `switchy_async` on its
/// own Tokio backend (`dylib-tokio`, and every Windows image: see build.rs).
///
/// The host polls such an image's plug-rt tasks and runs its entries on the
/// host's threads, where the image's copy of Tokio has no runtime: Tokio is
/// linked into each image separately, so the host's runtime context is not this
/// image's. `switchy_async` work the image starts there (a task spawned, a
/// timer, a socket registered with the reactor) would panic with "there is no
/// reactor running". Every scope plug-rt enters on the image's behalf (a task
/// poll, a blocking job, an instance entry) therefore enters this runtime too,
/// so that work runs on the image's own runtime, whose workers drive its tasks,
/// IO and timers, and wakes the host's tasks through their wakers.
#[cfg(bmux_plugin_own_tokio)]
mod own_tokio {
    use std::sync::OnceLock;

    /// The entered runtime's guard (boxed: this crate does not name Tokio's
    /// guard type), or `None` when the thread was in it already.
    pub(super) type Entered = Option<Box<dyn std::any::Any>>;

    /// Worker threads of each image's runtime: the image's own asynchronous
    /// work only, while plug-rt's tasks run on the host's runtime.
    const WORKER_THREADS: usize = 2;

    // simulation-safe: only Windows and dylib-tokio plugin images build this; simulations link neither
    static RUNTIME: OnceLock<Option<switchy_async::runtime::Runtime>> = OnceLock::new();

    pub(super) fn enter() -> Entered {
        // On the image runtime's own threads (and inside an outer entry) it
        // is current already.
        if switchy_async::runtime::Handle::try_current().is_ok() {
            return None;
        }
        let runtime = RUNTIME
            .get_or_init(|| {
                let mut builder = switchy_async::Builder::new_multi_thread();
                builder
                    .worker_threads(WORKER_THREADS)
                    .thread_name("bmux-plugin-tokio");
                builder
                    .build()
                    .inspect_err(|error| {
                        switchy_log::error!(%error, "plugin image's Tokio runtime failed to start");
                    })
                    .ok()
            })
            .as_ref()?;
        Some(Box::new(runtime.enter()))
    }
}

pub(crate) fn current() -> Option<Current> {
    CURRENT
        .try_with(|current| current.borrow().clone())
        .ok()
        .flatten()
}

/// The virtual clock of the bundled scope entered on this thread, if it has
/// one (read in place: nothing but the clock is cloned).
#[cfg(not(bmux_plugin_dylib))]
pub(crate) fn local_clock() -> Option<super::clock::VirtualClock> {
    CURRENT
        .try_with(|current| match &*current.borrow() {
            Some(Current::Local(tasks)) => tasks.clock().cloned(),
            _ => None,
        })
        .ok()
        .flatten()
}

/// Enter the dylib-side scope of one plugin instance handle (dynamic adapter).
pub fn enter_instance(handle: u64) -> ScopeGuard {
    enter(Current::Remote(handle))
}

/// The plugin instance handle whose scope is entered on this thread inside a
/// dynamic plugin, or 0 for none.
#[must_use]
pub fn current_instance() -> u64 {
    current_remote()
}

/// The instance handle of the scope entered on this thread, or 0 for none.
#[cfg_attr(not(bmux_plugin_dylib), allow(dead_code))]
pub(crate) fn current_remote() -> u64 {
    match current() {
        Some(Current::Remote(handle)) => handle,
        _ => 0,
    }
}

/// A future that enters `scope` for each poll.
pub(crate) struct Scoped<F> {
    pub(crate) scope: Current,
    pub(crate) future: F,
}
impl<F: Future> Future for Scoped<F> {
    type Output = F::Output;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        // SAFETY: `future` is structurally pinned; `scope` is never moved out.
        let this = unsafe { self.get_unchecked_mut() };
        let _guard = enter(this.scope.clone());
        unsafe { Pin::new_unchecked(&mut this.future) }.poll(cx)
    }
}
