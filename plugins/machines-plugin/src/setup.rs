//! What a machine needs before bmux can connect to it: a running bmux with an
//! identity of its own that hosts remote access, and this device paired.
//!
//! Everything runs over the provider's own authenticated way in. Pairing
//! normally has a person compare a phrase on both sides; here this program
//! controls both ends, so it compares the phrases itself and approves only
//! equal ones. The link between them is a secret: it only ever travels over
//! the two processes' standard input and output.
use bmux_connections_plugin_api::pair_json::{DeviceLine, HostLine};
use bmux_machines_plugin_api::machine_types::Reach;
use bmux_plugin_sdk::rt;
use bmux_plugin_sdk::rt::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::time::Duration;
use switchy_async::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};

/// Preparing starts a server on the machine and pairing crosses the network.
const LIMIT: Duration = Duration::from_secs(180);

/// A bmux server is running, or the script says why not.
const SERVER: &str = r#"
if ! command -v bmux >/dev/null 2>&1; then echo '{"event":"not-installed"}'; exit 1; fi
bmux server status >/dev/null 2>&1 </dev/null || bmux server start --daemon >&2 </dev/null || exit 1
"#;

/// This machine is not known by an identity it was copied with. The host key
/// and the paired devices are part of a disk, so a copy would share them with
/// the original; the note of whose they are is copied too, and gives it away.
const IDENTITY: &str = r#"
notes="${XDG_STATE_HOME:-$HOME/.local/state}/bmux-machines"
if [ "$(cat "$notes/identity" 2>/dev/null)" != MACHINE ]; then
  bmux remote reset --yes >&2 </dev/null && mkdir -p "$notes" &&
    echo MACHINE >"$notes/identity" || exit 1
fi
"#;

const PAIR: &str = r"
bmux remote enable --yes >&2 </dev/null && exec bmux remote pair --json
";

/// Why a machine could not be prepared or paired with.
#[derive(Debug)]
pub enum SetupError {
    /// The machine has no `bmux` command.
    NotInstalled,
    /// The two sides showed different phrases, so something was between them.
    PhraseMismatch,
    /// The bmux on the machine gave up; its own message is already on stderr.
    Machine,
    /// The bmux on this computer gave up; its own message is on stderr.
    Device,
    TimedOut,
    Io {
        program: String,
        error: std::io::Error,
    },
}

impl std::error::Error for SetupError {}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled => f.write_str("bmux is not installed on it"),
            Self::PhraseMismatch => f.write_str(
                "the pairing phrases of the two sides differ, so something may be between them; nothing was approved",
            ),
            Self::Machine => f.write_str("bmux on the machine could not do it"),
            Self::Device => f.write_str("this computer could not pair with it"),
            Self::TimedOut => f.write_str("it did not answer in time"),
            Self::Io { program, error } => write!(f, "could not run {program}: {error}"),
        }
    }
}

/// A line the scripts themselves print, among those of `bmux remote pair`.
#[derive(PartialEq, Eq, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
enum ScriptLine {
    NotInstalled,
}

/// `word` as one shell word.
pub fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// The POSIX shell `script` in the environment of a login, where a user's own
/// installations are found. The login shell may be any, and shells disagree on
/// quoting, so it never sees the script itself.
pub fn login(script: &str) -> String {
    const RUN: &str =
        r#"exec sh -c 'script=$MACHINE_SCRIPT; unset MACHINE_SCRIPT; eval "$script"'"#;
    format!(
        "MACHINE_SCRIPT={}; export MACHINE_SCRIPT; exec \"${{SHELL:-sh}}\" -lc {}",
        quote(script),
        quote(RUN)
    )
}

/// Run `line` on the machine.
pub fn on_machine(reach: &Reach, line: &str) -> Command {
    let mut command = Command::new(&reach.program);
    command.args(&reach.args).arg(line);
    command
}

/// A process whose lines on standard output are answered on its standard input.
struct Side {
    child: Child,
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    program: String,
}

