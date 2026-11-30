//! Host side of plug-rt IO: sockets and child processes owned by the host's
//! runtime on behalf of a dynamic plugin's scope.
//!
//! Each object is polled only when the plugin polls it, with the plugin
//! task's waker, so readiness wakes the plugin directly and nothing runs in
//! the background. Objects belong to the scope that opened them and are
//! closed when it is unbound. Opens are refused unless the scope's grant
//! ([`BackgroundTasks::host_io`](crate::background::BackgroundTasks::host_io))
//! holds the capability the request needs.
use super::abi::{
    RT_CLOSED, RT_DENIED, RT_INVALID, RT_IO_ERROR, RT_PANICKED, RT_PENDING, RT_READY, RT_TOO_SMALL,
    RtCx, RtIoError, RtStatus,
};
use super::host::{PlugRtHost, host_ref, lock};
use super::io::{ObjectInfo, OpenRequest, SpawnRequest, StdioMode, denied, write_error};
use super::waker;
use std::{
    ffi::c_void,
    future::Future,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};

type Opening = Pin<Box<dyn Future<Output = io::Result<Object>> + Send>>;

/// One host IO object and the scope that owns it.
pub(crate) struct IoEntry {
    pub(crate) scope: u64,
    state: Mutex<State>,
}

enum State {
    Opening(Opening),
    Open(Box<Object>),
}

enum Object {
    Stream(Stream),
    TcpListener(switchy_async::net::TcpListener),
    #[cfg(unix)]
    UnixListener(switchy_async::net::UnixListener),
    // A Windows process child dwarfs the stream variants.
    Child(Box<Child>),
}

struct Child {
    child: switchy_async::os::process::Child,
    pid: Option<u32>,
    stdin: Option<u64>,
    stdout: Option<u64>,
    stderr: Option<u64>,
}

enum Stream {
    Tcp(switchy_async::net::TcpStream),
    #[cfg(unix)]
    Unix(switchy_async::net::UnixStream),
    Stdin(switchy_async::os::process::ChildStdin),
    Stdout(switchy_async::os::process::ChildStdout),
    Stderr(switchy_async::os::process::ChildStderr),
}

fn unsupported(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{what} is not supported on this object"),
    )
}

impl Stream {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self {
            Self::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Stdout(pipe) => Pin::new(pipe).poll_read(cx, buf),
            Self::Stderr(pipe) => Pin::new(pipe).poll_read(cx, buf),
            Self::Stdin(_) => Poll::Ready(Err(unsupported("reading"))),
        }
    }
    fn poll_write(&mut self, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        match self {
            Self::Tcp(stream) => Pin::new(stream).poll_write(cx, data),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_write(cx, data),
            Self::Stdin(pipe) => Pin::new(pipe).poll_write(cx, data),
            Self::Stdout(_) | Self::Stderr(_) => Poll::Ready(Err(unsupported("writing"))),
        }
    }
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self {
            Self::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_flush(cx),
            Self::Stdin(pipe) => Pin::new(pipe).poll_flush(cx),
            Self::Stdout(_) | Self::Stderr(_) => Poll::Ready(Err(unsupported("flushing"))),
        }
    }
    fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self {
            Self::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Stdin(pipe) => Pin::new(pipe).poll_shutdown(cx),
            Self::Stdout(_) | Self::Stderr(_) => Poll::Ready(Err(unsupported("shutdown"))),
        }
    }
}

#[cfg(unix)]
fn unix_path(addr: &switchy_async::net::unix::SocketAddr) -> Option<std::ffi::OsString> {
    addr.as_pathname().map(|path| path.as_os_str().to_owned())
}

