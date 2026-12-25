//! Named pipes private to the current user ([`bmux_named_pipe`]).
//!
//! Every server instance is created with a protected DACL that grants only the
//! current user, so other accounts can neither connect nor add instances under
//! the name. A client checks the opened pipe's owner before speaking, so a pipe
//! another user created first under the predictable name is refused.
//!
//! Named-pipe client acquisition is an immediate operation in Tokio. Expose its
//! ready result as a future so the common async API need not fake a suspension,
//! spawn blocking work, or introduce a new busy-pipe retry policy.
use super::{IdentityPolicy, IpcEndpoint, IpcTransportError, UnixSecurityPolicy};
use std::future::{Ready, ready};
use std::io;
use std::os::windows::io::AsHandle as _;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};
use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};
use switchy_async::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};

#[derive(Debug)]
pub(super) struct Listener {
    pipe_name: String,
    // Keep an instance open from bind through drop so another listener
    // cannot claim first-instance ownership between accepts.
    pending: switchy_async::sync::Mutex<NamedPipeServer>,
}

impl Listener {
    pub(super) fn bind(
        endpoint: &IpcEndpoint,
        policy: UnixSecurityPolicy,
    ) -> Result<Self, IpcTransportError> {
        if policy != UnixSecurityPolicy::strict() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unix IPC policy on non-Unix platform",
            )
            .into());
        }
        let IpcEndpoint::WindowsNamedPipe(pipe_name) = endpoint else {
            return Err(IpcTransportError::UnsupportedEndpoint);
        };
        Ok(Self {
            pending: switchy_async::sync::Mutex::new(create_server(pipe_name, true)?),
            pipe_name: pipe_name.clone(),
        })
    }

    pub(super) async fn accept(&self) -> Result<Stream, IpcTransportError> {
        let mut pending = self.pending.lock().await;
        while let Err(error) = pending.connect().await {
            if error.raw_os_error() != Some(ERROR_NO_DATA) {
                return Err(error.into());
            }
            // The client left already: free its instance for the next one.
            pending.disconnect()?;
        }
        // Create the successor while the connected instance still
        // owns the name. On failure retain ownership and report it.
        let next = create_server(&self.pipe_name, false)?;
        Ok(Stream::Server(std::mem::replace(&mut *pending, next)))
    }
}

/// A client connected to the waiting instance and closed its end again.
const ERROR_NO_DATA: i32 = 232;

/// A connected pipe, by which end of it this is.
#[derive(Debug)]
pub(super) enum Stream {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_read(cx, buf),
            Self::Client(pipe) => Pin::new(pipe).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_write(cx, buf),
            Self::Client(pipe) => Pin::new(pipe).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_flush(cx),
            Self::Client(pipe) => Pin::new(pipe).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_shutdown(cx),
            Self::Client(pipe) => Pin::new(pipe).poll_shutdown(cx),
        }
    }
}

/// Halves for concurrent reading and writing; a named pipe has none of its own.
pub(super) type ReadHalf = switchy_async::io::ReadHalf<Stream>;
pub(super) type WriteHalf = switchy_async::io::WriteHalf<Stream>;

pub(super) fn split(stream: Stream) -> (ReadHalf, WriteHalf) {
    switchy_async::io::split(stream)
}

/// Windows identifies peers by the pipe's owner, never by uid.
pub(super) fn verify_peer_uid(_uid: u32, policy: IdentityPolicy) -> io::Result<()> {
    if policy == IdentityPolicy::Unrestricted {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "a Windows peer has no uid",
    ))
}

/// Windows has no modes to check: a pipe's own access list keeps it private.
pub(super) fn prepare_directory(
    path: &Path,
    _policy: UnixSecurityPolicy,
    _migrate: bool,
) -> io::Result<bool> {
    std::fs::create_dir_all(path)?;
    Ok(false)
}

pub(super) fn connect(
    endpoint: &IpcEndpoint,
    peer: IdentityPolicy,
) -> Ready<Result<Stream, IpcTransportError>> {
    ready(connect_now(endpoint, peer))
}

fn connect_now(endpoint: &IpcEndpoint, peer: IdentityPolicy) -> Result<Stream, IpcTransportError> {
    if peer != IdentityPolicy::EffectiveUser {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Unix peer policy on non-Unix platform",
        )
        .into());
    }
    let IpcEndpoint::WindowsNamedPipe(pipe_name) = endpoint else {
        return Err(IpcTransportError::UnsupportedEndpoint);
    };
    let stream = ClientOptions::new().open(pipe_name)?;
    bmux_named_pipe::verify_owned_by_current_user(stream.as_handle())?;
    Ok(Stream::Client(stream))
}

/// Create an instance of `pipe_name` that only the current user may open.
/// `first` claims the name: it fails if any instance already exists.
fn create_server(pipe_name: &str, first: bool) -> io::Result<NamedPipeServer> {
    bmux_named_pipe::with_private_attributes(|attributes| {
        // SAFETY: `attributes` and the descriptor it points to outlive the call.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(pipe_name, attributes)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[switchy_async::test]
    async fn unsupported_policy_is_rejected_before_open() {
        let endpoint =
            IpcEndpoint::WindowsNamedPipe(r"\\.\pipe\bmux-nonexistent-policy-test".into());
        let error = connect(&endpoint, IdentityPolicy::Unrestricted)
            .await
            .unwrap_err();
        assert!(
            matches!(error, IpcTransportError::Io(error) if error.kind() == io::ErrorKind::Unsupported)
        );
    }

    #[switchy_async::test]
    async fn the_server_admits_its_own_user() {
        let name = format!(
            r"\\.\pipe\bmux-private-test-{}",
            switchy_uuid::Uuid::new_v4()
        );
        let _server = create_server(&name, true).unwrap();
        assert!(create_server(&name, true).is_err(), "the name is claimed");
        let stream = connect_now(
            &IpcEndpoint::WindowsNamedPipe(name),
            IdentityPolicy::EffectiveUser,
        )
        .unwrap();
        assert!(matches!(stream, Stream::Client(_)));
    }
}
