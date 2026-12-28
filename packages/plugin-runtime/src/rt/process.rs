//! Child processes on the host, the same API in both packaging modes.
//!
//! A [`Command`] mirrors the subset of `switchy_async::process::Command` plugins use.
//! Bundled builds spawn on the host's runtime directly (in a simulation, the run's
//! simulated processes); dynamic builds ask the host to spawn and drive the child
//! through the plug-rt table. Piped stdio arrives as [`AsyncRead`]/[`AsyncWrite`]
//! handles polled with the plugin task's own waker, and waiting is woken by the host
//! when the child exits.
//!
//! Spawning needs [`super::io::HostIo::Process`] (`Declarations::host_io`); an
//! undeclared spawn fails with [`std::io::ErrorKind::PermissionDenied`].
use super::io::{OpenRequest, SpawnRequest, StdioMode};
use super::net::Route;
use super::remote_io::RemoteObject;
use std::{
    ffi::OsStr,
    fmt, io,
    path::Path,
    pin::Pin,
    task::{Context, Poll},
};
use switchy_async::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
// The operating system's, whatever runtime the image has; or the simulation run's.
#[cfg(not(feature = "simulator"))]
use switchy_async::os::process as system;
#[cfg(feature = "simulator")]
use switchy_async::process as system;
/// A signal for [`Child::signal_group`].
pub use switchy_pty::Signal;
pub use system::{ExitStatus, Output};

/// How one standard stream of a child is connected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stdio(StdioMode);
impl Stdio {
    #[must_use]
    pub const fn inherit() -> Self {
        Self(StdioMode::Inherit)
    }
    #[must_use]
    pub const fn piped() -> Self {
        Self(StdioMode::Piped)
    }
    #[must_use]
    pub const fn null() -> Self {
        Self(StdioMode::Null)
    }
    /// The file at `path`, created (or truncated) when the child is spawned,
    /// by the host in a dynamic plugin. A file that cannot be created fails
    /// the spawn.
    #[must_use]
    pub fn file(path: impl AsRef<Path>) -> Self {
        Self(StdioMode::File(path.as_ref().as_os_str().to_owned()))
    }
}

