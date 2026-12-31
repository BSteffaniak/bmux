//! Commands a device runs on a host: exact arguments, no shell in between,
//! standard input, output and error as bytes; or on a terminal there, which
//! stands in for the device's own.
//!
//! One stream carries one request. For a paired device it is a forwarded
//! stream ([`crate::transport::forward`]) to the target [`TARGET`], which the
//! host answers itself, so a command shares the connection of everything else
//! the device does there, and moves between routes with it. Nothing in here
//! depends on that: any [`Duplex`](bmux_plugin_runtime::rt::io::Duplex) stream
//! will do ([`host::serve`], [`client`]).
//!
//! ```text
//! frame           kind (1) | length (u32 BE) | payload
//!
//! device -> host  ASK        Ask, as JSON: always first, once
//! host -> device  ANSWER     Answer, as JSON: once
//!
//! Only after Ask::Run or Ask::Terminal was answered Answer::Started:
//! device -> host  INPUT      bytes for the command's input, within the credit
//!                 INPUT_END  the input ends
//!                 STOP       Stop, as JSON: end the command and all it started
//! host -> device  CREDIT     u32 BE: that much more input is welcome
//!                 OUTPUT     bytes the command wrote to its output
//!                 ERROR      bytes the command wrote to its error output
//!                 END        Ending, as JSON: always last, once
//!
//! Only on a terminal:
//! device -> host  RESIZE     columns, rows (u16 BE each)
//!                 CREDIT     u32 BE: that much more output is welcome
//!                 PING       empty: is the host still there?
//! host -> device  PONG       empty: it is
//! ```
//!
//! **Back pressure.** The device sends [`INPUT_WINDOW`] bytes of input and then
//! as many more as the host credits, which it does as the command reads them.
//! So a command that reads nothing never keeps a [`Stop`] from being heard.
//! Output waits for the stream, and the command for its output.
//!
//! On a terminal the host sends no more than [`OUTPUT_WINDOW`] bytes of output
//! that the device did not show yet. So what is on the way when somebody types
//! Ctrl-C is little, and the device can always read on: a [`PONG`](wire) and
//! the end are never behind output that waits for a slow terminal.
//!
//! **Terminals.** Input is what is typed, and the terminal there makes signals
//! of it. Output and errors are one stream, sent as output. The end of the
//! input means nothing: a terminal's has none. The command ends when its first
//! process does, as in a terminal's window. The system hangs up on what it left
//! in the foreground; jobs in the background stay, without a terminal. A host that
//! knows no terminals refuses [`Ask::Terminal`] as it does all it can't read
//! ([`Why::Invalid`]), and [`About::terminal`] says it before.
//!
//! **Endings.** Only [`END`](wire) says how a command ended. A stream that ends
//! without it is a lost connection: the command may have started, may still
//! run, or may have ended. The host then ends it as if told to stop, and what
//! became of it can be asked by the command's id ([`Ask::Outcome`]).
//!
//! **Ending a command** reaches its whole process group: the signal asked for,
//! then, after [`host::GRACE`], `SIGKILL`. A command that ends by itself leaves
//! what it started running, as in a shell. When the host's bmux is killed, a
//! guard ends its commands' groups. On a terminal the signal reaches the group in
//! the foreground too, and a lost connection hangs up instead of asking to
//! terminate: a shell heeds only that.
//!
//! After [`END`](wire) the host reads on, and drops what it reads, until the
//! device closes the stream.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub mod client;
mod halves;
pub mod host;
pub mod records;
mod terminal;
pub mod wire;

// Not in simulator builds: its tests run real programs (`cargo sim remote` runs this code there).
#[cfg(all(test, not(feature = "simulator")))]
mod tests;

/// The forward target a host answers itself. An application's name (a DNS
/// label) can't be this.
pub const TARGET: &str = "bmux:command/1";

/// Input a device may send before the host credits more.
pub const INPUT_WINDOW: usize = 256 * 1024;

/// Output a host may send to a terminal before the device credits more.
pub const OUTPUT_WINDOW: usize = 256 * 1024;

/// Longest id of a command.
pub const MAX_ID: usize = 64;

