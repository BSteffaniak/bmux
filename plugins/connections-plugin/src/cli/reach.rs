//! Finds the host a user names, and opens a stream to what runs commands
//! there ([`bmux_remote_transport::command`]).
//!
//! A paired host is asked through the local server when one runs: its
//! connection stays, so only the first command waits for one. Any other host
//! is reached by its source's program, which runs bmux there.
use super::status::running_server;
use crate::commands::{self, Facts};
use crate::connector::SavedHostConnector;
use crate::hosts::SAVED;
use crate::tunnels;
use bmux_connections_plugin_api::forward_tunnels::{self, TunnelError};
use bmux_connections_plugin_api::host_types::{HostError, HostProgram, HostReach};
use bmux_connections_plugin_api::hosts_state;
use bmux_plugin_sdk::rt;
use bmux_plugin_sdk::rt::io::Duplex;
use bmux_plugin_sdk::rt::process::{ChildStderr, Command, Stdio};
use bmux_remote_transport::command::{self, About, records::Caller};
use std::io;
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// The other end answers one request on it.
pub type Stream = Box<dyn Duplex>;

/// What the runner on a host reached by a program writes before it answers:
/// a login shell may write something of its own first.
pub const READY: &[u8] = b"\nbmux:command/1\n";
/// More than any login shell says.
const MAX_GREETING: usize = 256 * 1024;
/// Runs the host's own bmux, found as in the user's own shell.
const SERVE: &str = r#"exec "${SHELL:-sh}" -lc 'exec bmux remote serve-command'"#;
const SERVED_BUFFER: usize = 64 * 1024;

/// [`Unreached::why`] of a host whose bmux does not know what was asked.
pub const TOO_OLD: &str = "too-old";
/// Of a name that no host has.
const UNKNOWN: &str = "unknown-host";

/// Why a host can't be asked: `why` for programs, `message` for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreached {
    pub why: &'static str,
    pub message: String,
}

impl Unreached {
    fn new(why: &'static str, message: impl Into<String>) -> Self {
        Self {
            why,
            message: message.into(),
        }
    }
}

/// There is no better reason than that it did not work.
impl From<String> for Unreached {
    fn from(message: String) -> Self {
        Self::new("unreachable", message)
    }
}

/// A host, and how to open streams to it.
#[derive(Clone)]
pub struct Found {
    /// What [`Facts`] calls it.
    pub key: String,
    way: Way,
}

#[derive(Clone)]
enum Way {
    Saved(String),
    Through(HostProgram),
}

/// The user of this machine, and whoever has their account over SSH.
fn owner() -> Caller {
    Caller {
        principal: switchy_uuid::Uuid::nil(),
        key: String::new(),
        name: "this account".to_owned(),
        role: crate::trust::Role::Full,
    }
}

/// Answer the one request on `stream`, as this account.
pub async fn serve(paths: &bmux_config::ConfigPaths, stream: impl Duplex) {
    match commands::host(&paths.state_dir) {
        Ok(host) => host.serve(stream, &owner(), Ok(())).await,
        Err(reason) => command::host::unavailable(stream, reason).await,
    }
}

