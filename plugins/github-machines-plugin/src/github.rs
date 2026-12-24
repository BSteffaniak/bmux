//! Runners lent by the workflow in `machine.yml`, through the `gh` command and its sign-in.
use crate::pipe;
use bmux_machines_plugin_api::machine_types::{
    CreateRequest, Machine, MachineError, MachineState, Reach,
};
use bmux_plugin_sdk::rt::process::{Command, Stdio};
use serde::{Deserialize, de::DeserializeOwned};
use std::path::{Path, PathBuf};
use switchy_async::io::AsyncWriteExt as _;

/// The workflow, as it is added to a repository.
pub const WORKFLOW: &str = include_str!("../machine.yml");
const WORKFLOW_FILE: &str = "machine.yml";
const WORKFLOW_PATH: &str = ".github/workflows/machine.yml";
/// GitHub ends every job on its own runners after this.
const MOST_MINUTES: u64 = 360;
/// Keeps these identifiers apart from other providers'.
const ID_PREFIX: &str = "gh-";

type Result<T> = std::result::Result<T, MachineError>;

pub fn failed(reason: impl Into<String>) -> MachineError {
    MachineError::Failed {
        reason: reason.into(),
    }
}

/// The answer to what a runner cannot do.
pub fn unsupported(reason: &str) -> MachineError {
    MachineError::Unsupported {
        reason: reason.to_owned(),
    }
}

fn file(path: &Path, error: &std::io::Error) -> MachineError {
    failed(format!("{}: {error}", path.display()))
}

/// The repository's runners, and what this computer keeps to reach them.
pub struct Github {
    gh: PathBuf,
    /// Shared with `bcode machine`, so that both reach the same machines.
    home: Option<PathBuf>,
}

impl Default for Github {
    fn default() -> Self {
        let data = std::env::var_os("XDG_DATA_HOME")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")));
        Self {
            gh: "gh".into(),
            home: data.map(|data| data.join("github-machines")),
        }
    }
}

/// One run of the workflow.
#[derive(Deserialize)]
struct Run {
    id: u64,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    display_title: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    html_url: String,
}

impl Run {
    fn is_machine(&self) -> bool {
        // A path may name its branch after an `@`.
        self.path.split('@').next() == Some(WORKFLOW_PATH)
    }

    fn name(&self) -> Option<&str> {
        let (name, _) = self
            .display_title
            .strip_prefix("machine ")?
            .rsplit_once(" (")?;
        Some(name)
    }
}

/// What a runner says about itself. None of it is secret.
struct Way {
    ticket: String,
    host_key: String,
    user: String,
    ends: Option<u64>,
}

impl Github {
    /// Why runners cannot be used now, if they cannot.
    pub async fn problem(&self) -> Option<String> {
        match self.list().await {
            Ok(_) => None,
            Err(MachineError::NotFound) => Some("the repository no longer exists".to_owned()),
            Err(MachineError::Failed { reason } | MachineError::Unsupported { reason }) => {
                Some(reason)
            }
        }
    }

    /// Whether a repository was chosen.
    pub fn is_set_up(&self) -> bool {
        self.home()
            .is_ok_and(|home| home.join("repository").exists())
    }

    pub async fn list(&self) -> Result<Vec<Machine>> {
        #[derive(Deserialize)]
        struct Runs {
            workflow_runs: Vec<Run>,
        }
        let repository = self.repository()?;
        let runs: Runs = self
            .get_json(&format!(
                "repos/{repository}/actions/workflows/{WORKFLOW_FILE}/runs?event=workflow_dispatch&per_page=100"
            ))
            .await
            .map_err(|error| match error {
                MachineError::NotFound => failed(format!(
                    "{repository} has no machine workflow; add it with `bmux github-machines init {repository}`"
                )),
                error => error,
            })?;
        let mut machines = Vec::new();
        for run in runs.workflow_runs {
            let ending = self
                .folder(run.id)
                .is_ok_and(|folder| folder.join("ending").exists());
            if run.status != "completed" && run.name().is_some() && !ending {
                machines.push(self.machine(&repository, &run).await?);
            }
        }
        Ok(machines)
    }

