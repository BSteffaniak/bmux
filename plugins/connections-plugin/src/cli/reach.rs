//! Finds the host a user names, and opens a stream to what runs commands
//! there ([`bmux_remote_transport::command`]).
//!
//! A paired host is asked through the local server when one runs: its
//! connection stays, so only the first command waits for one. A server of an
//! older bmux may not know how, and one that hangs says nothing; this process
//! then dials the host itself, as without a server. Any other host is reached by its source's program, which
//! runs bmux there.
use super::status::running_server;
use crate::commands::{self, Facts};
use crate::connector::SavedHostConnector;
use crate::hosts::SAVED;
use crate::known_hosts::KnownHost;
use crate::tunnels;
use bmux_connections_plugin_api::forward_tunnels::{self, Tunnel, TunnelError};
use bmux_connections_plugin_api::host_types::{HostError, HostProgram, HostReach};
use bmux_connections_plugin_api::{hosts_state, pinned_tunnels};
use bmux_plugin_sdk::TypedDispatchClient;
use bmux_plugin_sdk::rt;
use bmux_plugin_sdk::rt::io::Duplex;
use bmux_plugin_sdk::rt::process::{ChildStderr, Command, Stdio};
use bmux_remote_transport::command::{self, About, records::Caller};
use std::io;
use std::time::Duration;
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
/// Of a host that has another key than it was asked for by.
const OTHER: &str = "other-host";
/// Of a host asked for by a key that has none bmux knows.
const NO_KEY: &str = "no-key";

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
    Saved {
        alias: String,
        /// The only computer this may be, if the user said which.
        key: Option<String>,
    },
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

/// `word` as a host's key, which `remote hosts --json` writes as 64 hexadecimal
/// digits. Such a word never means a name: a host suggests its own, and could
/// take another's key for it.
pub fn as_key(word: &str) -> Option<String> {
    (word.len() == 64 && word.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| word.to_ascii_lowercase())
}

fn other(name: &str) -> Unreached {
    Unreached::new(
        OTHER,
        format!("{name} is not the computer with that key; nothing was sent to it"),
    )
}

/// The saved host `alias`, if it has the key it was asked for by, if any.
fn saved_as(alias: &str, known: &KnownHost, key: Option<&str>) -> Result<Found, Unreached> {
    if key.is_some_and(|key| key != known.host_key) {
        return Err(other(alias));
    }
    Ok(Found {
        key: commands::key(Some(&known.host_key), SAVED, alias),
        way: Way::Saved {
            alias: alias.to_owned(),
            key: key.map(ToOwned::to_owned),
        },
    })
}