/// Builds and spawns a child process.
#[derive(Debug, Clone)]
pub struct Command {
    request: SpawnRequest,
}
impl Command {
    #[must_use]
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            request: SpawnRequest {
                program: program.as_ref().to_owned(),
                ..SpawnRequest::default()
            },
        }
    }
    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.request.args.push(arg.as_ref().to_owned());
        self
    }
    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.request
            .args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        self
    }
    pub fn env(&mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut Self {
        self.request
            .env
            .push((key.as_ref().to_owned(), Some(value.as_ref().to_owned())));
        self
    }
    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        for (key, value) in vars {
            self.env(key, value);
        }
        self
    }
    pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        self.request.env.push((key.as_ref().to_owned(), None));
        self
    }
    /// Start from an empty environment (variables set afterwards still apply).
    pub fn env_clear(&mut self) -> &mut Self {
        self.request.env_clear = true;
        self.request.env.clear();
        self
    }
    pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.request.cwd = Some(dir.as_ref().as_os_str().to_owned());
        self
    }
    pub fn stdin(&mut self, stdio: Stdio) -> &mut Self {
        self.request.stdin = Some(stdio.0);
        self
    }
    pub fn stdout(&mut self, stdio: Stdio) -> &mut Self {
        self.request.stdout = Some(stdio.0);
        self
    }
    pub fn stderr(&mut self, stdio: Stdio) -> &mut Self {
        self.request.stderr = Some(stdio.0);
        self
    }
    /// The program this command runs.
    #[must_use]
    pub fn get_program(&self) -> &OsStr {
        &self.request.program
    }
    /// The arguments, in order.
    pub fn get_args(&self) -> impl Iterator<Item = &OsStr> {
        self.request.args.iter().map(std::ffi::OsString::as_os_str)
    }
    /// Explicitly set (`Some`) or removed (`None`) variables, in the order
    /// set; a later entry for the same key wins.
    pub fn get_envs(&self) -> impl Iterator<Item = (&OsStr, Option<&OsStr>)> {
        self.request
            .env
            .iter()
            .map(|(key, value)| (key.as_os_str(), value.as_deref()))
    }
    /// Kill the child when its [`Child`] handle is dropped (or its plugin
    /// scope is torn down).
    pub const fn kill_on_drop(&mut self, kill: bool) -> &mut Self {
        self.request.kill_on_drop = kill;
        self
    }

    /// Start the child as the leader of a process group of its own, so that
    /// [`Child::signal_group`] reaches everything it started that did not leave
    /// the group. With [`Self::kill_on_drop`], dropping the [`Child`] kills the
    /// whole group. A host from before this refuses the spawn. Where the system
    /// has no process groups (Windows), the child is started as any other.
    pub const fn process_group(&mut self, own: bool) -> &mut Self {
        self.request.process_group = own;
        self
    }

    /// Spawn the child. Unset stdio is inherited.
    ///
    /// # Errors
    /// Undeclared use or spawn failures.
    pub fn spawn(&mut self) -> io::Result<Child> {
        Self::spawn_request(Route::current()?, &self.request)
    }

    /// Run to completion with stdout and stderr captured (stdin is null
    /// unless set).
    ///
    /// # Errors
    /// Undeclared use, spawn or wait failures.
    pub async fn output(&mut self) -> io::Result<Output> {
        let mut request = self.request.clone();
        request.stdin.get_or_insert(StdioMode::Null);
        request.stdout.get_or_insert(StdioMode::Piped);
        request.stderr.get_or_insert(StdioMode::Piped);
        Self::spawn_request(Route::current()?, &request)?
            .wait_with_output()
            .await
    }

    /// Run to completion with stdio inherited unless set.
    ///
    /// # Errors
    /// Undeclared use, spawn or wait failures.
    pub async fn status(&mut self) -> io::Result<ExitStatus> {
        self.spawn()?.wait().await
    }

    pub(crate) fn spawn_request(route: Route, request: &SpawnRequest) -> io::Result<Child> {
        match route {
            #[cfg(not(bmux_plugin_dylib))]
            Route::Local => {
                super::io::check_local(super::io::HostIo::Process)?;
                spawn_local(request)
            }
            Route::Remote { table, matched, .. } => {
                let object = route.open_now(&if request.process_group {
                    OpenRequest::SpawnGroup(request.clone())
                } else {
                    OpenRequest::Spawn(request.clone())
                })?;
                let info = object.info()?;
                let pipe = |id: Option<u64>| id.map(|id| RemoteObject::adopt(table, matched, id));
                Ok(Child {
                    stdin: pipe(info.stdin).map(|pipe| ChildStdin(Pipe::Remote(pipe))),
                    stdout: pipe(info.stdout).map(|pipe| ChildStdout(Pipe::Remote(pipe))),
                    stderr: pipe(info.stderr).map(|pipe| ChildStderr(Pipe::Remote(pipe))),
                    pid: info.pid,
                    group: request.process_group,
                    inner: ChildInner::Remote(object),
                })
            }
        }
    }
}