    pub async fn get(&self, id: &str) -> Result<Machine> {
        let repository = self.repository()?;
        let run = self.run(&repository, id).await?;
        self.machine(&repository, &run).await
    }

    pub async fn create(&self, request: &CreateRequest) -> Result<Machine> {
        #[derive(Deserialize)]
        struct Repository {
            default_branch: String,
        }
        #[derive(Deserialize)]
        struct Started {
            workflow_run_id: u64,
        }
        if request.copy_of.is_some() {
            return Err(unsupported("a GitHub runner cannot be copied"));
        }
        let minutes = request.lifetime_seconds.div_ceil(60).max(1);
        if minutes > MOST_MINUTES {
            return Err(unsupported(
                "a GitHub runner lasts at most 6 hours; use --hours 6 or less",
            ));
        }
        let repository = self.repository()?;
        let key = self.key().await?;
        pipe::ensure(&self.home()?).await?;
        let branch: Repository = self.get_json(&format!("repos/{repository}")).await?;
        let mut inputs = serde_json::json!({
            "name": request.name,
            "key": key,
            "minutes": minutes.to_string(),
        });
        if let Some(runner) = &request.size {
            inputs["runner"] = runner.as_str().into();
        }
        let started = self
            .call(
                &format!("repos/{repository}/actions/workflows/{WORKFLOW_FILE}/dispatches"),
                "POST",
                Some(&serde_json::json!({
                    "ref": branch.default_branch,
                    "return_run_details": true,
                    "inputs": inputs,
                })),
            )
            .await?;
        let started: Started = parsed(&started)?;
        Ok(Machine {
            id: format!("{ID_PREFIX}{}", started.workflow_run_id),
            name: request.name.clone(),
            state: MachineState::Starting,
            detail: None,
            stops_at: None,
            size: request.size.clone(),
        })
    }

    /// End the run, and with it the machine.
    pub async fn delete(&self, id: &str) -> Result<()> {
        let repository = self.repository()?;
        let run = match self.run(&repository, id).await {
            Err(MachineError::NotFound) => return Ok(()),
            run => run?,
        };
        let folder = self.folder(run.id)?;
        if run.status == "completed" {
            let _ = std::fs::remove_dir_all(folder);
            return Ok(());
        }
        self.call(
            &format!("repos/{repository}/actions/runs/{}/cancel", run.id),
            "POST",
            None,
        )
        .await?;
        // GitHub takes a while to end it.
        std::fs::create_dir_all(&folder)
            .and_then(|()| std::fs::write(folder.join("ending"), ""))
            .map_err(|error| file(&folder, &error))
    }

    pub async fn reach(&self, id: &str, terminal: bool) -> Result<Reach> {
        let repository = self.repository()?;
        let run = run_id(id)?;
        let folder = self.folder(run)?;
        let way = self
            .way(&repository, run)
            .await?
            .ok_or_else(|| failed("that machine cannot be reached yet"))?;
        let home = self.home()?;
        let pipe = pipe::ensure(&home).await?;
        let known = folder.join("known_hosts");
        std::fs::write(&known, format!("machine {}\n", way.host_key))
            .map_err(|error| file(&known, &error))?;
        let option = |name: &str, value: &str| ["-o".to_owned(), format!("{name}={value}")];
        let mut args = vec![
            // The user's own settings are for other hosts.
            "-F".to_owned(),
            "none".to_owned(),
            if terminal { "-t" } else { "-T" }.to_owned(),
        ];
        args.extend(option("IdentityFile", &quoted(&home.join("id_ed25519"))));
        args.extend(option("IdentitiesOnly", "yes"));
        args.extend(option("IdentityAgent", "none"));
        args.extend(option("UserKnownHostsFile", &quoted(&known)));
        args.extend(option("HostKeyAlias", "machine"));
        args.extend(option("StrictHostKeyChecking", "yes"));
        args.extend(option("ServerAliveInterval", "15"));
        args.extend(option(
            "ProxyCommand",
            // It announces the key it makes up for each connection.
            &format!("{} connect {} 2>/dev/null", quoted(&pipe), way.ticket),
        ));
        args.extend(["--".to_owned(), format!("{}@machine", way.user)]);
        Ok(Reach {
            program: "ssh".to_owned(),
            args,
        })
    }