impl Object {
    fn info(&self) -> ObjectInfo {
        let text = |addr: io::Result<std::net::SocketAddr>| addr.ok().map(|addr| addr.to_string());
        match self {
            Self::Stream(Stream::Tcp(stream)) => ObjectInfo {
                local: text(stream.local_addr()),
                peer: text(stream.peer_addr()),
                ..ObjectInfo::default()
            },
            #[cfg(unix)]
            Self::Stream(Stream::Unix(stream)) => ObjectInfo {
                local_path: stream.local_addr().ok().as_ref().and_then(unix_path),
                peer_path: stream.peer_addr().ok().as_ref().and_then(unix_path),
                ..ObjectInfo::default()
            },
            Self::Stream(_) => ObjectInfo::default(),
            Self::TcpListener(listener) => ObjectInfo {
                local: text(listener.local_addr()),
                ..ObjectInfo::default()
            },
            #[cfg(unix)]
            Self::UnixListener(listener) => ObjectInfo {
                local_path: listener.local_addr().ok().as_ref().and_then(unix_path),
                ..ObjectInfo::default()
            },
            Self::Child(child) => ObjectInfo {
                pid: child.pid,
                stdin: child.stdin,
                stdout: child.stdout,
                stderr: child.stderr,
                ..ObjectInfo::default()
            },
        }
    }
}

fn std_stdio(mode: StdioMode) -> std::process::Stdio {
    match mode {
        StdioMode::Inherit => std::process::Stdio::inherit(),
        StdioMode::Piped => std::process::Stdio::piped(),
        StdioMode::Null => std::process::Stdio::null(),
    }
}

impl PlugRtHost {
    /// Host IO objects still owned by plugin scopes (diagnostics and
    /// teardown checks).
    #[must_use]
    pub fn io_object_count(&self) -> usize {
        lock(&self.io).len()
    }

    fn io_entry(&self, id: u64) -> Option<Arc<IoEntry>> {
        lock(&self.io).get(&id).cloned()
    }

    fn insert_io(&self, scope: u64, state: State) -> u64 {
        let id = self.id();
        lock(&self.io).insert(
            id,
            Arc::new(IoEntry {
                scope,
                state: Mutex::new(state),
            }),
        );
        id
    }

    /// Release every IO object `scope` owns.
    pub(crate) fn close_scope_io(&self, scope: u64) {
        let released: Vec<_> = {
            let mut objects = lock(&self.io);
            let ids: Vec<u64> = objects
                .iter()
                .filter(|(_, entry)| entry.scope == scope)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| objects.remove(&id))
                .collect()
        };
        // Sockets close and kill-on-drop children die outside the registry lock.
        drop(released);
    }

    fn open(&self, scope: u64, request: OpenRequest) -> Result<(u64, bool), (RtStatus, io::Error)> {
        let needed = request.capability();
        if scope == 0 {
            return Err((RT_DENIED, denied(needed)));
        }
        let granted = lock(&self.scopes)
            .get(&scope)
            .map(crate::background::BackgroundTasks::host_io)
            .ok_or_else(|| {
                (
                    RT_CLOSED,
                    io::Error::new(io::ErrorKind::NotConnected, "plugin scope is closed"),
                )
            })?;
        if !granted.allows(needed) {
            return Err((RT_DENIED, denied(needed)));
        }
        let _runtime = self.runtime.enter();
        let io_error = |error| (RT_IO_ERROR, error);
        match request {
            OpenRequest::TcpConnect { addr } => {
                let opening: Opening = Box::pin(async move {
                    switchy_async::net::TcpStream::connect(addr.as_str())
                        .await
                        .map(|stream| Object::Stream(Stream::Tcp(stream)))
                });
                Ok((self.insert_io(scope, State::Opening(opening)), false))
            }
            OpenRequest::TcpBind { addr } => {
                let opening: Opening = Box::pin(async move {
                    switchy_async::net::TcpListener::bind(addr.as_str())
                        .await
                        .map(Object::TcpListener)
                });
                Ok((self.insert_io(scope, State::Opening(opening)), false))
            }
            #[cfg(unix)]
            OpenRequest::UnixConnect { path } => {
                let opening: Opening = Box::pin(async move {
                    switchy_async::net::UnixStream::connect(path)
                        .await
                        .map(|stream| Object::Stream(Stream::Unix(stream)))
                });
                Ok((self.insert_io(scope, State::Opening(opening)), false))
            }
            #[cfg(unix)]
            OpenRequest::UnixBind { path } => {
                let listener = switchy_async::net::UnixListener::bind(path).map_err(io_error)?;
                Ok((
                    self.insert_io(scope, State::Open(Box::new(Object::UnixListener(listener)))),
                    true,
                ))
            }
            #[cfg(not(unix))]
            OpenRequest::UnixConnect { .. } | OpenRequest::UnixBind { .. } => {
                Err(io_error(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Unix-domain sockets need a Unix host",
                )))
            }
            OpenRequest::Spawn(request) => {
                let child = self.spawn_child(scope, &request).map_err(io_error)?;
                Ok((
                    self.insert_io(scope, State::Open(Box::new(Object::Child(Box::new(child))))),
                    true,
                ))
            }
        }
    }

    fn spawn_child(&self, scope: u64, request: &SpawnRequest) -> io::Result<Child> {
        let mut command = switchy_async::os::process::Command::new(&request.program);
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
        if let Some(mode) = request.stdin {
            command.stdin(std_stdio(mode));
        }
        if let Some(mode) = request.stdout {
            command.stdout(std_stdio(mode));
        }
        if let Some(mode) = request.stderr {
            command.stderr(std_stdio(mode));
        }
        command.kill_on_drop(request.kill_on_drop);
        let mut child = command.spawn()?;
        let pipe =
            |stream: Stream| self.insert_io(scope, State::Open(Box::new(Object::Stream(stream))));
        Ok(Child {
            pid: child.id(),
            stdin: child.stdin.take().map(|pipe_| pipe(Stream::Stdin(pipe_))),
            stdout: child.stdout.take().map(|pipe_| pipe(Stream::Stdout(pipe_))),
            stderr: child.stderr.take().map(|pipe_| pipe(Stream::Stderr(pipe_))),
            child,
        })
    }
}

