//! Client commands: `bmux connect --pair`, `bmux connect <host> [session]`,
//! `bmux remote hosts|rename|forget`, and the saved-host picker of a bare
//! `bmux connect`. None of them needs or starts a server.
use super::{CLIENT_PROFILE, flag, option, positional, prompt};
use crate::identity::DeviceKey;
use crate::known_hosts::{KnownHost, KnownHosts, valid_alias};
use crate::paired_hosts::{PairRequest, PairedHosts};
use crate::transport::manager::{ConnectionManager, HostRoute, Refused};
use bmux_connections_plugin_api::pair_json::DeviceLine;
use bmux_error::{Context, Result, bail, ensure};
use bmux_plugin::{HostRuntimeApi, TypedServiceCaller};
use bmux_plugin_sdk::{CoreCliCommandRequest, NativeCommandContext};
use switchy_process::IsTerminal;
use std::sync::Arc;
use std::time::Duration;

const CONNECT_VALUE_FLAGS: &[&str] = &["--name", "--device-name"];

/// Run `attach --target <alias> [session]` through the core CLI. The attach
/// blocks for the whole session, so it runs on the blocking pool; the core
/// command drives it on this process's runtime.
async fn attach(context: &NativeCommandContext, alias: &str, session: Option<&str>) -> Result<i32> {
    let mut arguments = vec!["--target".to_owned(), alias.to_owned()];
    arguments.extend(session.map(ToOwned::to_owned));
    let caller = TypedServiceCaller::from_command_context(context);
    let response = super::blocking(move || {
        Ok(
            caller.core_cli_command_run_path(&CoreCliCommandRequest::new(
                vec!["attach".to_owned()],
                arguments,
            ))?,
        )
    })
    .await?;
    if let Some(error) = response.error {
        bail!("{error}");
    }
    Ok(response.exit_code)
}