    /// Use a repository for machines, adding the workflow unless it has one. Returns whether it
    /// was added.
    pub async fn init(&self, repository: &str) -> Result<bool> {
        checked_repository(repository)?;
        let home = self.home()?;
        let path = format!("repos/{repository}/contents/{WORKFLOW_PATH}");
        let added = match self.call(&path, "GET", None).await {
            Ok(_) => false,
            Err(MachineError::NotFound) => {
                self.call(
                    &path,
                    "PUT",
                    Some(&serde_json::json!({
                        "message": "Add the machine workflow",
                        "content": encoded(WORKFLOW).await?,
                    })),
                )
                .await?;
                true
            }
            Err(failure) => return Err(failure),
        };
        std::fs::create_dir_all(&home)
            .and_then(|()| std::fs::write(home.join("repository"), repository))
            .map_err(|error| file(&home, &error))?;
        Ok(added)
    }

    async fn machine(&self, repository: &str, run: &Run) -> Result<Machine> {
        let mut stops_at = None;
        let (state, detail) = match run.status.as_str() {
            "completed" => (
                MachineState::Failed,
                Some(format!(
                    "its run ended: {}, see {}",
                    run.conclusion.as_deref().unwrap_or("unknown"),
                    run.html_url
                )),
            ),
            "in_progress" => match self.way(repository, run.id).await? {
                Some(way) => {
                    stops_at = way.ends;
                    (MachineState::Running, None)
                }
                None => (
                    MachineState::Starting,
                    Some("the runner is being prepared".to_owned()),
                ),
            },
            _ => (
                MachineState::Starting,
                Some(
                    "waiting for a free runner; your account's other jobs may come first"
                        .to_owned(),
                ),
            ),
        };
        Ok(Machine {
            id: format!("{ID_PREFIX}{}", run.id),
            name: run.name().unwrap_or("machine").to_owned(),
            state,
            detail,
            stops_at,
            size: None,
        })
    }

    async fn run(&self, repository: &str, id: &str) -> Result<Run> {
        let id = run_id(id)?;
        let run: Run = self
            .get_json(&format!("repos/{repository}/actions/runs/{id}"))
            .await?;
        if run.is_machine() {
            Ok(run)
        } else {
            Err(MachineError::NotFound)
        }
    }

