//! The `ssh` command of the simulated machines, and what it runs at the other one.
//!
//! The shell scripts `bmux machine` has it run are known here by their text, as there is no shell
//! that could read them; the machines plugin's own tests run them in a real one.

use std::collections::BTreeMap;

use switchy_fs::simulator::{Filesystem, with_filesystem};
use switchy_process::{Command, Stdio, eprintln, println};
use switchy_thread::sync::{Arc, Mutex, PoisonError};

use crate::machine::BMUX;

/// How `ssh` ends when it did not get to the other machine.
const UNREACHED: i32 = 255;
/// How a shell ends that cannot do what it was told.
const UNKNOWN: i32 = 127;

/// A machine that `ssh` gets to.
#[derive(Clone)]
struct Host {
    disk: Arc<Filesystem>,
    login: Vec<(&'static str, &'static str)>,
}

/// Those of the run, by their names.
#[derive(Default)]
struct Hosts(Mutex<BTreeMap<String, Host>>);

/// `ssh` gets to the machine `name`, with its `disk`, and someone there has the environment `login`.
pub fn install(
    name: &str,
    disk: &Arc<Filesystem>,
    login: impl Iterator<Item = (&'static str, &'static str)>,
) {
    let host = Host {
        disk: Arc::clone(disk),
        login: login.collect(),
    };
    switchy_simulation::state::<Hosts>()
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.to_owned(), host);
}

/// What this program was run as.
fn words() -> Vec<String> {
    switchy_env::args_os()
        .map(|word| word.to_string_lossy().into_owned())
        .collect()
}

/// `sh -c SCRIPT ssh OPTIONS ADDRESS [COMMAND]`, as the ssh plugin runs `ssh`: the script packs the
/// command so that any login shell there passes it on as it is.
pub fn reach() -> i32 {
    let words = words();
    match words.as_slice() {
        [_, flag, script, program, _, address, command]
            if flag == "-c" && program == "ssh" && script.contains(r#"exec "$0" $1 -- "$2""#) =>
        {
            connect(address, command)
        }
        _ => unknown(&words),
    }
}

/// `ssh -V`, or `ssh OPTIONS -- ADDRESS COMMAND`.
pub fn main() -> i32 {
    let words = words();
    if words.get(1).is_some_and(|word| word == "-V") {
        eprintln!("OpenSSH_10.0p2");
        return 0;
    }
    let at = words.iter().position(|word| word == "--");
    match at.map(|at| &words[at + 1..]) {
        Some([address, command]) => connect(address, command),
        _ => unknown(&words),
    }
}

/// Run `command` at the machine `address`.
fn connect(address: &str, command: &str) -> i32 {
    let hosts = switchy_simulation::state::<Hosts>();
    let host = hosts
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(address)
        .cloned();
    let Some(host) = host else {
        eprintln!(
            "ssh: Could not resolve hostname {address}: nodename nor servname provided, or not known"
        );
        return UNREACHED;
    };
    switchy_network::with_node(address, || {
        with_filesystem(&host.disk, || host.runs(address, command))
    })
}

impl Host {
    /// What the login shell of this machine, which is called `name`, does with `command`.
    fn runs(&self, name: &str, command: &str) -> i32 {
        if command == "exit 0" {
            return 0;
        }
        let Some(script) = packed(command) else {
            return unknown(&[command.to_owned()]);
        };
        if script == "hostname" {
            println!("{name}");
            return 0;
        }
        if !script.contains("bmux server status") {
            return unknown(&[script]);
        }
        // Start a server unless one runs, let others pair, and do so.
        if self.bmux(&["server", "status"], false) != 0 {
            let started = self.bmux(&["server", "start", "--daemon"], false);
            if started != 0 {
                return 1;
            }
        }
        if !script.contains("bmux remote pair --json") {
            return 0;
        }
        if self.bmux(&["remote", "enable", "--yes"], false) != 0 {
            return 1;
        }
        self.bmux(&["remote", "pair", "--json"], true)
    }

    /// How `bmux` with `args` ends, which is given what `ssh` is and says what `ssh` says if it is
    /// `in_place` of the script.
    fn bmux(&self, args: &[&str], in_place: bool) -> i32 {
        let mut command = Command::new(BMUX);
        command
            .args(args)
            .env_clear()
            .envs(self.login.iter().copied());
        if !in_place {
            command.stdin(Stdio::null()).stdout(Stdio::null());
        }
        match command.status() {
            Ok(status) => status.code().unwrap_or(1),
            Err(error) => {
                eprintln!("bmux: {error}");
                UNKNOWN
            }
        }
    }
}

/// The script in the command line `bmux machine` makes of it: `MACHINE_SCRIPT='SCRIPT'; …`.
fn packed(command: &str) -> Option<String> {
    let (script, _) = command
        .strip_prefix("MACHINE_SCRIPT='")?
        .split_once("'; export MACHINE_SCRIPT; exec ")?;
    Some(script.replace(r"'\''", "'"))
}

fn unknown(what: &[String]) -> i32 {
    eprintln!("sh: the simulated machines do not know {what:?}");
    UNKNOWN
}
