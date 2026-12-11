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
use super::{IdentityPolicy, IpcEndpoint, IpcTransportError, LocalIpcStream, StreamInner};
use std::future::{Ready, ready};
use std::io;
use std::os::windows::io::AsHandle as _;
use switchy_async::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};

pub(super) fn connect(
    endpoint: &IpcEndpoint,
    peer: IdentityPolicy,
) -> Ready<Result<LocalIpcStream, IpcTransportError>> {
    ready(connect_now(endpoint, peer))
}

fn connect_now(
    endpoint: &IpcEndpoint,
    peer: IdentityPolicy,
) -> Result<LocalIpcStream, IpcTransportError> {
    if peer != IdentityPolicy::EffectiveUser {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Unix peer policy on non-Unix platform",
        )
        .into());
    }
    if let IpcEndpoint::WindowsNamedPipe(pipe_name) = endpoint {
        let stream = ClientOptions::new().open(pipe_name)?;
        bmux_named_pipe::verify_owned_by_current_user(stream.as_handle())?;
        return Ok(LocalIpcStream {
            inner: StreamInner::WindowsClient(stream),
        });
    }
    Err(IpcTransportError::UnsupportedEndpoint)
}

/// Create an instance of `pipe_name` that only the current user may open.
/// `first` claims the name: it fails if any instance already exists.
pub(super) fn create_server(pipe_name: &str, first: bool) -> io::Result<NamedPipeServer> {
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
        assert!(matches!(stream.inner, StreamInner::WindowsClient(_)));
    }
}