/// What a stream is for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "ask")]
pub enum Ask {
    /// Run a command.
    Run(Run),
    /// Run a command on a terminal of its own there.
    Terminal { run: Run, terminal: Terminal },
    /// What became of the command this device ran as `id`.
    Outcome { id: String },
    /// The host itself.
    About,
}

/// A command to run.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Run {
    /// Chosen by the device, for [`Ask::Outcome`]: 1 to [`MAX_ID`] ASCII
    /// letters, digits, `-`, `_` and `.`. One that this device used before is
    /// refused, so asking twice never runs a command twice.
    pub id: String,
    /// The program and its arguments.
    pub command: Vec<String>,
    /// Where it runs: the home directory unless set, and relative to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    /// Variables added to those of the host's bmux.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environment: BTreeMap<String, String>,
}

/// Arguments and variables may be secrets: only the id is shown.
impl std::fmt::Debug for Run {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Run")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// The device's terminal, which the one on the host stands in for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Terminal {
    pub size: Size,
    /// Its kind, as `TERM` names it. A host that does not know that kind says
    /// `xterm-256color` to the command instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// What else programs look at to know it, such as `COLORTERM`. The host
    /// forgets what its own bmux says of such: that is another terminal.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environment: BTreeMap<String, String>,
}

/// A terminal's size in cells. One that says 0 is taken for 80 by 24.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Size {
    pub columns: u16,
    pub rows: u16,
}

/// The host's answer to an [`Ask`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "answer")]
pub enum Answer {
    /// The command runs, on this host.
    Started(About),
    /// It does not, and never did.
    Refused(Refused),
    /// `None`: this device ran nothing by that id, or so long ago that it is
    /// forgotten.
    Outcome {
        outcome: Option<Outcome>,
    },
    About(About),
}

/// Why a command was not started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Refused {
    pub why: Why,
    /// For people; the host's words.
    pub message: String,
}

impl Refused {
    pub(crate) fn new(why: Why, message: impl Into<String>) -> Self {
        Self {
            why,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Why {
    /// This device may not run commands on the host.
    NotAllowed,
    /// The host lets no device run commands.
    TurnedOff,
    /// This device already ran a command by that id.
    IdUsed,
    /// The host has no such program.
    NoProgram,
    /// The program could not be started.
    NotStarted,
    /// The host can't keep its record of commands, so it runs none.
    Unavailable,
    /// The request makes no sense to the host.
    Invalid,
    /// A reason this bmux does not know.
    #[serde(other)]
    Other,
}

/// Ask that a running command ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stop {
    Interrupt,
    Terminate,
    Hangup,
    /// Now, without grace.
    Kill,
}

/// How a command ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "how")]
pub enum Ending {
    /// By itself, with this code.
    Exited { code: i32 },
    /// By this signal (Unix).
    Signalled { signal: i32 },
    /// Nobody saw how, so it may still run: the host's bmux was killed first, or
    /// may not signal the command (another user's, as with `sudo`). What a killed
    /// bmux ran is ended where that is possible, which nobody is left to tell.
    Unknown,
}

/// Why the host ended a command that had not ended by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stopped {
    /// The device asked for it.
    Asked,
    /// The connection to the device was lost.
    ConnectionLost,
    #[serde(other)]
    Other,
}

/// What became of a command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Outcome {
    /// Unix seconds.
    pub started_at: u64,
    /// Unix seconds; `None` while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    /// `None` while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ending: Option<Ending>,
    /// The host was ending it, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<Stopped>,
}

/// What a program wants to know of a host before it runs something there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct About {
    /// As Rust names it: `linux`, `macos`, `windows`.
    pub system: String,
    /// As Rust names it: `x86_64`, `aarch64`.
    pub processor: String,
    /// The version of its bmux.
    pub version: String,
    /// Whether the asking device may run commands now.
    pub may_run: bool,
    /// Whether the host knows [`Ask::Terminal`]: an older one does not.
    #[serde(default)]
    pub terminal: bool,
    /// The asking device's role there now, as `bmux remote role` names it. An
    /// older host does not say, nor one that keeps no record of commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// Whether `id` can name a command.
#[must_use]
pub fn valid_id(id: &str) -> bool {
    (1..=MAX_ID).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}
