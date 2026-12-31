//! `bmux remote hosts [--check] [--json]`: every host this machine can reach.
use super::reach::{self, Unreached};
use super::status::running_server;
use super::{CLIENT_PROFILE, flag, positional};
use crate::commands::{self, Fact, Facts};
use crate::hosts::{SAVED, saved};
use crate::known_hosts::KnownHosts;
use crate::trust::Role;
use bmux_cli_output::printable_line;
use bmux_connections_plugin_api::host_types::Host;
use bmux_connections_plugin_api::hosts_state::{self, Hosts};
use bmux_error::{Result, ensure};
use bmux_plugin_sdk::NativeCommandContext;
use bmux_plugin_sdk::rt;
use bmux_remote_transport::command::{About, client};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

/// How long `--check` waits for hosts, all asked at once.
const CHECK: Duration = Duration::from_secs(8);

/// One line of the list.
struct Listed {
    host: Host,
    /// The role a paired host gave this device, when they paired.
    role: Option<Role>,
    /// What it said of itself, now or before.
    fact: Option<Fact>,
    /// Why `--check` got no answer.
    problem: Option<Unreached>,
}

impl Listed {
    /// Whether this device may run commands there, as far as is known.
    fn may_run(&self) -> Option<bool> {
        if self.role() == Some(Role::ViewOnly.name()) {
            return Some(false);
        }
        self.fact.as_ref().map(|fact| fact.about.may_run)
    }

    /// The role the host said this device has, or else the one it gave when they
    /// paired: its owner may have changed that since.
    fn role(&self) -> Option<&str> {
        let said = self
            .fact
            .as_ref()
            .filter(|_| self.host.source == SAVED)
            .and_then(|fact| fact.about.role.as_deref());
        said.or_else(|| self.role.map(Role::name))
    }

    fn json(&self) -> Value {
        let about = self.fact.as_ref().map(|fact| &fact.about);
        json!({
            "name": self.host.name,
            "source": self.host.source,
            "how": self.host.how,
            "last_path": self.host.last_path,
            "online": self.host.online,
            "system": about.map(|about| &about.system),
            "processor": about.map(|about| &about.processor),
            "version": about.map(|about| &about.version),
            "may_run": self.may_run(),
            "terminal": about.map(|about| about.terminal),
            "known_at": self.fact.as_ref().map(|fact| fact.at),
            "host_key": self.host.host_key,
            "role": self.role(),
            "problem": self.problem.as_ref().map(|problem| &problem.message),
            "why": self.problem.as_ref().map(|problem| problem.why),
        })
    }
}

/// The hosts, and whether these are all.
async fn list(paths: &bmux_config::ConfigPaths) -> Result<(Hosts, bool)> {
    let problem = if let Some(mut client) = running_server(paths).await {
        match hosts_state::client::list_hosts(&mut client).await {
            Ok(hosts) => {
                let complete = hosts.problems.is_empty();
                return Ok((hosts, complete));
            }
            Err(error) if error.is_service_absent() => {
                "the bmux server that runs here is older than this bmux: hosts that its plugins \
                 know are missing until it is restarted"
                    .to_owned()
            }
            Err(error) => format!("bmux can't tell which other hosts it knows: {error}"),
        }
    } else {
        "bmux is not running: hosts that its plugins know are missing".to_owned()
    };
    Ok((
        Hosts {
            hosts: saved(paths, false).await?,
            problems: vec![problem],
        },
        false,
    ))
}

async fn check(paths: bmux_config::ConfigPaths, name: String) -> Result<About, Unreached> {
    let asked = async {
        let found = reach::find(&paths, &name, None).await?;
        let stream = found.open(&paths).await?;
        let about = client::about(stream)
            .await
            .map_err(|error| error.to_string())?;
        found.learn(&paths, &about);
        Ok(about)
    };
    rt::time::timeout(CHECK, asked)
        .await
        .unwrap_or_else(|_| Err("it did not answer in time".to_owned().into()))
}