#[cfg(not(bmux_plugin_dylib))]
fn spawn_local(request: &SpawnRequest) -> io::Result<Child> {
    let mut command = system::Command::new(&request.program);
    command.args(&request.args);
    if request.env_clear {
        command.env_clear();
    }
    for (key, value) in &request.env {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    if let Some(dir) = &request.cwd {
        command.current_dir(dir);
    }
    if let Some(mode) = &request.stdin {
        command.stdin(stream(mode)?);
    }
    if let Some(mode) = &request.stdout {
        command.stdout(stream(mode)?);
    }
    if let Some(mode) = &request.stderr {
        command.stderr(stream(mode)?);
    }
    command.kill_on_drop(request.kill_on_drop);
    #[cfg(any(unix, feature = "simulator"))]
    if request.process_group && switchy_pty::behavior().process_groups {
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    Ok(Child {
        stdin: child.stdin.take().map(|pipe| ChildStdin(Pipe::Stdin(pipe))),
        stdout: child
            .stdout
            .take()
            .map(|pipe| ChildStdout(Pipe::Stdout(pipe))),
        stderr: child
            .stderr
            .take()
            .map(|pipe| ChildStderr(Pipe::Stderr(pipe))),
        pid: child.id(),
        group: request.process_group,
        inner: ChildInner::Local(Box::new(Spawned::new(child, request))),
    })
}

/// A child of this process, by its id until it has been waited for.
pub(crate) trait Leader {
    fn pid(&self) -> Option<u32>;
}
impl Leader for switchy_async::os::process::Child {
    fn pid(&self) -> Option<u32> {
        self.id()
    }
}
#[cfg(all(not(bmux_plugin_dylib), feature = "simulator"))]
impl Leader for system::Child {
    fn pid(&self) -> Option<u32> {
        self.id()
    }
}

/// A child and, if it is to die with its handle, the group it leads.
pub(crate) struct Spawned<C: Leader> {
    child: C,
    kill_group: bool,
}
impl<C: Leader> Spawned<C> {
    pub(crate) const fn new(child: C, request: &SpawnRequest) -> Self {
        Self {
            child,
            kill_group: request.process_group && request.kill_on_drop,
        }
    }
}
impl<C: Leader> std::ops::Deref for Spawned<C> {
    type Target = C;
    fn deref(&self) -> &C {
        &self.child
    }
}
impl<C: Leader> std::ops::DerefMut for Spawned<C> {
    fn deref_mut(&mut self) -> &mut C {
        &mut self.child
    }
}
impl<C: Leader> Drop for Spawned<C> {
    /// Before the child is dropped: until it is waited for, no other group can
    /// have its number.
    fn drop(&mut self) {
        if self.kill_group
            && let Some(pid) = self.child.pid()
        {
            // The child itself is killed by its own handle in any case.
            let _ = switchy_pty::signal_group(pid, Signal::Kill);
        }
    }
}

/// The standard stream `mode` connects.
#[cfg(all(not(bmux_plugin_dylib), not(feature = "simulator")))]
fn stream(mode: &StdioMode) -> io::Result<system::Stdio> {
    mode.to_std()
}

/// The standard stream `mode` connects.
#[cfg(all(not(bmux_plugin_dylib), feature = "simulator"))]
fn stream(mode: &StdioMode) -> io::Result<system::Stdio> {
    match mode {
        StdioMode::Inherit => Ok(system::Stdio::inherit()),
        StdioMode::Piped => Ok(system::Stdio::piped()),
        StdioMode::Null => Ok(system::Stdio::null()),
        StdioMode::File(_) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a simulated process cannot write to a file",
        )),
    }
}

/// How a child the host drives exited.
fn reported(status: std::process::ExitStatus) -> ExitStatus {
    #[cfg(feature = "simulator")]
    return status.into();
    #[cfg(not(feature = "simulator"))]
    status
}

enum ChildInner {
    // A Windows process child dwarfs a remote object handle.
    #[cfg(not(bmux_plugin_dylib))]
    Local(Box<Spawned<system::Child>>),
    Remote(RemoteObject),
}

/// A spawned child process. Its piped streams are taken from the public
/// fields, as with Tokio.
pub struct Child {
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    pid: Option<u32>,
    /// Started with [`Command::process_group`].
    group: bool,
    inner: ChildInner,
}
impl fmt::Debug for Child {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Child")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl Child {
    /// The OS process id, until the child has been waited for.
    #[must_use]
    pub const fn id(&self) -> Option<u32> {
        self.pid
    }

