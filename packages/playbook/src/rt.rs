//! The async runtime the playbook engine runs on.
//!
//! The engine is linked into bmux and into the playbook plugin's dynamic
//! library, whose image has no runtime of its own. Timers, tasks, signals and
//! blocking input therefore go through plug-rt, which is the image's own
//! runtime everywhere but in a dynamic library. Nothing else in this crate
//! names a runtime API.
use std::time::Instant;

pub(crate) use bmux_plugin_sdk::rt::JoinHandle;
pub(crate) use bmux_plugin_sdk::rt::linked::spawn;
pub(crate) use bmux_plugin_sdk::rt::time::{sleep, timeout};

/// Wait for Ctrl-C. Where it cannot be listened for it is never seen, and ends
/// the program as it does any other.
pub(crate) async fn ctrl_c() {
    if let Err(error) = bmux_plugin_sdk::rt::signal::ctrl_c().await {
        switchy_log::warn!(%error, "cannot listen for Ctrl-C");
        std::future::pending::<()>().await;
    }
}

/// The runtime's instant for `deadline`.
fn at(deadline: Instant) -> bmux_plugin_sdk::rt::time::Instant {
    bmux_plugin_sdk::rt::time::Instant::now() + deadline.saturating_duration_since(Instant::now())
}

/// Sleep until `deadline`.
pub(crate) fn sleep_until(deadline: Instant) -> bmux_plugin_sdk::rt::time::Sleep {
    bmux_plugin_sdk::rt::time::sleep_until(at(deadline))
}

/// Give up on `future` at `deadline`.
pub(crate) fn timeout_at<F: IntoFuture>(
    deadline: Instant,
    future: F,
) -> bmux_plugin_sdk::rt::time::Timeout<F::IntoFuture> {
    bmux_plugin_sdk::rt::time::timeout_at(at(deadline), future)
}

/// The next line of standard input, `None` once it ended.
pub(crate) async fn stdin_line() -> std::io::Result<Option<String>> {
    bmux_plugin_sdk::rt::linked::spawn_blocking(|| {
        let mut line = String::new();
        let read = switchy_process::stdin().read_line(&mut line)?;
        Ok((read > 0).then_some(line))
    })
    .await
    .map_err(std::io::Error::other)?
}

/// A listener on an endpoint only this user can reach, for one client.
pub(crate) struct PrivateListener(Listening);

/// The one client of a [`PrivateListener`].
pub(crate) type PrivateStream = Box<dyn bmux_ipc::transport::AsyncReadWrite>;

enum Listening {
    #[cfg(unix)]
    Unix(bmux_plugin_sdk::rt::net::UnixListener),
    Pipe(bmux_plugin_sdk::rt::net::NamedPipeListener),
}

impl PrivateListener {
    /// Bind `endpoint`, held to the same rules as a bmux server's own
    /// ([`bmux_ipc::transport::LocalIpcListener::bind`]).
    pub(crate) fn bind(endpoint: &bmux_ipc::IpcEndpoint) -> bmux_error::Result<Self> {
        Ok(Self(match endpoint {
            #[cfg(unix)]
            bmux_ipc::IpcEndpoint::UnixSocket(path) => {
                use std::os::unix::fs::PermissionsExt as _;
                let policy = bmux_ipc::transport::UnixSecurityPolicy::strict();
                policy.prepare_parent(path)?;
                let listener = bmux_plugin_sdk::rt::net::UnixListener::bind(path)?;
                // The private parent keeps others out until the mode is set.
                std::fs::set_permissions(
                    path,
                    std::fs::Permissions::from_mode(policy.socket_mode),
                )?;
                Listening::Unix(listener)
            }
            #[cfg(not(unix))]
            bmux_ipc::IpcEndpoint::UnixSocket(_) => {
                bmux_error::bail!("Unix sockets need a Unix host")
            }
            bmux_ipc::IpcEndpoint::WindowsNamedPipe(name) => {
                Listening::Pipe(bmux_plugin_sdk::rt::net::NamedPipeListener::bind(name)?)
            }
        }))
    }

    /// Where a program that knows nothing of bmux's long socket paths connects: the
    /// path itself, or its short alias when the system's socket addresses cannot hold it.
    pub(crate) fn unix_address(&self) -> bmux_error::Result<std::path::PathBuf> {
        match &self.0 {
            #[cfg(unix)]
            Listening::Unix(listener) => listener
                .local_addr()?
                .ok_or_else(|| bmux_error::err!("the socket has no path")),
            Listening::Pipe(_) => bmux_error::bail!("a named pipe is no Unix socket"),
        }
    }

    /// The client, once one connects; a Unix peer of another user is refused.
    pub(crate) async fn accept(mut self) -> bmux_error::Result<PrivateStream> {
        match &mut self.0 {
            #[cfg(unix)]
            Listening::Unix(listener) => loop {
                let (stream, _) = listener.accept().await?;
                match stream.peer_uid() {
                    Ok(uid) => {
                        let owner = bmux_ipc::transport::IdentityPolicy::EffectiveUser;
                        bmux_ipc::transport::verify_peer_uid(uid, owner)?;
                        return Ok(Box::new(stream));
                    }
                    // A probe that already left is not this listener's client.
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotConnected
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) => {}
                    Err(error) => return Err(error.into()),
                }
            },
            Listening::Pipe(listener) => Ok(Box::new(listener.accept().await?)),
        }
    }
}
