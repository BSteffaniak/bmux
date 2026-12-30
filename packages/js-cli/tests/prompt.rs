//! The prompt in a terminal: completion, the search in the history, and colours.
#![cfg(unix)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files of tests.

use std::time::{Duration, Instant};

use bmux_pty::{PtyCommand, PtyEvent, PtyProcess, PtySize};
use bmux_test_tmp::FixtureDir;

const OWN: &str = env!("CARGO_BIN_EXE_bmux-js");
/// Nothing takes that long, not even on a busy machine.
const MOST: Duration = Duration::from_secs(60);

struct Prompt {
    child: PtyProcess,
    /// What came since the last look.
    out: String,
    _dir: FixtureDir,
}

impl Prompt {
    /// With these lines in the history, the oldest first.
    fn open(name: &str, history: &[&str], variables: &[(&str, &str)]) -> Self {
        let dir = FixtureDir::create(&format!("js-prompt-{}-{name}", std::process::id())).unwrap();
        let file = dir.path().join("history");
        let mut command = PtyCommand::new(OWN)
            .env_remove("NO_COLOR")
            .env_remove("FORCE_COLOR")
            .env_remove("NODE_DISABLE_COLORS")
            .env("HOME", dir.path())
            .env("TERM", "xterm-256color")
            .env("BMUX_JS_HISTORY", &file)
            .current_dir(dir.path());
        for (name, value) in variables {
            command = command.env(name, value);
        }
        let mut prompt = Self {
            child: command.spawn(PtySize::new(80, 24)).unwrap(),
            out: String::new(),
            _dir: dir,
        };
        prompt.until("Ctrl-D leaves");
        prompt.is_ready();
        for input in history {
            prompt.keys(&format!("{input}\r"));
            prompt.until("undefined");
            prompt.is_ready();
        }
        prompt
    }

    fn keys(&self, keys: &str) {
        self.child.writer().unwrap().write(keys.as_bytes()).unwrap();
    }

    /// Waits until it reads keys itself, which it tells the terminal then. Before, the terminal
    /// keeps some, such as Ctrl-R, for the editing of its own.
    fn is_ready(&mut self) {
        self.until("\x1b[?2004h");
    }

    /// What it prints up to `end`, and that.
    fn until(&mut self, end: &str) -> String {
        let last = Instant::now() + MOST;
        loop {
            if let Some(at) = self.out.find(end) {
                let rest = self.out.split_off(at + end.len());
                return std::mem::replace(&mut self.out, rest);
            }
            let left = last.saturating_duration_since(Instant::now());
            match self.child.next_event_timeout(left) {
                Some(PtyEvent::Output(bytes)) => self.out += &String::from_utf8_lossy(&bytes),
                other => panic!("{other:?}, no {end:?}: {:?}", self.out),
            }
        }
    }
}

#[test]
fn tab_completes_names() {
    let mut prompt = Prompt::open(
        "tab",
        &["const one = { alpha: 'A' + 1, alps: 'B' + 2 }"],
        &[],
    );
    prompt.keys("one.a\t");
    // As far as both go, and then both.
    prompt.keys("\t");
    prompt.until("alpha  alps");
    prompt.keys("h\t\r");
    prompt.until("A1");
}

#[test]
fn ctrl_r_searches_the_history() {
    let history = ["var first = 'fi' + 'rst1'", "void 'second'"];
    let mut prompt = Prompt::open("search", &history, &[]);
    prompt.keys("\x12");
    prompt.until("search:");
    prompt.keys("fir");
    prompt.until("first");
    // It is an input as any other then.
    prompt.keys("\x05; first + 9\r");
    prompt.until("first19");
}

#[test]
fn values_have_colours_unless_the_person_wants_none() {
    let mut prompt = Prompt::open("colours", &[], &[]);
    prompt.keys("['it' + 1, 40 + 2]\r");
    prompt.until("\x1b[32m'it1'\x1b[39m, \x1b[33m42\x1b[39m");
    // What a value holds is no colour.
    prompt.keys("'\\x1b[31m' + 'red'\r");
    prompt.until("'\\x1B[31mred'");
    for variable in [("NO_COLOR", "1"), ("TERM", "dumb")] {
        let mut prompt = Prompt::open(variable.0, &[], &[variable]);
        prompt.keys("['it' + 1, 40 + 2]\r");
        prompt.until("[ 'it1', 42 ]");
    }
}