    /// Start killing the child; [`Self::wait`] observes its exit.
    ///
    /// # Errors
    /// The kill failed.
    pub fn start_kill(&mut self) -> io::Result<()> {
        match &mut self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            ChildInner::Local(child) => child.start_kill(),
            ChildInner::Remote(object) => object.kill(),
        }
    }

    /// Send `signal` to every process of the child's group
    /// ([`Command::process_group`]). A child that ended keeps its group's
    /// number until it is waited for, so a group whose leader is gone is still
    /// reached until then; afterwards this does nothing.
    ///
    /// Where the system has no process groups (Windows), [`Signal::Kill`],
    /// [`Signal::Terminate`], [`Signal::Interrupt`] and [`Signal::Hangup`] end
    /// the child itself.
    ///
    /// # Errors
    /// The child leads no group, or signalling failed.
    pub fn signal_group(&mut self, signal: Signal) -> io::Result<()> {
        if !self.group {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the child was not started in a process group of its own",
            ));
        }
        let Some(pid) = self.pid else {
            return Ok(());
        };
        if switchy_pty::behavior().process_groups {
            return switchy_pty::signal_group(pid, signal);
        }
        match signal {
            Signal::Kill | Signal::Terminate | Signal::Interrupt | Signal::Hangup => {
                self.start_kill()
            }
            Signal::Quit | Signal::WindowChange => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    /// Kill the child and wait for it.
    ///
    /// # Errors
    /// The kill or wait failed.
    pub async fn kill(&mut self) -> io::Result<()> {
        self.start_kill()?;
        self.wait().await.map(drop)
    }

    /// Wait for the child to exit. Closes its stdin first, as Tokio does.
    ///
    /// # Errors
    /// The wait failed.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        drop(self.stdin.take());
        let status = match &mut self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            ChildInner::Local(child) => child.wait().await,
            ChildInner::Remote(object) => std::future::poll_fn(|cx| object.poll_wait(Some(cx)))
                .await
                .map(reported),
        }?;
        self.pid = None;
        Ok(status)
    }

    /// Wait for the child to exit, then kill what is left of the group it led
    /// ([`Command::process_group`]).
    ///
    /// A number whose group still has processes is given to no other; that of
    /// an empty group could be only since the child was waited for, just now.
    ///
    /// # Errors
    /// The wait failed.
    pub async fn wait_ending_group(&mut self) -> io::Result<ExitStatus> {
        let leader = self.pid.filter(|_| self.group);
        let status = self.wait().await?;
        if let Some(leader) = leader
            && switchy_pty::behavior().process_groups
        {
            // Refused if only zombies are left of it (macOS), or another user's
            // processes. How the child ended is known all the same.
            let _ = switchy_pty::signal_group(leader, Signal::Kill);
        }
        Ok(status)
    }

    /// The exit status if the child has exited, without waiting.
    ///
    /// # Errors
    /// The check failed.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = match &mut self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            ChildInner::Local(child) => child.try_wait()?,
            ChildInner::Remote(object) => match object.poll_wait(None) {
                Poll::Ready(status) => Some(reported(status?)),
                Poll::Pending => None,
            },
        };
        if status.is_some() {
            self.pid = None;
        }
        Ok(status)
    }

    /// Read piped stdout and stderr to the end and wait for the exit.
    ///
    /// # Errors
    /// Reading or waiting failed.
    pub async fn wait_with_output(mut self) -> io::Result<Output> {
        async fn drain(pipe: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                pipe.read_to_end(&mut bytes).await?;
            }
            Ok(bytes)
        }
        drop(self.stdin.take());
        let (stdout, stderr, status) = switchy_async::join!(
            drain(self.stdout.take()),
            drain(self.stderr.take()),
            self.wait()
        );
        Ok(Output {
            status: status?,
            stdout: stdout?,
            stderr: stderr?,
        })
    }
}

enum Pipe {
    #[cfg(not(bmux_plugin_dylib))]
    Stdin(system::ChildStdin),
    #[cfg(not(bmux_plugin_dylib))]
    Stdout(system::ChildStdout),
    #[cfg(not(bmux_plugin_dylib))]
    Stderr(system::ChildStderr),
    Remote(RemoteObject),
}

#[cfg(not(bmux_plugin_dylib))]
fn not_readable() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "pipe is not readable")
}
#[cfg(not(bmux_plugin_dylib))]
fn not_writable() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "pipe is not writable")
}

impl Pipe {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self {
            #[cfg(not(bmux_plugin_dylib))]
            Self::Stdout(pipe) => Pin::new(pipe).poll_read(cx, buf),
            #[cfg(not(bmux_plugin_dylib))]
            Self::Stderr(pipe) => Pin::new(pipe).poll_read(cx, buf),
            #[cfg(not(bmux_plugin_dylib))]
            Self::Stdin(_) => Poll::Ready(Err(not_readable())),
            Self::Remote(object) => object.poll_read(cx, buf),
        }
    }
    fn poll_write(&mut self, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        match self {
            #[cfg(not(bmux_plugin_dylib))]
            Self::Stdin(pipe) => Pin::new(pipe).poll_write(cx, data),
            #[cfg(not(bmux_plugin_dylib))]
            Self::Stdout(_) | Self::Stderr(_) => Poll::Ready(Err(not_writable())),
            Self::Remote(object) => object.poll_write(cx, data),
        }
    }
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self {
            #[cfg(not(bmux_plugin_dylib))]
            Self::Stdin(pipe) => Pin::new(pipe).poll_flush(cx),
            #[cfg(not(bmux_plugin_dylib))]
            Self::Stdout(_) | Self::Stderr(_) => Poll::Ready(Err(not_writable())),
            Self::Remote(object) => object.poll_flush(cx),
        }
    }
    fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self {
            #[cfg(not(bmux_plugin_dylib))]
            Self::Stdin(pipe) => Pin::new(pipe).poll_shutdown(cx),
            #[cfg(not(bmux_plugin_dylib))]
            Self::Stdout(_) | Self::Stderr(_) => Poll::Ready(Err(not_writable())),
            Self::Remote(object) => object.poll_shutdown(cx),
        }
    }
}