/// The host called `name`.
pub async fn find(paths: &bmux_config::ConfigPaths, name: &str) -> Result<Found, Unreached> {
    let connector = SavedHostConnector::new(paths.clone());
    let saved = |alias: &str| {
        connector
            .saved(alias)
            .map(|known| {
                known.map(|known| Found {
                    key: commands::key(Some(&known.host_key), SAVED, alias),
                    way: Way::Saved(alias.to_owned()),
                })
            })
            .map_err(|error| Unreached::from(format!("{error:#}")))
    };
    if let Some(found) = saved(name)? {
        return Ok(found);
    }
    if let Some(alias) = name
        .strip_prefix(SAVED)
        .and_then(|rest| rest.strip_prefix(':'))
        && let Some(found) = saved(alias)?
    {
        return Ok(found);
    }
    let Some(mut client) = running_server(paths).await else {
        return Err(Unreached::new(
            UNKNOWN,
            format!(
                "no paired host is named {name}; start bmux to use hosts that its plugins know"
            ),
        ));
    };
    match hosts_state::client::reach(&mut client, name.to_owned())
        .await
        .map_err(|error| format!("bmux can't tell which hosts it knows ({error})"))?
    {
        Ok(HostReach::Saved { alias }) => saved(&alias)?
            .ok_or_else(|| Unreached::new(UNKNOWN, format!("no host is named {name}"))),
        Ok(HostReach::Through { name, program }) => Ok(Found {
            key: name,
            way: Way::Through(program),
        }),
        Err(HostError::NotFound) => Err(Unreached::new(
            UNKNOWN,
            format!("no host is named {name}; see `bmux remote hosts`"),
        )),
        Err(HostError::Several { names }) => Err(Unreached::new(
            "ambiguous",
            format!("{name} is several hosts: {}", names.join(", ")),
        )),
        Err(HostError::Failed { reason }) => Err(reason.into()),
    }
}

impl Found {
    /// Remember what the host said of itself.
    pub fn learn(&self, paths: &bmux_config::ConfigPaths, about: &About) {
        let learned = Facts::open(&paths.state_dir).and_then(|facts| facts.learn(&self.key, about));
        if let Err(error) = learned {
            switchy_log::warn!(error = %error, "connections.host_facts.not_kept");
        }
    }

    /// A stream for one request.
    pub async fn open(&self, paths: &bmux_config::ConfigPaths) -> Result<Stream, Unreached> {
        match &self.way {
            Way::Saved(alias) => match open_saved(paths, alias).await {
                Ok(stream) => Ok(stream),
                Err(TunnelError::ThisMachine) => {
                    let (near, far) = switchy_async::io::duplex(SERVED_BUFFER);
                    let paths = paths.clone();
                    drop(rt::spawn_named("connections-command-here", async move {
                        serve(&paths, far).await;
                    }));
                    Ok(Box::new(near))
                }
                Err(TunnelError::HostNotFound) => Err(Unreached::new(
                    UNKNOWN,
                    format!("no saved host is named {alias}"),
                )),
                Err(TunnelError::NotFound | TunnelError::Forbidden) => Err(Unreached::new(
                    TOO_OLD,
                    format!(
                        "the bmux on {alias} is too old to run commands for other devices; update \
                         it there"
                    ),
                )),
                Err(TunnelError::Unreachable { reason } | TunnelError::Unavailable { reason }) => {
                    Err(reason.into())
                }
            },
            Way::Through(program) => through(program).await,
        }
    }
}

async fn open_saved(paths: &bmux_config::ConfigPaths, alias: &str) -> Result<Stream, TunnelError> {
    let Some(mut client) = running_server(paths).await else {
        let forwarded = tunnels::forwarded(paths, alias, command::TARGET).await?;
        return Ok(Box::new(forwarded.stream));
    };
    let unreachable = |error: String| TunnelError::Unreachable { reason: error };
    let tunnel =
        forward_tunnels::client::open(&mut client, alias.to_owned(), command::TARGET.to_owned())
            .await
            .map_err(|error| unreachable(error.to_string()))??;
    let stream = connect(&tunnel)
        .await
        .map_err(|error| unreachable(error.to_string()))?;
    Ok(Box::new(stream))
}