/// The host that `name` means: its name, or its key. With a `key` too it must be
/// the computer that has it; no other is asked anything.
pub async fn find(
    paths: &bmux_config::ConfigPaths,
    name: &str,
    key: Option<&str>,
) -> Result<Found, Unreached> {
    let connector = SavedHostConnector::new(paths.clone());
    let unreadable = |error: bmux_error::Error| Unreached::from(format!("{error:#}"));
    if let Some(named) = as_key(name) {
        if key.is_some_and(|key| key != named) {
            return Err(other(name));
        }
        let hosts = connector.saved_hosts().map_err(unreadable)?;
        let alias = hosts.into_iter().find(|host| host.host_key == named);
        let alias = alias.ok_or_else(|| {
            Unreached::new(
                UNKNOWN,
                "no paired host has that key; see `bmux remote hosts`",
            )
        })?;
        return Ok(Found {
            key: commands::key(Some(&named), SAVED, &alias.alias),
            way: Way::Saved {
                alias: alias.alias,
                key: Some(named),
            },
        });
    }
    let saved = |alias: &str| {
        let known = connector.saved(alias).map_err(unreadable)?;
        known.map(|known| saved_as(alias, &known, key)).transpose()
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
        // `ssh` checks the computer itself, by keys that are its own business.
        Ok(HostReach::Through { .. }) if key.is_some() => Err(Unreached::new(
            NO_KEY,
            format!(
                "{name} is not a paired host, so bmux knows no key of it and can't tell whether it \
                 is the computer with that key; nothing was sent to it"
            ),
        )),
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
            Way::Saved { alias, key } => match open_saved(paths, alias, key.as_deref()).await {
                Ok(stream) => Ok(stream),
                Err(TunnelError::ThisMachine) => {
                    let (near, far) = switchy_async::io::duplex(SERVED_BUFFER);
                    let paths = paths.clone();
                    drop(rt::spawn_named("connections-command-here", async move {
                        serve(&paths, far).await;
                    }));
                    Ok(Box::new(near))
                }
                // It meant that computer a moment ago.
                Err(TunnelError::HostNotFound) if key.is_some() => Err(other(alias)),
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

async fn open_saved(
    paths: &bmux_config::ConfigPaths,
    alias: &str,
    key: Option<&str>,
) -> Result<Stream, TunnelError> {
    let offered = match rt::time::timeout(SERVER_WAIT, running_server(paths)).await {
        Ok(Some(mut client)) => offered(&mut client, alias, key).await?,
        Ok(None) | Err(_) => None,
    };
    let Some(tunnel) = offered else {
        let forwarded = tunnels::forwarded(paths, alias, key, command::TARGET).await?;
        return Ok(Box::new(forwarded.stream));
    };
    let stream = connect(&tunnel)
        .await
        .map_err(|error| TunnelError::Unreachable {
            reason: error.to_string(),
        })?;
    Ok(Box::new(stream))
}

/// How long a local server has to say that it is there. One that hangs is passed
/// over: it would only save the time to connect.
const SERVER_WAIT: Duration = Duration::from_secs(2);

/// Ask the local server for a stream to `alias`. Nothing when it is of a bmux
/// that does not know the question: servers outlive updates, and this process
/// can dial the host itself. With a `key` it does so by that key as well, so the
/// server is never asked for the name alone instead. Whatever the server does
/// answer counts, a refusal too.
async fn offered(
    client: &mut impl TypedDispatchClient,
    alias: &str,
    key: Option<&str>,
) -> Result<Option<Tunnel>, TunnelError> {
    let (host, target) = (alias.to_owned(), command::TARGET.to_owned());
    // The server looks the name up again, so it has to know the key too.
    let answer = if let Some(key) = key {
        pinned_tunnels::client::open(client, host, key.to_owned(), target).await
    } else {
        forward_tunnels::client::open(client, host, target).await
    };
    match answer {
        Ok(tunnel) => tunnel.map(Some),
        Err(error) if error.is_service_absent() => {
            switchy_log::debug!(error = %error, "connections.reach.older_server");
            Ok(None)
        }
        Err(error) => Err(TunnelError::Unreachable {
            reason: error.to_string(),
        }),
    }
}

/// Take the stream the local server offers.
async fn connect(tunnel: &Tunnel) -> io::Result<rt::net::TcpStream> {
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
    use crate::peer_trust::{PeerHost, ensure_saved_host};
    use switchy_fs::standard::temp_dir as tempdir;

    /// Hosts by name, each with the key of a seed.
    fn hosts(saved: &[(&str, u8)]) -> (tempdir::TempDir, bmux_config::ConfigPaths) {
        let root = tempdir::tempdir().unwrap();
        let at = |name| root.path().join(name);
        let paths = bmux_config::ConfigPaths::new(at("c"), at("r"), at("d"), at("s"));
        for (alias, seed) in saved {
            let peer = PeerHost {
                alias: (*alias).to_owned(),
                host_key: key(*seed),
                addrs: vec!["127.0.0.1:9".parse().unwrap()],
                relay: None,
            };
            ensure_saved_host(&paths.state_dir, peer).unwrap();
        }
        (root, paths)
    }

    fn key(seed: u8) -> String {
        rt::quic::SecretKey::from_bytes(&[seed; 32])
            .public()
            .to_string()
    }

    #[switchy_async::test]
    async fn a_key_means_one_computer_whatever_it_is_called() {
        // One calls itself by another's key.
        let (_root, paths) = hosts(&[("desk", 1), (&key(1), 2), ("lap", 3)]);
        let find = async |name: &str, key: Option<&str>| {
            find(&paths, name, key).await.map(|found| match found.way {
                Way::Saved { alias, key } => (alias, key),
                Way::Through(program) => panic!("{program:?}"),
            })
        };
        let desk = ("desk".to_owned(), Some(key(1)));
        assert_eq!(find(&key(1), None).await.unwrap(), desk);
        assert_eq!(find(&key(1).to_uppercase(), None).await.unwrap(), desk);
        assert_eq!(find("desk", Some(&key(1))).await.unwrap(), desk);
        assert_eq!(find("saved:desk", Some(&key(1))).await.unwrap(), desk);
        assert_eq!(find("desk", None).await.unwrap().1, None);

        let why = async |name: &str, key: Option<&str>| find(name, key).await.unwrap_err().why;
        assert_eq!(why("lap", Some(&key(1))).await, OTHER);
        assert_eq!(why(&key(1), Some(&key(3))).await, OTHER);
        for none in [key(4), "f".repeat(64)] {
            assert_eq!(why(&none, None).await, UNKNOWN);
        }
        assert_eq!(why("gone", Some(&key(1))).await, UNKNOWN);
    }

    #[switchy_async::test]
    async fn a_name_that_changed_its_meaning_meanwhile_is_not_dialed() {
        let (_root, paths) = hosts(&[("desk", 1)]);
        let found = find(&paths, "desk", Some(&key(1))).await.unwrap();
        crate::peer_trust::forget_saved_host(&paths.state_dir, "desk", &key(1)).unwrap();
        let peer = PeerHost {
            alias: "desk".to_owned(),
            host_key: key(2),
            addrs: vec!["127.0.0.1:9".parse().unwrap()],
            relay: None,
        };
        ensure_saved_host(&paths.state_dir, peer).unwrap();
        let refused = found.open(&paths).await.err().unwrap();
        assert_eq!(refused.why, OTHER, "{}", refused.message);
    }

    /// What a local server says to every question.
    struct Server(Result<Result<Tunnel, TunnelError>, (bmux_ipc::ErrorCode, &'static str)>);

    impl TypedDispatchClient for Server {
        fn invoke_service_raw(
            &mut self,
            _capability: &str,
            _kind: bmux_ipc::InvokeServiceKind,
            interface: &str,
            operation: &str,
            _payload: Vec<u8>,
        ) -> impl Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>> {
            assert_eq!(interface, "pinned-tunnels", "asked without the key");
            std::future::ready(match &self.0 {
                Ok(answer) => Ok(bmux_plugin_sdk::encode_service_message(answer).unwrap()),
                Err((code, said)) => Err(bmux_plugin_sdk::TypedDispatchClientError::server_code(
                    interface, operation, *code, *said,
                )),
            })
        }
    }

    #[switchy_async::test]
    async fn only_a_server_that_does_not_know_the_question_is_passed_over() {
        use bmux_ipc::ErrorCode;
        let ask = async |said| offered(&mut Server(said), "desk", Some(&key(1))).await;
        let older = "no provider for service capability='bmux.connections.invoke' \
                     kind='Command' interface='pinned-tunnels' operation='open'";
        assert_eq!(ask(Err((ErrorCode::NotFound, older))).await, Ok(None));

        // It knows the question, and its answer is no.
        for refusal in [
            TunnelError::HostNotFound,
            TunnelError::Forbidden,
            TunnelError::NotFound,
        ] {
            assert_eq!(ask(Ok(Err(refusal.clone()))).await, Err(refusal));
        }
        for (code, said) in [
            (ErrorCode::PermissionDenied, "only this account may"),
            (ErrorCode::NotFound, "no such host"),
            (ErrorCode::Internal, "it broke"),
        ] {
            let failed = ask(Err((code, said))).await;
            assert!(
                matches!(failed, Err(TunnelError::Unreachable { .. })),
                "{failed:?}"
            );
        }
        let tunnel = Tunnel {
            address: "127.0.0.1:9".to_owned(),
            token: "00".to_owned(),
            datagrams: false,
        };
        assert_eq!(ask(Ok(Ok(tunnel.clone()))).await, Ok(Some(tunnel)));
    }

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