/// Run `call` against an opened object with the plugin's waker.
unsafe fn with_open<R>(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    error: *mut RtIoError,
    call: impl FnOnce(&PlugRtHost, &mut Object, &mut Context<'_>) -> Poll<io::Result<R>>,
    done: impl FnOnce(R) -> RtStatus,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if cx.is_null() {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let Some(entry) = host.io_entry(id) else {
            return RT_CLOSED;
        };
        let _runtime = host.runtime.enter();
        let mut state = lock(&entry.state);
        let State::Open(object) = &mut *state else {
            return RT_INVALID;
        };
        let polled = unsafe {
            waker::with_waker(cx, |waker| {
                call(host, object, &mut Context::from_waker(waker))
            })
        };
        drop(state);
        match polled {
            Poll::Pending => RT_PENDING,
            Poll::Ready(Ok(value)) => done(value),
            Poll::Ready(Err(failure)) => {
                unsafe { write_error(error, &failure) };
                RT_IO_ERROR
            }
        }
    }))
    .unwrap_or(RT_PANICKED)
}

fn stream(object: &mut Object) -> io::Result<&mut Stream> {
    match object {
        Object::Stream(stream) => Ok(stream),
        _ => Err(unsupported("stream IO")),
    }
}

pub(crate) unsafe extern "C" fn host_io_open(
    host: *const c_void,
    scope: u64,
    request: *const u8,
    length: usize,
    out: *mut u64,
    error: *mut RtIoError,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if out.is_null() || (request.is_null() && length != 0) {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let bytes = if length == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(request, length) }
        };
        let request: OpenRequest = match serde_json::from_slice(bytes) {
            Ok(request) => request,
            Err(_) => return RT_INVALID,
        };
        match host.open(scope, request) {
            Ok((id, ready)) => {
                unsafe { out.write(id) };
                if ready { RT_READY } else { RT_PENDING }
            }
            Err((status, failure)) => {
                unsafe { write_error(error, &failure) };
                status
            }
        }
    }))
    .unwrap_or(RT_PANICKED)
}

