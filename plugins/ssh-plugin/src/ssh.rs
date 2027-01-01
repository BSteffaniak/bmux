//! The saved computers and the `ssh` command that reaches them.
use bmux_connections_plugin_api::host_types::HostProgram;
use bmux_machines_plugin_api::machine_types::{Machine, MachineError, MachineState, Reach};
use bmux_plugin_sdk::rt::process::{Command, Stdio};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use switchy_thread::sync::{Mutex, PoisonError};

/// Keeps these identifiers apart from other providers'.
const ID_PREFIX: &str = "ssh-";

/// Runs as `sh -c REACH ssh OPTIONS ADDRESS [COMMAND]`. The command arrives as
/// letters and digits inside quotes that every login shell reads alike, and a
/// POSIX shell runs it. It also finds what is installed in the usual places,
/// which a login shell may leave out for a command over SSH, as fish does with
/// nix-darwin.
const REACH: &str = r#"if [ $# -lt 3 ]; then exec "$0" $1 -- "$2"; fi
command=$(printf %s "$3" | base64 | tr -d '\n')
exec "$0" $1 -- "$2" "exec sh -c 'PATH=\"\$PATH:\$HOME/.local/bin:\$HOME/.nix-profile/bin:/etc/profiles/per-user/\$(id -un)/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/opt/homebrew/bin:/usr/local/bin\"; export PATH; eval \"\$(echo $command | base64 -d)\"'""#;

/// How a program reaches a computer: nobody is there to answer a question, and
/// a connection that is gone is noticed in seconds.
const UNATTENDED: &str = "-T -o BatchMode=yes -o ConnectTimeout=10 \
     -o ServerAliveInterval=5 -o ServerAliveCountMax=3";

type Result<T> = std::result::Result<T, MachineError>;

fn failed(reason: impl Into<String>) -> MachineError {
    MachineError::Failed {
        reason: reason.into(),
    }
}

fn reason(error: MachineError) -> String {
    match error {
        MachineError::Failed { reason } => reason,
        error => format!("{error:?}"),
    }
}

/// The answer to everything that only a service can do.
pub fn unchangeable() -> MachineError {
    MachineError::Unsupported {
        reason: "this is your own computer, which bmux neither creates, starts nor stops"
            .to_owned(),
    }
}

/// The saved form is shared with `bcode machine`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Computer {
    name: String,
    /// What `ssh` is asked to connect to.
    address: String,
}

impl Computer {
    fn id(&self) -> String {
        format!("{ID_PREFIX}{}", self.name)
    }
}

/// The installed `ssh` command and the computers to use it with.
pub struct Ssh {
    program: PathBuf,
    saved: Option<PathBuf>,
    /// Held while the saved computers change.
    saving: Mutex<()>,
}

impl Default for Ssh {
    fn default() -> Self {
        let data = switchy_env::var_os("XDG_DATA_HOME")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| switchy_fs::directories::home_dir().map(|home| home.join(".local/share")));
        Self {
            program: "ssh".into(),
            saved: data.map(|data| data.join("ssh-machines/computers.json")),
            saving: Mutex::default(),
        }
    }
}

impl Ssh {
    /// Why the command cannot be used, if it cannot.
    pub async fn problem(&self) -> Option<String> {
        let version = Command::new(&self.program)
            .arg("-V")
            .stdin(Stdio::null())
            .output()
            .await;
        (!version.is_ok_and(|output| output.status.success()))
            .then(|| "install the ssh command".to_owned())
    }

    pub async fn list(&self) -> Result<Vec<Machine>> {
        // Ask them all at once: each one that is off takes its whole time limit.
        let asked: Vec<_> = load(self.saved()?)?
            .into_iter()
            .map(|computer| {
                let answer = self.probe(&computer).spawn();
                (computer, answer)
            })
            .collect();
        let mut machines = Vec::new();
        for (computer, answer) in asked {
            let output = match answer {
                Ok(child) => child.wait_with_output().await,
                Err(error) => Err(error),
            };
            machines.push(machine(&computer, output));
        }
        Ok(machines)
    }

    pub async fn get(&self, id: &str) -> Result<Machine> {
        let computers = load(self.saved()?)?;
        Ok(self.look(find(&computers, id)?).await)
    }

    pub async fn add(&self, name: String, address: &str) -> Result<Machine> {
        let saved = self.saved()?;
        let computer = Computer {
            name,
            address: checked(address)?.to_owned(),
        };
        let machine = self.look(&computer).await;
        if machine.state != MachineState::Running {
            return Err(failed(
                machine
                    .detail
                    .unwrap_or_else(|| "it cannot be reached".to_owned()),
            ));
        }
        self.change(saved, |computers| {
            if computers.iter().any(|old| old.name == computer.name) {
                return Err(failed("that name is taken"));
            }
            computers.push(computer);
            Ok(())
        })?;
        Ok(machine)
    }

    /// Forget a computer. Nothing on it changes.
    pub fn remove(&self, id: &str) -> Result<()> {
        self.change(self.saved()?, |computers| {
            computers.retain(|computer| computer.id() != id);
            Ok(())
        })
    }