pub async fn hosts(context: &NativeCommandContext) -> Result<i32> {
    let args = &context.arguments;
    ensure!(
        positional(args, &[]).is_empty(),
        "usage: bmux remote hosts [--check] [--json]"
    );
    let paths = super::paths(context);
    let (known, complete) = list(&paths).await?;
    let facts = if Facts::exist(&paths.state_dir) {
        Facts::open(&paths.state_dir)?.all()?
    } else {
        BTreeMap::new()
    };
    let roles = if known.hosts.iter().any(|host| host.source == SAVED) {
        KnownHosts::open(&paths.state_dir, CLIENT_PROFILE)?.list()?
    } else {
        BTreeMap::new()
    };
    let mut listed: Vec<_> = known
        .hosts
        .into_iter()
        .map(|host| Listed {
            role: (host.source == SAVED)
                .then(|| roles.get(&host.name)?.role)
                .flatten(),
            fact: facts
                .get(&commands::key(
                    host.host_key.as_deref(),
                    &host.source,
                    host.name
                        .strip_prefix(&format!("{}:", host.source))
                        .unwrap_or(&host.name),
                ))
                .cloned(),
            host,
            problem: None,
        })
        .collect();
    if flag(args, "--check") {
        let checks: Vec<_> = listed
            .iter()
            .map(|listed| {
                let name = listed.host.name.clone();
                rt::spawn_named("connections-host-check", check(paths.clone(), name))
            })
            .collect();
        for (listed, check) in listed.iter_mut().zip(checks) {
            match check.await {
                Ok(Ok(about)) => {
                    listed.host.online = Some(true);
                    // An older host does not say its role, which is no longer
                    // the one it gave when this one may run commands now.
                    if about.role.is_none() {
                        listed.role = listed.role.filter(|_| !about.may_run);
                    }
                    let at = crate::trust::now_secs();
                    listed.fact = Some(Fact { about, at });
                }
                Ok(Err(problem)) => {
                    // A host that answers, but not this, is online.
                    if listed.host.online != Some(true) {
                        listed.host.online = Some(false);
                    }
                    listed.problem = Some(Unreached {
                        message: printable_line(&problem.message).into_owned(),
                        ..problem
                    });
                }
                Err(error) => listed.problem = Some(error.to_string().into()),
            }
        }
    }
    if flag(args, "--json") {
        let hosts: Vec<_> = listed.iter().map(Listed::json).collect();
        let all = json!({ "hosts": hosts, "complete": complete, "problems": known.problems });
        switchy_process::println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(0);
    }
    print(&listed);
    for problem in &known.problems {
        switchy_process::eprintln!("{}", printable_line(problem));
    }
    Ok(0)
}

fn print(listed: &[Listed]) {
    if listed.is_empty() {
        switchy_process::println!("No saved hosts. Pair one with `bmux connect --pair`.");
        return;
    }
    let known = |answer, yes, no| match answer {
        Some(true) => yes,
        Some(false) => no,
        None => "-",
    };
    switchy_process::println!(
        "{:<24} {:<8} {:<8} {:<16} {:<9} LAST PATH",
        "HOST",
        "HOW",
        "ONLINE",
        "SYSTEM",
        "COMMANDS"
    );
    for host in listed {
        let system = host.fact.as_ref().map_or_else(
            || "-".to_owned(),
            |fact| format!("{} {}", fact.about.system, fact.about.processor),
        );
        switchy_process::println!(
            "{:<24} {:<8} {:<8} {:<16} {:<9} {}",
            printable_line(&host.host.name),
            printable_line(&host.host.how),
            known(host.host.online, "yes", "no"),
            printable_line(&system),
            known(host.may_run(), "yes", "no"),
            host.host.last_path.as_deref().unwrap_or("-")
        );
        if let Some(problem) = &host.problem {
            switchy_process::println!("  {}", problem.message);
        }
    }
}