/// Take the stream the local server offers.
async fn connect(tunnel: &forward_tunnels::Tunnel) -> io::Result<rt::net::TcpStream> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid tunnel offer");
    let address: std::net::SocketAddr = tunnel.address.parse().map_err(|_| invalid())?;
    let token = (0..tunnel.token.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(tunnel.token.get(at..at + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(invalid)?;
    let mut stream = rt::net::TcpStream::connect(address).await?;
    stream.write_all(&token).await?;
    Ok(stream)
}

/// A stream to the bmux that `program` runs on its host.
async fn through(program: &HostProgram) -> Result<Stream, Unreached> {
    let mut command = Command::new(&program.program);
    // Of its own group: Ctrl-C is for the command there, and this carries it.
    command
        .args(&program.args)
        .arg(SERVE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(true)
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not run {}: {error}", program.program))?;
    let (Some(input), Some(mut output), Some(errors)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(format!("{} has no streams", program.program).into());
    };
    let said = rt::spawn_named("connections-host-errors", last_words(errors));
    if let Err(error) = greeting(&mut output).await {
        drop((input, output));
        let status = child.wait().await.ok().and_then(|status| status.code());
        return Err(explain(status, &said.await.unwrap_or_default(), &error));
    }
    let (near, far) = switchy_async::io::duplex(SERVED_BUFFER);
    drop(rt::spawn_named("connections-host-program", async move {
        let (mut requests, mut answers) = switchy_async::io::split(far);
        let (mut input, mut output) = (input, output);
        let asking = async move {
            let _ = switchy_async::io::copy(&mut requests, &mut input).await;
            // The program's input ends as it is dropped here.
        };
        let answering = async move {
            let _ = switchy_async::io::copy(&mut output, &mut answers).await;
            let _ = answers.shutdown().await;
        };
        switchy_async::join!(asking, answering);
        let _ = child.wait().await;
    }));
    Ok(Box::new(near))
}

/// Read what comes before [`READY`], and it.
async fn greeting(output: &mut (impl switchy_async::io::AsyncRead + Unpin)) -> io::Result<()> {
    let mut read = Vec::new();
    // By the byte: what follows is the answer's.
    while !read.ends_with(READY) {
        if read.len() == MAX_GREETING {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "its shell says too much",
            ));
        }
        read.push(output.read_u8().await?);
    }
    Ok(())
}

/// Why the bmux on a host did not answer, from how its program ended and what
/// it said last.
fn explain(status: Option<i32>, said: &str, error: &io::Error) -> Unreached {
    if status == Some(127) {
        return Unreached::new(
            "not-installed",
            "bmux is not installed there, or not on the PATH",
        );
    }
    if said.contains("unrecognized subcommand") {
        return Unreached::new(
            TOO_OLD,
            "the bmux there is too old to run commands; update it there",
        );
    }
    said.lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map_or_else(
            || format!("bmux did not start there ({error})"),
            |line| bmux_cli_output::printable_line(line).into_owned(),
        )
        .into()
}

/// The last of what a program says, read to its end.
async fn last_words(mut errors: ChildStderr) -> String {
    let mut kept = Vec::new();
    let mut chunk = [0; 4096];
    while let Ok(read @ 1..) = errors.read(&mut chunk).await {
        kept.extend_from_slice(&chunk[..read]);
        let excess = kept.len().saturating_sub(chunk.len());
        kept.drain(..excess);
    }
    String::from_utf8_lossy(&kept).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_that_does_not_answer_is_explained() {
        let ended = io::Error::from(io::ErrorKind::UnexpectedEof);
        let explain = |status, said| explain(Some(status), said, &ended);
        assert_eq!(explain(127, "sh: bmux: not found").why, "not-installed");
        let old = "error: unrecognized subcommand 'serve-command'\n\nFor more information, ...";
        assert_eq!(explain(2, old).why, TOO_OLD);
        let refused = "Warning: x\nme@big: Permission denied (publickey).\n\n";
        assert_eq!(
            explain(255, refused),
            Unreached::new("unreachable", "me@big: Permission denied (publickey).")
        );
        assert!(explain(1, "").message.contains("did not start"));
    }

    #[switchy_async::test]
    async fn a_greeting_is_skipped_up_to_the_answer() {
        let mut said = b"Welcome!\n\nbmux:command/\n".to_vec();
        said.extend_from_slice(READY);
        said.extend_from_slice(b"answer");
        let mut output = said.as_slice();
        greeting(&mut output).await.unwrap();
        assert_eq!(output, b"answer");

        let mut ended = &b"command not found\n"[..];
        assert!(greeting(&mut ended).await.is_err());
        let endless = vec![b'x'; MAX_GREETING + 1];
        assert!(greeting(&mut endless.as_slice()).await.is_err());
    }
}