    pub fn reach(&self, id: &str, terminal: bool) -> Result<Reach> {
        let computers = load(self.saved()?)?;
        let computer = find(&computers, id)?;
        Ok(Reach {
            program: "sh".to_owned(),
            args: self.arguments(computer, if terminal { "-t" } else { "-T" }),
        })
    }

    /// The names of the saved computers.
    pub fn hosts(&self) -> std::result::Result<Vec<String>, String> {
        let computers = self.saved().and_then(load).map_err(reason)?;
        Ok(computers
            .into_iter()
            .map(|computer| computer.name)
            .collect())
    }

    /// The program that runs a command line on the computer called `name`
    /// while nobody watches.
    pub fn reach_host(&self, name: &str) -> std::result::Result<Option<HostProgram>, String> {
        let computers = self.saved().and_then(load).map_err(reason)?;
        let computer = computers.iter().find(|computer| computer.name == name);
        Ok(computer.map(|computer| HostProgram {
            program: "sh".to_owned(),
            args: self.arguments(computer, UNATTENDED),
        }))
    }

    fn arguments(&self, computer: &Computer, options: &str) -> Vec<String> {
        vec![
            "-c".to_owned(),
            REACH.to_owned(),
            self.program.display().to_string(),
            options.to_owned(),
            computer.address.clone(),
        ]
    }

    fn saved(&self) -> Result<&Path> {
        self.saved
            .as_deref()
            .ok_or_else(|| failed("the home directory is unknown"))
    }

    /// The computer as it is now, which takes one connection.
    async fn look(&self, computer: &Computer) -> Machine {
        machine(computer, self.probe(computer).output().await)
    }

    fn probe(&self, computer: &Computer) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=4", "--"])
            .args([&*computer.address, "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    fn change(
        &self,
        saved: &Path,
        change: impl FnOnce(&mut Vec<Computer>) -> Result<()>,
    ) -> Result<()> {
        let _saving = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        let mut computers = load(saved)?;
        change(&mut computers)?;
        store(saved, &computers)
            .map_err(|error| failed(format!("could not save {}: {error}", saved.display())))
    }
}

fn machine(
    computer: &Computer,
    probed: std::io::Result<bmux_plugin_sdk::rt::process::Output>,
) -> Machine {
    let (state, detail) = match probed {
        // Every other status is the remote shell's.
        Ok(output) if output.status.code() == Some(255) => {
            refusal(&String::from_utf8_lossy(&output.stderr))
        }
        Ok(_) => (MachineState::Running, None),
        Err(error) => (
            MachineState::Failed,
            Some(format!("could not run ssh: {error}")),
        ),
    };
    Machine {
        id: computer.id(),
        name: computer.name.clone(),
        state,
        detail,
        stops_at: None,
        size: None,
    }
}

/// What a connection that was not made says about the computer.
fn refusal(error: &str) -> (MachineState, Option<String>) {
    let asks = [
        "Permission denied",
        "Host key verification failed",
        "Too many authentication failures",
    ];
    if asks.iter().any(|words| error.contains(words)) {
        // It answered. A terminal can give it what it asks for.
        return (
            MachineState::Running,
            Some("asks for a password or confirmation".to_owned()),
        );
    }
    let reason = error.lines().map(str::trim).rfind(|line| !line.is_empty());
    (
        MachineState::Stopped,
        Some(reason.unwrap_or("it cannot be reached").to_owned()),
    )
}

fn find<'a>(computers: &'a [Computer], id: &str) -> Result<&'a Computer> {
    computers
        .iter()
        .find(|computer| computer.id() == id)
        .ok_or(MachineError::NotFound)
}

/// An address that is one word and cannot be taken for an option.
fn checked(address: &str) -> Result<&str> {
    let valid = address.starts_with(|first: char| first.is_ascii_alphanumeric() || first == '[')
        && address
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.@:/[]%+".contains(&byte));
    valid.then_some(address).ok_or_else(|| {
        failed("an address is a name from ~/.ssh/config, user@host or ssh://user@host:port")
    })
}

fn load(saved: &Path) -> Result<Vec<Computer>> {
    let unreadable = |error: String| failed(format!("could not read {}: {error}", saved.display()));
    match switchy_fs::sync::read(saved) {
        Ok(text) => serde_json::from_slice(&text).map_err(|error| unreadable(error.to_string())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(unreadable(error.to_string())),
    }
}

fn store(saved: &Path, computers: &[Computer]) -> std::io::Result<()> {
    if let Some(directory) = saved.parent() {
        switchy_fs::sync::create_dir_all(directory)?;
    }
    let new = saved.with_extension("new");
    switchy_fs::sync::write(&new, serde_json::to_vec_pretty(computers)?)?;
    switchy_fs::sync::rename(new, saved)
}

// They run real programs, which simulator builds have none of.
#[cfg(all(test, unix, not(feature = "simulator")))]
#[path = "ssh_tests.rs"]
mod tests;