/// A child's piped stdin.
pub struct ChildStdin(Pipe);
/// A child's piped stdout.
pub struct ChildStdout(Pipe);
/// A child's piped stderr.
pub struct ChildStderr(Pipe);

macro_rules! pipe_debug {
    ($($ty:ident),*) => {$(
        impl fmt::Debug for $ty {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.debug_struct(stringify!($ty)).finish_non_exhaustive()
            }
        }
    )*};
}
pipe_debug!(ChildStdin, ChildStdout, ChildStderr);

impl AsyncWrite for ChildStdin {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().0.poll_write(cx, data)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().0.poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().0.poll_shutdown(cx)
    }
}
impl AsyncRead for ChildStdout {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut().0.poll_read(cx, buf)
    }
}
impl AsyncRead for ChildStderr {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut().0.poll_read(cx, buf)
    }
}

/// Opens host IO through one explicit host table and scope: what the
/// facade does inside a dynamic plugin, exposed so hosts and tests can drive
/// the exact boundary in process.
#[derive(Clone, Copy)]
pub struct HostIoRoute(pub(crate) Route);
impl fmt::Debug for HostIoRoute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostIoRoute")
            .finish_non_exhaustive()
    }
}
impl HostIoRoute {
    /// # Errors
    /// As [`super::net::TcpStream::connect`].
    pub async fn tcp_connect(
        self,
        addr: impl super::net::HostAddr,
    ) -> io::Result<super::net::TcpStream> {
        super::net::TcpStream::connect_via(self.0, &addr.host_addr()).await
    }
    /// # Errors
    /// As [`super::net::TcpListener::bind`].
    pub async fn tcp_bind(
        self,
        addr: impl super::net::HostAddr,
    ) -> io::Result<super::net::TcpListener> {
        super::net::TcpListener::bind_via(self.0, &addr.host_addr()).await
    }
    /// # Errors
    /// As [`super::net::UdpSocket::bind`].
    pub async fn udp_bind(
        self,
        addr: impl super::net::HostAddr,
    ) -> io::Result<super::net::UdpSocket> {
        super::net::UdpSocket::bind_via(self.0, addr.host_addr()).await
    }
    /// # Errors
    /// As [`super::net::UdpSocket::connect`].
    pub async fn udp_connect(
        self,
        addr: std::net::SocketAddr,
    ) -> io::Result<super::net::UdpSocket> {
        super::net::UdpSocket::connect_via(self.0, addr).await
    }
    /// # Errors
    /// As [`super::net::UnixStream::connect`].
    #[cfg(unix)]
    pub async fn unix_connect(self, path: impl AsRef<Path>) -> io::Result<super::net::UnixStream> {
        super::net::UnixStream::connect_via(self.0, path.as_ref()).await
    }
    /// # Errors
    /// As [`super::net::UnixListener::bind`].
    #[cfg(unix)]
    pub fn unix_bind(self, path: impl AsRef<Path>) -> io::Result<super::net::UnixListener> {
        super::net::UnixListener::bind_via(self.0, path.as_ref())
    }
    /// # Errors
    /// As [`super::net::NamedPipeStream::connect`].
    pub async fn named_pipe_connect(
        self,
        name: impl AsRef<std::ffi::OsStr>,
    ) -> io::Result<super::net::NamedPipeStream> {
        super::net::NamedPipeStream::connect_via(self.0, name.as_ref()).await
    }
    /// # Errors
    /// As [`super::net::NamedPipeListener::bind`].
    pub fn named_pipe_bind(
        self,
        name: impl AsRef<std::ffi::OsStr>,
    ) -> io::Result<super::net::NamedPipeListener> {
        super::net::NamedPipeListener::bind_via(self.0, name.as_ref())
    }
    /// # Errors
    /// As [`Command::spawn`].
    pub fn spawn(self, command: &Command) -> io::Result<Child> {
        Command::spawn_request(self.0, &command.request)
    }
    /// # Errors
    /// As [`super::quic::Endpoint::bind`].
    #[cfg(feature = "quic")]
    pub async fn quic_bind(
        self,
        config: &super::quic::EndpointConfig,
    ) -> io::Result<super::quic::Endpoint> {
        super::quic::Endpoint::bind_via(self.0, config).await
    }
    /// # Errors
    /// As [`super::signal::Signal::new`].
    pub fn signal(self, kind: super::signal::SignalKind) -> io::Result<super::signal::Signal> {
        super::signal::Signal::new_via(self.0, kind)
    }
}