pub(crate) unsafe extern "C" fn host_io_open_poll(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    error: *mut RtIoError,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if cx.is_null() {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let Some(entry) = host.io_entry(id) else {
            return RT_CLOSED;
        };
        let _runtime = host.runtime.enter();
        let mut state = lock(&entry.state);
        let State::Opening(opening) = &mut *state else {
            return RT_READY;
        };
        let polled = unsafe {
            waker::with_waker(cx, |waker| {
                opening.as_mut().poll(&mut Context::from_waker(waker))
            })
        };
        match polled {
            Poll::Pending => RT_PENDING,
            Poll::Ready(Ok(object)) => {
                *state = State::Open(Box::new(object));
                RT_READY
            }
            Poll::Ready(Err(failure)) => {
                drop(state);
                lock(&host.io).remove(&id);
                unsafe { write_error(error, &failure) };
                RT_IO_ERROR
            }
        }
    }))
    .unwrap_or(RT_PANICKED)
}

pub(crate) unsafe extern "C" fn host_io_info(
    host: *const c_void,
    id: u64,
    buffer: *mut u8,
    capacity: usize,
    length: *mut usize,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if length.is_null() || (capacity > 0 && buffer.is_null()) {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let Some(entry) = host.io_entry(id) else {
            return RT_CLOSED;
        };
        let info = match &*lock(&entry.state) {
            State::Open(object) => object.info(),
            State::Opening(_) => return RT_INVALID,
        };
        let Ok(bytes) = serde_json::to_vec(&info) else {
            return RT_INVALID;
        };
        unsafe { length.write(bytes.len()) };
        if bytes.len() > capacity {
            return RT_TOO_SMALL;
        }
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len()) };
        RT_READY
    }))
    .unwrap_or(RT_PANICKED)
}

pub(crate) unsafe extern "C" fn host_io_accept(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    out: *mut u64,
    error: *mut RtIoError,
) -> RtStatus {
    if out.is_null() {
        return RT_INVALID;
    }
    let scope = {
        let host_state = unsafe { host_ref(host) };
        match host_state.io_entry(id) {
            Some(entry) => entry.scope,
            None => return RT_CLOSED,
        }
    };
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |host, object, cx| {
                let accepted = match object {
                    Object::TcpListener(listener) => listener
                        .poll_accept(cx)
                        .map_ok(|(stream, _)| Stream::Tcp(stream)),
                    #[cfg(unix)]
                    Object::UnixListener(listener) => listener
                        .poll_accept(cx)
                        .map_ok(|(stream, _)| Stream::Unix(stream)),
                    _ => Poll::Ready(Err(unsupported("accept"))),
                };
                accepted.map_ok(|stream| {
                    host.insert_io(scope, State::Open(Box::new(Object::Stream(stream))))
                })
            },
            |accepted| {
                out.write(accepted);
                RT_READY
            },
        )
    }
}

pub(crate) unsafe extern "C" fn host_io_read(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    buffer: *mut u8,
    capacity: usize,
    length: *mut usize,
    error: *mut RtIoError,
) -> RtStatus {
    if length.is_null() || (capacity > 0 && buffer.is_null()) {
        return RT_INVALID;
    }
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |_, object, cx| {
                let stream = match stream(object) {
                    Ok(stream) => stream,
                    Err(failure) => return Poll::Ready(Err(failure)),
                };
                // SAFETY: the plugin lends `capacity` writable bytes for this
                // call; `ReadBuf` only ever writes initialized bytes into them.
                let region = if capacity == 0 {
                    &mut [][..]
                } else {
                    std::slice::from_raw_parts_mut(
                        buffer.cast::<std::mem::MaybeUninit<u8>>(),
                        capacity,
                    )
                };
                let mut read = ReadBuf::uninit(region);
                stream
                    .poll_read(cx, &mut read)
                    .map_ok(|()| read.filled().len())
            },
            |read| {
                length.write(read);
                RT_READY
            },
        )
    }
}

