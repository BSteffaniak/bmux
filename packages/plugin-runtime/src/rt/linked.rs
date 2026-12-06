//! Runtime access for libraries linked into hosts as well as plugins.
//!
//! A library such as a terminal UI runtime or a web host spawns tasks, sets
//! timers and opens sockets on behalf of whoever calls it. In a host, and in
//! a bundled plugin, that is the image's own runtime: these calls are exactly
//! the runtime's own (unscoped tasks, sockets with no host IO check), as they
//! were before the library knew about plug-rt. A dynamic plugin's image has
//! no runtime, so there they go through plug-rt: tasks join the calling
//! instance's scope and sockets are host IO, checked against what the plugin
//! declared.
//!
//! Timers need nothing here: [`super::time`] is the runtime's own in hosts and
//! bundled builds. Plugin code itself uses plug-rt directly ([`super::spawn`],
//! [`super::net`]); this module is for the libraries it links.
use super::{AbortHandle, JoinError, JoinHandle};
use std::future::Future;

/// Spawn a task: on the image's runtime (panicking outside one, as the
/// runtime does) or, in a dynamic plugin, through plug-rt.
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(not(bmux_plugin_dylib))]
    {
        JoinHandle::tokio(switchy_async::task::spawn(future))
    }
    #[cfg(bmux_plugin_dylib)]
    {
        super::spawn_named("linked-task", future)
    }
}

/// Run blocking work on the image's blocking pool or, in a dynamic plugin,
/// the host's.
pub fn spawn_blocking<F, T>(work: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    #[cfg(not(bmux_plugin_dylib))]
    {
        JoinHandle::tokio(switchy_async::task::spawn_blocking(work))
    }
    #[cfg(bmux_plugin_dylib)]
    {
        super::spawn_blocking_named("linked-blocking", work)
    }
}

/// A set of tasks collected in completion order; dropping it aborts the
/// tasks still running. The runtime's own `JoinSet` in hosts and bundled
/// builds.
pub struct JoinSet<T> {
    #[cfg(not(bmux_plugin_dylib))]
    tasks: switchy_async::task::JoinSet<T>,
    #[cfg(bmux_plugin_dylib)]
    tasks: HandleSet<T>,
}

impl<T> std::fmt::Debug for JoinSet<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JoinSet")
            .field("len", &self.len())
            .finish()
    }
}

impl<T> Default for JoinSet<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> JoinSet<T> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(not(bmux_plugin_dylib))]
            tasks: switchy_async::task::JoinSet::new(),
            #[cfg(bmux_plugin_dylib)]
            tasks: HandleSet(Vec::new()),
        }
    }

    /// Tasks not yet collected, finished or not.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T: Send + 'static> JoinSet<T> {
    /// Request cancellation of every task; they are still collected.
    pub fn abort_all(&mut self) {
        self.tasks.abort_all();
    }

    /// Spawn a task into the set, as [`spawn`] does.
    pub fn spawn<F>(&mut self, future: F) -> AbortHandle
    where
        F: Future<Output = T> + Send + 'static,
    {
        #[cfg(not(bmux_plugin_dylib))]
        {
            AbortHandle::tokio(self.tasks.spawn(future))
        }
        #[cfg(bmux_plugin_dylib)]
        {
            self.tasks.push(spawn(future))
        }
    }

    /// Abort every task and wait until all of them have stopped.
    pub async fn shutdown(&mut self) {
        self.abort_all();
        while self.join_next().await.is_some() {}
    }

    /// The next task to finish, or `None` when the set is empty.
    pub async fn join_next(&mut self) -> Option<Result<T, JoinError>> {
        #[cfg(not(bmux_plugin_dylib))]
        {
            self.tasks
                .join_next()
                .await
                .map(|result| result.map_err(|error| JoinError::from_tokio(&error)))
        }
        #[cfg(bmux_plugin_dylib)]
        {
            self.tasks.join_next().await
        }
    }

    /// A task that has already finished, without waiting.
    pub fn try_join_next(&mut self) -> Option<Result<T, JoinError>> {
        #[cfg(not(bmux_plugin_dylib))]
        {
            self.tasks
                .try_join_next()
                .map(|result| result.map_err(|error| JoinError::from_tokio(&error)))
        }
        #[cfg(bmux_plugin_dylib)]
        {
            self.tasks.try_join_next()
        }
    }
}

/// The join handles of a dynamic plugin's [`JoinSet`], collected in
/// completion order (each wake polls the set, which stays small). Dropping it
/// aborts the tasks still running.
#[cfg(any(bmux_plugin_dylib, test))]
pub(super) struct HandleSet<T>(pub(super) Vec<JoinHandle<T>>);

#[cfg(any(bmux_plugin_dylib, test))]
impl<T> HandleSet<T> {
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn abort_all(&self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

#[cfg(any(bmux_plugin_dylib, test))]
impl<T: Send + 'static> HandleSet<T> {
    pub(super) fn push(&mut self, task: JoinHandle<T>) -> AbortHandle {
        let abort = task.abort_handle();
        self.0.push(task);
        abort
    }

    pub(super) async fn join_next(&mut self) -> Option<Result<T, JoinError>> {
        if self.0.is_empty() {
            return None;
        }
        Some(std::future::poll_fn(|cx| self.poll_finished(cx)).await)
    }

    pub(super) fn try_join_next(&mut self) -> Option<Result<T, JoinError>> {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match self.poll_finished(&mut cx) {
            std::task::Poll::Ready(result) => Some(result),
            std::task::Poll::Pending => None,
        }
    }

    fn poll_finished(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<T, JoinError>> {
        for index in 0..self.0.len() {
            if let std::task::Poll::Ready(result) = std::pin::Pin::new(&mut self.0[index]).poll(cx)
            {
                drop(self.0.swap_remove(index));
                return std::task::Poll::Ready(result);
            }
        }
        std::task::Poll::Pending
    }
}

#[cfg(any(bmux_plugin_dylib, test))]
impl<T> Drop for HandleSet<T> {
    fn drop(&mut self) {
        self.abort_all();
    }
}

/// TCP for linked libraries: the image's own sockets in hosts and bundled
/// builds, host IO (checked against the plugin's declared
/// [`super::io::HostIo`]) in a dynamic plugin. Both return plug-rt's socket
/// types.
pub mod net {
    use crate::rt::net::{HostAddr, TcpListener, TcpStream};

    /// Connect to `addr`.
    ///
    /// # Errors
    /// Resolution or connection failures; undeclared use in a dynamic plugin.
    pub async fn connect(addr: impl HostAddr) -> std::io::Result<TcpStream> {
        TcpStream::connect_linked(&addr.host_addr()).await
    }

    /// Bind a listener on `addr`.
    ///
    /// # Errors
    /// Resolution or bind failures; undeclared use in a dynamic plugin.
    pub async fn bind(addr: impl HostAddr) -> std::io::Result<TcpListener> {
        TcpListener::bind_linked(&addr.host_addr()).await
    }
}
