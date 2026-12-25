//! The local sockets and pipes of a simulation run (the `simulator` feature): either kind of
//! endpoint works on any host, and socket directories are the run's.
use super::{IdentityPolicy, IpcEndpoint, IpcTransportError, UnixSecurityPolicy};
use std::io;
use std::path::Path;
use switchy_fs::{
    Permissions,
    simulator::{current_filesystem, sync as files},
};
use switchy_local_socket::{Listener as Socket, Name};

pub(super) use switchy_local_socket::Stream;

/// Halves for concurrent reading and writing.
pub(super) type ReadHalf = switchy_async::io::ReadHalf<Stream>;
pub(super) type WriteHalf = switchy_async::io::WriteHalf<Stream>;

pub(super) fn split(stream: Stream) -> (ReadHalf, WriteHalf) {
    switchy_async::io::split(stream)
}

#[derive(Debug)]
pub(super) struct Listener {
    socket: Socket,
    /// Who may connect; `None` for a pipe, which its access list keeps private.
    peer: Option<IdentityPolicy>,
}

fn name(endpoint: &IpcEndpoint) -> Name {
    match endpoint {
        IpcEndpoint::UnixSocket(path) => Name::Path(path.clone()),
        IpcEndpoint::WindowsNamedPipe(name) => Name::Pipe(name.clone()),
    }
}

impl Listener {
    pub(super) fn bind(
        endpoint: &IpcEndpoint,
        policy: UnixSecurityPolicy,
    ) -> Result<Self, IpcTransportError> {
        let IpcEndpoint::UnixSocket(path) = endpoint else {
            return Ok(Self {
                socket: Socket::bind(&name(endpoint))?,
                peer: None,
            });
        };
        prepare_parent(path, policy)?;
        let socket = Socket::bind(&name(endpoint))?;
        files::set_permissions(path, Permissions::from_mode(policy.socket_mode))?;
        Ok(Self {
            socket,
            peer: Some(policy.peer),
        })
    }

    pub(super) async fn accept(&self) -> Result<Stream, IpcTransportError> {
        let stream = self.socket.accept().await?;
        if let Some(peer) = self.peer {
            verify_peer(&stream, peer)?;
        }
        Ok(stream)
    }
}

pub(super) async fn connect(
    endpoint: &IpcEndpoint,
    peer: IdentityPolicy,
) -> Result<Stream, IpcTransportError> {
    let stream = Stream::connect(&name(endpoint)).await?;
    if matches!(endpoint, IpcEndpoint::UnixSocket(_)) {
        verify_peer(&stream, peer)?;
    }
    Ok(stream)
}

fn denied(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, what)
}

/// Whether `uid` is who `policy` wants, in the run's current user's eyes.
fn is(uid: Option<u32>, policy: IdentityPolicy) -> bool {
    match policy {
        IdentityPolicy::EffectiveUser => uid == Some(current_filesystem().credentials().0),
        IdentityPolicy::User(expected) => uid == Some(expected),
        IdentityPolicy::Unrestricted => true,
    }
}

fn verify_peer(stream: &Stream, policy: IdentityPolicy) -> io::Result<()> {
    verify_peer_uid(stream.peer_uid()?, policy)
}

pub(super) fn verify_peer_uid(uid: u32, policy: IdentityPolicy) -> io::Result<()> {
    if is(Some(uid), policy) {
        Ok(())
    } else {
        Err(denied("local IPC peer is not the user the policy requires"))
    }
}

pub(super) fn prepare_parent(path: &Path, policy: UnixSecurityPolicy) -> io::Result<()> {
    policy.validate()?;
    let parent = path
        .parent()
        .ok_or_else(|| denied("an IPC socket needs a parent directory"))?;
    prepare_directory(parent, policy, false).map(|_| ())
}

/// What the native walk requires of the directory itself: its ancestors and their links are the
/// run's own, so only it is checked.
pub(super) fn prepare_directory(
    path: &Path,
    policy: UnixSecurityPolicy,
    migrate: bool,
) -> io::Result<bool> {
    if policy.create_parents {
        let mut missing: Vec<_> = path
            .ancestors()
            .take_while(|ancestor| !switchy_fs::simulator::exists(ancestor))
            .collect();
        while let Some(directory) = missing.pop() {
            match files::create_dir(directory) {
                Ok(()) => files::set_permissions(
                    directory,
                    Permissions::from_mode(policy.directory_mode),
                )?,
                // Another task made it first.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }
    let metadata = files::symlink_metadata(path)?;
    if !metadata.is_dir() || !is(metadata.uid(), policy.parent_owner) {
        return Err(denied("an IPC directory must be the user's own"));
    }
    let mode = metadata.mode();
    if migrate && mode & 0o077 != 0 {
        if mode & 0o700 != 0o700 || mode & 0o7022 != 0 {
            return Err(denied("an IPC directory others can write is not migrated"));
        }
        files::set_permissions(path, Permissions::from_mode(0o700))?;
        files::sync_directory(path)?;
        return Ok(true);
    }
    if policy
        .parent_mode
        .is_some_and(|required| mode & 0o777 != required)
    {
        return Err(denied("an IPC directory does not have the required mode"));
    }
    Ok(false)
}