pub async fn connect(context: &NativeCommandContext) -> Result<i32> {
    let args = &context.arguments;
    let paths = super::paths(context);
    let positions = positional(args, CONNECT_VALUE_FLAGS);
    if flag(args, "--pair") {
        ensure!(
            positions.is_empty(),
            "`bmux connect --pair` takes no host; paste the link at the prompt"
        );
        let alias = pair_interactively(
            &paths,
            option(args, "--name"),
            option(args, "--device-name"),
            flag(args, "--json"),
        )
        .await?;
        if flag(args, "--json") {
            return Ok(0);
        }
        return attach(context, &alias, None).await;
    }
    ensure!(
        option(args, "--name").is_none()
            && option(args, "--device-name").is_none()
            && !flag(args, "--json"),
        "--name, --device-name and --json are only used with --pair"
    );
    let hosts = KnownHosts::open(&paths.state_dir, CLIENT_PROFILE)?;
    let Some(alias) = positions.first() else {
        let saved = hosts.list()?;
        if saved.is_empty() {
            bail!("no saved hosts; pair one with `bmux connect --pair`");
        }
        if !switchy_process::stdin().is_terminal() {
            bail!(
                "choose a host: bmux connect <host> [session]\nSaved hosts: {}",
                saved.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        let alias = pick_host(&paths, saved).await?;
        return attach(context, &alias, None).await;
    };
    ensure!(positions.len() <= 2, "usage: bmux connect <host> [session]");
    hosts
        .get(alias)?
        .with_context(|| format!("no saved host named '{alias}'; see `bmux remote hosts`"))?;
    attach(context, alias, positions.get(1).map(String::as_str)).await
}

/// How long the picker waits for each saved host to answer.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Whether a saved host answers now: its link, or a QUIC connection to it
/// (kept in this process's connection manager, so the attach that follows
/// reuses it).
async fn probe(manager: Arc<ConnectionManager>, host: KnownHost) -> String {
    let Ok(host_key) = host
        .host_key
        .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
    else {
        return "invalid host key".to_owned();
    };
    let route = HostRoute {
        host_key,
        addrs: host.addrs,
        relay: host.relay,
    };
    match manager.reach(&route, PROBE_TIMEOUT).await {
        Ok((path, rtt)) => format!(
            "online ({path}{})",
            rtt.map_or_else(String::new, |rtt| format!(", rtt {}ms", rtt.as_millis()))
        ),
        Err(error) => error
            .chain()
            .find_map(|cause| cause.downcast_ref::<Refused>())
            .map_or_else(
                || "offline".to_owned(),
                |refused| format!("refused: {refused}"),
            ),
    }
}

/// Offer the saved hosts with their online state; returns the chosen alias.
async fn pick_host(
    paths: &bmux_config::ConfigPaths,
    saved: std::collections::BTreeMap<String, KnownHost>,
) -> Result<String> {
    let device = DeviceKey::load_or_create(&paths.state_dir, CLIENT_PROFILE)?;
    let manager =
        ConnectionManager::shared(device.secret(), &crate::connector::client_transport(paths)?);
    switchy_process::println!("Checking {} saved host(s)...", saved.len());
    let probes: Vec<_> = saved
        .iter()
        .map(|(alias, host)| {
            (
                alias.clone(),
                bmux_plugin_sdk::rt::spawn_named(
                    "connections-host-probe",
                    probe(Arc::clone(&manager), host.clone()),
                ),
            )
        })
        .collect();
    let mut aliases = Vec::with_capacity(probes.len());
    switchy_process::println!("Saved hosts:");
    for (index, (alias, probe)) in probes.into_iter().enumerate() {
        let state = probe.await.unwrap_or_else(|_| "unknown".to_owned());
        switchy_process::println!("  {}) {alias:<20} {state}", index + 1);
        aliases.push(alias);
    }
    let count = aliases.len();
    let answer = super::blocking(move || prompt(&format!("Host [1-{count}]: "), false)).await?;
    if let Some(alias) = aliases.iter().find(|alias| **alias == answer) {
        return Ok(alias.clone());
    }
    answer
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .and_then(|index| aliases.get(index).cloned())
        .with_context(|| format!("no saved host '{answer}'"))
}

/// Pair with the host whose link is pasted at a hidden prompt; returns the alias.
/// With `json`, a program gives the link on standard input and reads
/// [`DeviceLine`]s.
async fn pair_interactively(
    paths: &bmux_config::ConfigPaths,
    alias: Option<String>,
    device_name: Option<String>,
    json: bool,
) -> Result<String> {
    if let Some(alias) = &alias {
        valid_alias(alias)?;
    }
    let label = if json {
        ""
    } else {
        "Pairing link (input hidden): "
    };
    let link = super::blocking(move || prompt(label, true)).await?;
    let request = PairRequest {
        link,
        alias,
        device_name: device_name.unwrap_or_else(crate::machine_name::machine_name),
    };
    let (saved, route) = PairedHosts::new(paths.clone())
        .pair_with_route(request, |phrase| {
            if json {
                let _ = super::json_line(&DeviceLine::Phrase {
                    phrase: phrase.to_string(),
                });
                return;
            }
            switchy_process::println!("Verify on the host: {phrase}");
            switchy_process::println!("Waiting for the host owner to approve...");
        })
        .await?;
    if json {
        super::json_line(&DeviceLine::Paired {
            alias: saved.alias.clone(),
            host_key: saved.host_key,
        })?;
        return Ok(saved.alias);
    }
    if let Some(failure) = &route.primary_failure {
        switchy_process::println!(
            "Paired through {} (the primary route failed: {failure}).",
            route.describe()
        );
    }
    switchy_process::println!("Paired. Saved host: {}", saved.alias);
    Ok(saved.alias)
}

pub fn hosts(context: &NativeCommandContext) -> Result<i32> {
    let paths = super::paths(context);
    let hosts = KnownHosts::open(&paths.state_dir, CLIENT_PROFILE)?.list()?;
    if hosts.is_empty() {
        switchy_process::println!("No saved hosts. Pair one with `bmux connect --pair`.");
        return Ok(0);
    }
    switchy_process::println!("{:<20} {:<13} {:<10} LAST PATH", "HOST", "HOST KEY", "ROLE");
    for (alias, host) in hosts {
        switchy_process::println!(
            "{alias:<20} {:<13} {:<10} {}",
            &host.host_key[..host.host_key.len().min(12)],
            host.role.map_or("-", crate::host::role_name),
            host.last_path.as_deref().unwrap_or("-")
        );
    }
    Ok(0)
}

pub fn rename(context: &NativeCommandContext) -> Result<i32> {
    let paths = super::paths(context);
    let [old, new] = positional(&context.arguments, &[])
        .try_into()
        .map_err(|_| bmux_error::err!("usage: bmux remote rename <old> <new>"))?;
    KnownHosts::open(&paths.state_dir, CLIENT_PROFILE)?.rename(&old, &new)?;
    switchy_process::println!("Renamed saved host {old} to {new}.");
    Ok(0)
}

pub fn forget(context: &NativeCommandContext) -> Result<i32> {
    let paths = super::paths(context);
    let [alias] = positional(&context.arguments, &[])
        .try_into()
        .map_err(|_| bmux_error::err!("usage: bmux remote forget <host>"))?;
    KnownHosts::open(&paths.state_dir, CLIENT_PROFILE)?.forget(&alias)?;
    switchy_process::println!(
        "Forgot {alias} on this device. The host still lists this device until its owner runs `bmux remote revoke`."
    );
    Ok(0)
}