pub(crate) unsafe extern "C" fn host_io_write(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    data: *const u8,
    length: usize,
    written: *mut usize,
    error: *mut RtIoError,
) -> RtStatus {
    if written.is_null() || (length > 0 && data.is_null()) {
        return RT_INVALID;
    }
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |_, object, cx| {
                let bytes = if length == 0 {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(data, length)
                };
                match stream(object) {
                    Ok(stream) => stream.poll_write(cx, bytes),
                    Err(failure) => Poll::Ready(Err(failure)),
                }
            },
            |count| {
                written.write(count);
                RT_READY
            },
        )
    }
}

pub(crate) unsafe extern "C" fn host_io_flush(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    error: *mut RtIoError,
) -> RtStatus {
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |_, object, cx| match stream(object) {
                Ok(stream) => stream.poll_flush(cx),
                Err(failure) => Poll::Ready(Err(failure)),
            },
            |()| RT_READY,
        )
    }
}

pub(crate) unsafe extern "C" fn host_io_shutdown(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    error: *mut RtIoError,
) -> RtStatus {
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |_, object, cx| match stream(object) {
                Ok(stream) => stream.poll_shutdown(cx),
                Err(failure) => Poll::Ready(Err(failure)),
            },
            |()| RT_READY,
        )
    }
}

fn child(object: &mut Object) -> io::Result<&mut Child> {
    match object {
        Object::Child(child) => Ok(child.as_mut()),
        _ => Err(unsupported("process control")),
    }
}

pub(crate) unsafe extern "C" fn host_io_wait(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    raw: *mut i64,
    error: *mut RtIoError,
) -> RtStatus {
    if raw.is_null() {
        return RT_INVALID;
    }
    let done = |status: std::process::ExitStatus| {
        unsafe { raw.write(super::remote_io::exit_status_to_raw(status)) };
        RT_READY
    };
    if cx.is_null() {
        // Check only: nothing is registered.
        return catch_unwind(AssertUnwindSafe(|| {
            let host = unsafe { host_ref(host) };
            let Some(entry) = host.io_entry(id) else {
                return RT_CLOSED;
            };
            let _runtime = host.runtime.enter();
            let mut state = lock(&entry.state);
            let State::Open(object) = &mut *state else {
                return RT_INVALID;
            };
            match child(object).and_then(|child| child.child.try_wait()) {
                Ok(Some(status)) => done(status),
                Ok(None) => RT_PENDING,
                Err(failure) => {
                    unsafe { write_error(error, &failure) };
                    RT_IO_ERROR
                }
            }
        }))
        .unwrap_or(RT_PANICKED);
    }
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |_, object, cx| match child(object) {
                // The wait future keeps no state of its own: the child does.
                Ok(child) => Box::pin(child.child.wait()).as_mut().poll(cx),
                Err(failure) => Poll::Ready(Err(failure)),
            },
            done,
        )
    }
}

pub(crate) unsafe extern "C" fn host_io_kill(
    host: *const c_void,
    id: u64,
    error: *mut RtIoError,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        let host = unsafe { host_ref(host) };
        let Some(entry) = host.io_entry(id) else {
            return RT_CLOSED;
        };
        let _runtime = host.runtime.enter();
        let mut state = lock(&entry.state);
        let State::Open(object) = &mut *state else {
            return RT_INVALID;
        };
        match child(object).and_then(|child| child.child.start_kill()) {
            Ok(()) => RT_READY,
            Err(failure) => {
                unsafe { write_error(error, &failure) };
                RT_IO_ERROR
            }
        }
    }))
    .unwrap_or(RT_PANICKED)
}

pub(crate) unsafe extern "C" fn host_io_close(host: *const c_void, id: u64) {
    let _ = catch_unwind(|| {
        let host = unsafe { host_ref(host) };
        let released = lock(&host.io).remove(&id);
        drop(released);
    });
}
