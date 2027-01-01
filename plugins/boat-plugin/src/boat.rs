//! The `boat` command's operations.
use bmux_machines_plugin_api::machine_types::{
    CreateRequest, Machine, MachineError, MachineState, Reach,
};
use bmux_plugin_sdk::rt::process::{Command, Stdio};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Marks the sandboxes that are machines, whichever tool made them; others are
/// never touched. Bcode uses the same label.
const LABEL: (&str, &str) = ("machine", "managed");

type Result<T> = std::result::Result<T, MachineError>;

fn failed(reason: impl Into<String>) -> MachineError {
    MachineError::Failed {
        reason: reason.into(),
    }
}

fn unexpected() -> MachineError {
    failed("the boat command gave an unexpected answer")
}

/// The installed `boat` command.
pub struct Boat {
    program: PathBuf,
}

impl Default for Boat {
    fn default() -> Self {
        Self {
            program: "boat".into(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sandbox {
    id: String,
    #[serde(default)]
    name: Option<String>,
    state: String,
    #[serde(default)]
    error: Option<serde_json::Value>,
    /// False while a copied disk is still arriving; everything that reads it is slow until then.
    #[serde(default)]
    hydrated: Option<bool>,
    #[serde(default)]
    archive_after: Option<String>,
    #[serde(default, rename = "type")]
    size: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

impl Sandbox {
    fn is_machine(&self) -> bool {
        self.labels
            .get(LABEL.0)
            .is_some_and(|value| value == LABEL.1)
    }

    fn machine(self) -> Machine {
        let (state, detail) = match self.state.as_str() {
            "ready" | "idle" | "running" if self.hydrated == Some(false) => (
                MachineState::Starting,
                Some("its disk is still being copied".to_owned()),
            ),
            "ready" | "idle" | "running" => (MachineState::Running, None),
            "stopping" => (MachineState::Stopping, None),
            "stopped" => (MachineState::Stopped, None),
            "error" | "failed" => (
                MachineState::Failed,
                self.error.map(|error| {
                    error
                        .as_str()
                        .map_or_else(|| error.to_string(), str::to_owned)
                }),
            ),
            _ => (MachineState::Starting, None),
        };
        Machine {
            name: self.name.unwrap_or_else(|| self.id.clone()),
            id: self.id,
            state,
            detail,
            stops_at: self.archive_after.as_deref().and_then(unix_seconds),
            size: self.size,
        }
    }
}

impl Boat {
    /// Why the command cannot be used, if it cannot.
    pub async fn problem(&self) -> Option<String> {
        match self.list().await {
            Ok(_) | Err(MachineError::NotFound) => None,
            Err(MachineError::Failed { reason } | MachineError::Unsupported { reason }) => {
                Some(reason)
            }
        }
    }

    pub async fn is_installed(&self) -> bool {
        Command::new(&self.program)
            .arg("--version")
            .env("BOAT_NO_UPDATE", "1")
            .stdin(Stdio::null())
            .output()
            .await
            .is_ok()
    }

    pub async fn list(&self) -> Result<Vec<Machine>> {
        #[derive(Deserialize)]
        struct Listing {
            sandboxes: Vec<Sandbox>,
        }
        let output = self.run(&["list", "--label", &label()]).await?;
        let listing: Listing = serde_json::from_str(&output).map_err(|_| unexpected())?;
        Ok(listing
            .sandboxes
            .into_iter()
            .filter(Sandbox::is_machine)
            .map(Sandbox::machine)
            .collect())
    }

    pub async fn get(&self, id: &str) -> Result<Machine> {
        #[derive(Deserialize)]
        struct Info {
            sandbox: Sandbox,
        }
        let output = self.run(&["info", checked(id)?]).await?;
        let info: Info = serde_json::from_str(&output).map_err(|_| unexpected())?;
        if info.sandbox.is_machine() {
            Ok(info.sandbox.machine())
        } else {
            Err(MachineError::NotFound)
        }
    }

    pub async fn create(&self, request: &CreateRequest) -> Result<Machine> {
        let lifetime = request.lifetime_seconds.to_string();
        let label = label();
        let mut args = Vec::new();
        if let Some(source) = &request.copy_of {
            self.get(source).await?;
            args.extend(["fork", source]);
        } else {
            // With a count, the command returns without waiting for the sandbox.
            args.extend(["new", "--count", "1", "--name", &request.name]);
        }
        args.extend(["--no-env", "--ttl", &lifetime, "--label", &label]);
        if let Some(size) = &request.size {
            args.extend(["--type", size]);
        }
        let id = created(&self.run(&args).await?).ok_or_else(unexpected)?;
        if request.copy_of.is_some() {
            // A copy cannot be named as it is made.
            self.run(&["rename", &id, &request.name]).await?;
        }
        self.get(&id).await
    }

    pub async fn extend(&self, id: &str, seconds: u64) -> Result<Machine> {
        self.get(id).await?;
        self.run(&["extend", id, "--ttl", &seconds.to_string()])
            .await?;
        self.get(id).await
    }

    pub async fn start(&self, id: &str, seconds: u64) -> Result<Machine> {
        self.get(id).await?;
        self.run(&["resume", id, "--no-wait", "--ttl", &seconds.to_string()])
            .await?;
        self.get(id).await
    }

    pub async fn stop(&self, id: &str) -> Result<Machine> {
        self.get(id).await?;
        self.run(&["stop", id]).await?;
        self.get(id).await
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        match self.get(id).await {
            Err(MachineError::NotFound) => Ok(()),
            Err(error) => Err(error),
            Ok(_) => self.run(&["delete", id, "--yes"]).await.map(drop),
        }
    }

    pub async fn reach(&self, id: &str, terminal: bool) -> Result<Reach> {
        self.get(id).await?;
        let mut args = vec!["ssh".to_owned(), "--no-update".to_owned()];
        if terminal {
            args.push("--tty".to_owned());
        }
        args.push(id.to_owned());
        Ok(Reach {
            program: self.program.display().to_string(),
            args,
        })
    }

    /// Run one operation and return what it prints.
    async fn run(&self, args: &[&str]) -> Result<String> {
        let output = Command::new(&self.program)
            .args(args)
            .arg("--json")
            // Updates would replace the program behind a package manager's back.
            .env("BOAT_NO_UPDATE", "1")
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => failed(
                    "install the boat command, sign in with `boat login`, and restart the bmux server if boat was not on its PATH",
                ),
                _ => failed(format!("could not run boat: {error}")),
            })?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() {
            return Ok(text);
        }
        let refusal = text
            .lines()
            .rev()
            .chain(String::from_utf8_lossy(&output.stderr).lines().rev())
            .find_map(|line| serde_json::from_str::<Refusal>(line).ok());
        Err(match refusal {
            Some(refusal) if refusal.code.as_deref() == Some("not_found") => MachineError::NotFound,
            Some(refusal) => failed(refusal.error),
            None => failed(format!("boat {} failed", args[0])),
        })
    }
}

#[derive(Deserialize)]
struct Refusal {
    #[serde(default)]
    code: Option<String>,
    error: String,
}

fn label() -> String {
    format!("{}={}", LABEL.0, LABEL.1)
}

/// An identifier that cannot be taken for an option or one of the command's special names.
fn checked(id: &str) -> Result<&str> {
    let valid = id.strip_prefix("bx_").is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_alphanumeric())
    });
    valid.then_some(id).ok_or(MachineError::NotFound)
}