impl Side {
    fn spawn(mut command: Command) -> Result<Self, SetupError> {
        let program = command.get_program().to_string_lossy().into_owned();
        let io = |error| SetupError::Io {
            program: program.clone(),
            error,
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(io)?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io(std::io::Error::other("it has no pipes")));
        };
        Ok(Self {
            child,
            input,
            lines: BufReader::new(output).lines(),
            program,
        })
    }

    fn io(&self, error: std::io::Error) -> SetupError {
        SetupError::Io {
            program: self.program.clone(),
            error,
        }
    }

    async fn next_line(&mut self) -> Result<Option<String>, SetupError> {
        let line = self.lines.next_line().await;
        line.map_err(|error| self.io(error))
    }

    /// The next line that is a `T`, passing over what login shells print.
    async fn next<T: DeserializeOwned>(&mut self) -> Result<Option<T>, SetupError> {
        while let Some(line) = self.next_line().await? {
            if let Ok(line) = serde_json::from_str(&line) {
                return Ok(Some(line));
            }
        }
        Ok(None)
    }

    async fn answer(&mut self, line: &str) -> Result<(), SetupError> {
        let sent = async {
            self.input.write_all(line.as_bytes()).await?;
            self.input.write_all(b"\n").await?;
            self.input.flush().await
        }
        .await;
        sent.map_err(|error| self.io(error))
    }
}

async fn limited<T>(work: impl Future<Output = Result<T, SetupError>>) -> Result<T, SetupError> {
    rt::time::timeout(LIMIT, work)
        .await
        .unwrap_or(Err(SetupError::TimedOut))
}

/// Run a script made of the parts above that ends by itself.
async fn finish(reach: &Reach, script: &str) -> Result<(), SetupError> {
    limited(async {
        let mut side = Side::spawn(on_machine(reach, &login(script)))?;
        if side.next().await? == Some(ScriptLine::NotInstalled) {
            return Err(SetupError::NotInstalled);
        }
        let status = side.child.wait().await;
        if status.map_err(|error| side.io(error))?.success() {
            Ok(())
        } else {
            Err(SetupError::Machine)
        }
    })
    .await
}

fn identity(machine: &str) -> String {
    IDENTITY.replace("MACHINE", &quote(machine))
}

/// Start bmux on the machine unless it runs already.
pub async fn start_server(reach: &Reach) -> Result<(), SetupError> {
    finish(reach, SERVER).await
}

/// Give the machine an identity of its own unless it has one. `machine` names it
/// among all machines.
pub async fn own_identity(reach: &Reach, machine: &str) -> Result<(), SetupError> {
    finish(reach, &format!("{SERVER}{}", identity(machine))).await
}

/// Prepare the machine and pair this device with it. `machine` names it among all
/// machines, for one that may be a copy; a computer the user already had keeps
/// the identity and the paired devices it has. `device` is this computer's
/// `bmux connect --pair --json`. Returns the machine's host key.
pub async fn pair(
    reach: &Reach,
    machine: Option<&str>,
    device: Command,
) -> Result<String, SetupError> {
    limited(async {
        let identity = machine.map_or_default(identity);
        let script = format!("{SERVER}{identity}{PAIR}");
        let mut host = Side::spawn(on_machine(reach, &login(&script)))?;
        let link = loop {
            let line = host.next_line().await?.ok_or(SetupError::Machine)?;
            if matches!(serde_json::from_str(&line), Ok(ScriptLine::NotInstalled)) {
                return Err(SetupError::NotInstalled);
            }
            if let Ok(HostLine::Link { link }) = serde_json::from_str(&line) {
                break link;
            }
        };
        let mut device = Side::spawn(device)?;
        device.answer(&link).await?;
        let Some(DeviceLine::Phrase { phrase: shown }) = device.next().await? else {
            return Err(SetupError::Device);
        };
        let Some(HostLine::Request { phrase, .. }) = host.next().await? else {
            return Err(SetupError::Machine);
        };
        if phrase.is_empty() || phrase != shown {
            host.answer("no").await?;
            // Once it ends, the link no longer works.
            let _ = host.child.wait().await;
            return Err(SetupError::PhraseMismatch);
        }
        host.answer("yes").await?;
        let Some(HostLine::Paired { .. }) = host.next().await? else {
            return Err(SetupError::Machine);
        };
        let Some(DeviceLine::Paired { host_key, .. }) = device.next().await? else {
            return Err(SetupError::Device);
        };
        // It has saved the host; let it end by itself.
        let _ = device.child.wait().await;
        Ok(host_key)
    })
    .await
}

// They run real programs, which simulator builds have none of.
#[cfg(all(test, unix, not(feature = "simulator")))]
#[path = "setup_tests.rs"]
mod tests;