    /// How to reach a runner, once it has said so. It never changes, so it is asked for once.
    async fn way(&self, repository: &str, run: u64) -> Result<Option<Way>> {
        #[derive(Deserialize)]
        struct Artifacts {
            artifacts: Vec<Artifact>,
        }
        #[derive(Deserialize)]
        struct Artifact {
            name: String,
        }
        let folder = self.folder(run)?;
        let share = folder.join("share");
        if !share.exists() {
            let found: Artifacts = self
                .get_json(&format!("repos/{repository}/actions/runs/{run}/artifacts"))
                .await?;
            if !found
                .artifacts
                .iter()
                .any(|artifact| artifact.name == "machine")
            {
                return Ok(None);
            }
            // Another process may do the same. Whoever is first puts the files in place whole.
            let new = folder.join(format!("new-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&new);
            std::fs::create_dir_all(&new).map_err(|error| file(&new, &error))?;
            self.gh(
                &[
                    "run",
                    "download",
                    &run.to_string(),
                    "--repo",
                    repository,
                    "--name",
                    "machine",
                    "--dir",
                    &new.display().to_string(),
                ],
                None,
            )
            .await?;
            if std::fs::rename(&new, &share).is_err() {
                let _ = std::fs::remove_dir_all(&new);
            }
        }
        let part = |name: &str| {
            let path = share.join(name);
            std::fs::read_to_string(&path)
                .map(|text| text.trim().to_owned())
                .map_err(|error| file(&path, &error))
        };
        let way = Way {
            ticket: part("ticket")?,
            host_key: part("host_key")?,
            user: part("user")?,
            ends: part("ends").ok().and_then(|ends| ends.parse().ok()),
        };
        // These become parts of a command.
        let word = |text: &str, others: &[u8]| {
            !text.is_empty()
                && !text.starts_with('-')
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || others.contains(&byte))
        };
        let key = way.host_key.strip_prefix("ssh-ed25519 ");
        if word(&way.ticket, b"")
            && word(&way.user, b"-_")
            && key.is_some_and(|key| word(key, b"+/="))
        {
            Ok(Some(way))
        } else {
            Err(failed("the runner's answer is not understood"))
        }
    }

    fn home(&self) -> Result<PathBuf> {
        self.home
            .clone()
            .ok_or_else(|| failed("the home directory is unknown"))
    }

    fn folder(&self, run: u64) -> Result<PathBuf> {
        Ok(self.home()?.join("runs").join(run.to_string()))
    }

    fn repository(&self) -> Result<String> {
        let text = std::fs::read_to_string(self.home()?.join("repository")).map_err(|_| {
            failed("choose the repository that runs machines with `bmux github-machines init OWNER/REPOSITORY`")
        })?;
        checked_repository(text.trim()).map(str::to_owned)
    }

    /// The public half of the key that opens this computer's machines, made when first needed.
    async fn key(&self) -> Result<String> {
        let home = self.home()?;
        let private = home.join("id_ed25519");
        if !private.exists() {
            std::fs::create_dir_all(&home).map_err(|error| file(&home, &error))?;
            let made = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f"])
                .arg(&private)
                .stdin(Stdio::null())
                .output()
                .await;
            if !made.is_ok_and(|output| output.status.success()) {
                return Err(failed("ssh-keygen could not make a key"));
            }
        }
        let public = home.join("id_ed25519.pub");
        std::fs::read_to_string(&public)
            .map(|key| key.trim().to_owned())
            .map_err(|error| file(&public, &error))
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        parsed(&self.call(path, "GET", None).await?)
    }

    /// Call GitHub's API.
    async fn call(
        &self,
        path: &str,
        method: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<String> {
        let mut args = vec!["api", path, "--method", method];
        if body.is_some() {
            args.extend(["--input", "-"]);
        }
        self.gh(&args, body.map(ToString::to_string).as_deref())
            .await
    }

    async fn gh(&self, args: &[&str], input: Option<&str>) -> Result<String> {
        let mut command = Command::new(&self.gh);
        command
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1");
        let output = fed(command, input.unwrap_or_default()).await.map_err(|_| {
            failed("install the gh command, sign in with `gh auth login`, and restart the bmux server if gh was not on its PATH")
        })?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let error = String::from_utf8_lossy(&output.stderr);
        if error.contains("(HTTP 404)") {
            return Err(MachineError::NotFound);
        }
        let reason = error.lines().map(str::trim).find(|line| !line.is_empty());
        Err(failed(reason.unwrap_or("the gh command failed").to_owned()))
    }
}

fn parsed<T: DeserializeOwned>(text: &str) -> Result<T> {
    serde_json::from_str(text).map_err(|_| failed("GitHub gave an unexpected answer"))
}

fn run_id(id: &str) -> Result<u64> {
    id.strip_prefix(ID_PREFIX)
        .and_then(|run| run.parse().ok())
        .ok_or(MachineError::NotFound)
}

fn checked_repository(repository: &str) -> Result<&str> {
    let part = |part: &str| {
        !part.is_empty()
            && !part.starts_with(['.', '-'])
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    repository
        .split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
        .then_some(repository)
        .ok_or_else(|| failed("a repository is written as OWNER/REPOSITORY"))
}

/// A path as one word of an `ssh` option, which expands `%` itself.
fn quoted(path: &Path) -> String {
    format!("\"{}\"", path.display().to_string().replace('%', "%%"))
}

async fn encoded(text: &str) -> Result<String> {
    match fed(Command::new("base64"), text).await {
        // Some break it into lines.
        Ok(output) if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .collect()),
        _ => Err(failed("could not run base64")),
    }
}

/// Run `command` with `input` and collect its output.
async fn fed(mut command: Command, input: &str) -> std::io::Result<std::process::Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // A command that ends without reading its input reports its own failure.
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.flush().await;
    }
    child.wait_with_output().await
}

#[cfg(all(test, unix))]
#[path = "github_tests.rs"]
mod tests;
