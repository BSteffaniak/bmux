//! Commands a device runs on the host, and what really became of them there.

use std::collections::BTreeMap;
use std::time::Duration;

use bmux_remote_transport::command::{Ending, Outcome, Refused, Stop};
use switchy_pty::simulator::{self, Process, ProcessState};
use switchy_thread::sync::{Arc, Mutex, PoisonError};

/// The program commands run: `work ID LINES CODE`.
pub const PROGRAM: &str = "work";
/// What it starts, and never waits for.
const HELPER: &str = "helper";

/// What one command did, seen from the host's machine.
#[derive(Clone, Debug, Default)]
pub struct Work {
    pub starts: usize,
    /// It came to its own end, with this code.
    pub finished: Option<i32>,
}

/// Every command that ran, by its id.
#[derive(Clone, Default)]
pub struct Ledger(Arc<Mutex<BTreeMap<String, Work>>>);

impl Ledger {
    pub fn of(&self, id: &str) -> Work {
        self.with(|works| works.get(id).cloned().unwrap_or_default())
    }

    fn with<R>(&self, f: impl FnOnce(&mut BTreeMap<String, Work>) -> R) -> R {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Install the programs that keep it.
    pub fn install(&self) {
        let ledger = self.clone();
        simulator::register_program(PROGRAM, move |process| ledger.work(process));
        simulator::register_program(HELPER, |process| {
            process.sleep(Duration::from_hours(1));
            0
        });
        // The shell that guards a command: it ends the group it was told once
        // its input ends, which is when nobody is left to do that.
        simulator::register_program("sh", |process| {
            let (mut told, mut buffer) = (Vec::new(), [0; 32]);
            while let Ok(read @ 1..) = process.read(&mut buffer) {
                told.extend_from_slice(&buffer[..read]);
            }
            let group = String::from_utf8_lossy(&told).trim().parse();
            group.map_or(0, |group| {
                i32::from(switchy_pty::signal_group(group, switchy_pty::Signal::Kill).is_err())
            })
        });
    }

    /// Works for a while, writes what [`output`] says, and ends with its code.
    fn work(&self, process: &mut Process) -> i32 {
        let args = process.args().to_vec();
        let argument = |at: usize| args.get(at).cloned().unwrap_or_default();
        let (id, lines) = (argument(1), argument(2).parse().unwrap_or(0));
        let code = argument(3).parse().unwrap_or(1);
        self.with(|works| works.entry(id.clone()).or_default().starts += 1);
        // Without process groups (Windows) nobody ends what a command leaves.
        let helper = groups()
            .then(|| process.spawn(&[HELPER], false).ok())
            .flatten();
        for line in 0..lines {
            process.sleep(Duration::from_millis(200));
            if process.write(written(&id, line).as_bytes()).is_err() {
                return 1;
            }
        }
        // A command that ends by itself cleans up after itself.
        if let Some(helper) = helper {
            let _ = simulator::signal_process(helper, switchy_pty::Signal::Kill);
        }
        self.with(|works| works.entry(id).or_default().finished = Some(code));
        code
    }
}

/// Whether the host ends all that a command started, not only the command.
fn groups() -> bool {
    switchy_pty::behavior().process_groups
}

/// Whether `ending` is what a stop makes of a command.
pub fn is_stopped(ending: Ending) -> bool {
    match ending {
        Ending::Signalled { .. } => true,
        // What Windows has instead of a signal.
        Ending::Exited { code } => code == 1 && !groups(),
        Ending::Unknown => false,
    }
}

fn written(id: &str, line: usize) -> String {
    format!("{id}/{line}\n")
}

/// Whether `seen` is all that the program writes. A terminal turns its ends of
/// lines into its own, and a Windows console draws what it shows anew.
pub fn is_whole(seen: &[u8], id: &str, lines: usize, terminal: bool) -> bool {
    let output: String = (0..lines).map(|line| written(id, line)).collect();
    if !terminal {
        return seen == output.as_bytes();
    }
    if !groups() {
        let seen = String::from_utf8_lossy(seen);
        return (0..lines).all(|line| seen.contains(written(id, line).trim_end()));
    }
    seen == output.replace('\n', "\r\n").as_bytes()
}

/// Which of the commands' processes still run.
pub fn running() -> Vec<String> {
    simulator::snapshot()
        .processes
        .into_iter()
        .filter(|process| process.state == ProcessState::Running)
        .map(|process| process.program)
        .filter(|program| program == PROGRAM || program == HELPER)
        .collect()
}

/// How a device leaves a command before it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leave {
    /// It does not.
    Stays,
    /// It asks that it ends.
    Stops(Stop),
    /// Its bmux ends.
    Goes,
}

/// What a device learned of a command it wanted to run.
#[derive(Debug)]
pub enum Learned {
    /// It never was asked for: the host was not reached.
    Unreached(String),
    Refused(Refused),
    Ended {
        ending: Ending,
        output: Vec<u8>,
    },
    /// The device left, or the connection was lost: only the host knows.
    Lost(String),
}

impl std::fmt::Display for Learned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreached(why) => write!(f, "not reached: {why}"),
            Self::Refused(why) => write!(f, "refused: {why}"),
            Self::Ended { ending, output } => {
                write!(f, "{ending:?} after {} bytes", output.len())
            }
            Self::Lost(why) => write!(f, "lost: {why}"),
        }
    }
}

/// What an `outcome` says that the machine contradicts, if anything.
pub fn contradiction(work: &Work, outcome: Option<&Outcome>) -> Option<String> {
    let ending = outcome.map(|outcome| outcome.ending);
    let wrong = match ending {
        // The host remembers before it starts anything.
        None => work.starts > 0,
        Some(Some(ending @ Ending::Exited { code })) => {
            work.finished != Some(code)
                && !(is_stopped(ending) && outcome.is_some_and(|outcome| outcome.stopped.is_some()))
        }
        Some(Some(Ending::Signalled { .. } | Ending::Unknown) | None) => false,
    };
    wrong.then(|| format!("the host says {outcome:?}, and it was {work:?}"))
}
