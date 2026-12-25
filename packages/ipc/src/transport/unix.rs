//! Unix sockets with authenticated peers, in directories the policy allows.
use super::{IdentityPolicy, IpcEndpoint, IpcTransportError, UnixSecurityPolicy, unix_security};
use std::io;
use std::path::Path;
use switchy_async::net::UnixListener;

pub(super) use switchy_async::net::{
    UnixStream as Stream,
    unix::{OwnedReadHalf as ReadHalf, OwnedWriteHalf as WriteHalf},
};
pub(super) use unix_security::{
    prepare_directory, prepare_parent_with_policy as prepare_parent,
    verify_peer_uid_with_policy as verify_peer_uid,
};

/// Two handles to one socket, which read and write it without a lock between them. Dropping the
/// write half ends the peer's reads, whether or not the read half lives on.
pub(super) fn split(stream: Stream) -> (ReadHalf, WriteHalf) {
    stream.into_split()
}

#[derive(Debug)]
pub(super) struct Listener {
    socket: UnixListener,
    peer: IdentityPolicy,
}

impl Listener {
    pub(super) fn bind(
        endpoint: &IpcEndpoint,
        policy: UnixSecurityPolicy,
    ) -> Result<Self, IpcTransportError> {
        let IpcEndpoint::UnixSocket(path) = endpoint else {
            return Err(IpcTransportError::UnsupportedEndpoint);
        };
        prepare_parent(path, policy)?;
        // A path too long for sun_path binds through its alias; the socket
        // itself is created at `path`.
        let socket = UnixListener::bind(bmux_socket_path::address(path)?)?;
        // The validated private parent prevents access before chmod.
        // Never change the process-wide umask in a multithreaded host.
        set_mode(path, policy.socket_mode)?;
        Ok(Self {
            socket,
            peer: policy.peer,
        })
    }

    pub(super) async fn accept(&self) -> Result<Stream, IpcTransportError> {
        let (stream, _) = self.socket.accept().await?;
        unix_security::verify_peer_with_policy(&stream, self.peer)?;
        Ok(stream)
    }

    #[cfg(test)]
    pub(super) const fn socket(&self) -> &UnixListener {
        &self.socket
    }
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

pub(super) async fn connect(
    endpoint: &IpcEndpoint,
    peer: IdentityPolicy,
) -> Result<Stream, IpcTransportError> {
    let IpcEndpoint::UnixSocket(path) = endpoint else {
        return Err(IpcTransportError::UnsupportedEndpoint);
    };
    let stream = Stream::connect(bmux_socket_path::address(path)?).await?;
    unix_security::verify_peer_with_policy(&stream, peer)?;
    Ok(stream)
}