/// The new sandbox's identifier, from event lines or one object.
fn created(output: &str) -> Option<String> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .chain(serde_json::from_str(output).ok())
        .flat_map(|value| {
            [&value["id"], &value["sandbox"]["id"]]
                .into_iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .find(|id| checked(id).is_ok())
}

/// UNIX seconds of a UTC time such as `2026-12-24T00:14:26.369Z`.
fn unix_seconds(time: &str) -> Option<u64> {
    let (date, clock) = time.strip_suffix('Z')?.split_once('T')?;
    let mut date = date.splitn(3, '-').map(|part| part.parse::<u64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let mut clock = clock.split('.').next()?.splitn(3, ':');
    let mut unit = || clock.next()?.parse::<u64>().ok();
    let (hours, minutes, seconds) = (unit()?, unit()?, unit()?);
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days since 1970 of a proleptic Gregorian date, with years counted from March.
    let years = if month <= 2 { year - 1 } else { year };
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = years * 365 + years / 4 - years / 100 + years / 400 + day_of_year - 719_468;
    Some(days * 86_400 + hours * 3_600 + minutes * 60 + seconds)
}

// They run real programs, which simulator builds have none of.
#[cfg(all(test, unix, not(feature = "simulator")))]
#[path = "boat_tests.rs"]
mod tests;
