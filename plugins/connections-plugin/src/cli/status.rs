//! `bmux remote status [--json]` and `bmux remote log [--limit N] [--json]`.
//!
//! Both ask this runtime's server when it runs. Without one they still work:
//! status reads what this machine stored (hosting choice, host key, paired
//! devices) and this device's saved hosts, and the log reads the stored
//! audit log. Neither creates a server, socket, runtime directory or key.
use super::host::{ago, connect, print_devices, role_name, short, state_name};
use super::{CLIENT_PROFILE, flag, option, positional};
use crate::host::{explain_source, offline_trust};
use crate::service::{audit_event, device};
use bmux_cli_output::printable_line;
use bmux_client::BmuxClient;
use bmux_connections_plugin_api::hosting_types::{
    AuditEvent, AuditEventKind, Device, HostingStatus, LiveConnection, LiveObservation, Observation,
};
use bmux_connections_plugin_api::saved_host_types::SavedHost;
use bmux_connections_plugin_api::{
    hosting_admin_state, hosting_links, hosting_observe, hosting_state,
};
use bmux_error::{Result, ensure};
use bmux_plugin_sdk::NativeCommandContext;
use bmux_remote_transport::command::records::{Record, Records};
use bmux_remote_transport::command::{Ending, Stopped};
use serde_json::{Value, json};

const DEFAULT_LOG_LIMIT: u32 = 50;
/// Events of each endpoint or connection the text status shows.
const LATEST_EVENTS: usize = 20;
const MAX_LOG_LIMIT: u32 = 1_000;

/// The local server, when one runs for this runtime. Never starts one, and
/// never creates anything when its socket does not exist.
pub(super) async fn running_server(paths: &bmux_config::ConfigPaths) -> Option<BmuxClient> {
    #[cfg(unix)]
    if !switchy_fs::exists(paths.server_socket()) {
        return None;
    }
    connect(paths).await.ok()
}

/// The host side of status: from the server, or from stored state.
struct HostView {
    server_running: bool,
    status: HostingStatus,
    devices: Vec<Device>,
    live: Vec<LiveConnection>,
    /// Why the devices could not be read (for example, another runtime hosts).
    devices_note: Option<String>,
    /// What the hosting endpoint recorded; empty without a server.
    observation: Observation,
    /// How each live connection was made.
    live_observations: Vec<LiveObservation>,
    /// The hosting connector's report (`switchy_connect`), when the host
    /// serves links.
    links: Option<Value>,
    /// Every live link with its report.
    live_links: Vec<(hosting_links::LiveLink, Value)>,
}

async fn host_view(paths: &bmux_config::ConfigPaths) -> Result<HostView> {
    if let Some(mut client) = running_server(paths).await {
        let status = hosting_state::client::status(&mut client).await?;
        let devices = hosting_admin_state::client::list_devices(&mut client).await?;
        let live = hosting_admin_state::client::live_connections(&mut client).await?;
        let observation = hosting_observe::client::endpoint(&mut client).await?;
        let live_observations = hosting_observe::client::live_connections(&mut client).await?;
        // A server from before links has no such interface: no links.
        let links = hosting_links::client::connector(&mut client)
            .await
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str(&text).ok());
        let live_links = hosting_links::client::live_links(&mut client)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|live| {
                let report = serde_json::from_str(&live.report_json).unwrap_or(Value::Null);
                (live, report)
            })
            .collect();
        return Ok(HostView {
            server_running: true,
            status,
            devices,
            live,
            devices_note: None,
            observation,
            live_observations,
            links,
            live_links,
        });
    }
    let settings = crate::connector::remote_settings(paths)?;
    let stored = crate::host::stored(&paths.state_dir)?;
    let (devices, devices_note) = match offline_trust(&paths.state_dir, |trust| Ok(trust.list())) {
        Ok(devices) => (
            devices
                .unwrap_or_default()
                .into_iter()
                .map(device)
                .collect(),
            None,
        ),
        Err(error) => (Vec::new(), Some(format!("{error:#}"))),
    };
    Ok(HostView {
        server_running: false,
        status: HostingStatus {
            enabled: false,
            source: crate::host::source(&settings, stored.preference).to_owned(),
            endpoint_id: stored.host_key.map_or_default(|key| key.to_string()),
            bound_addrs: Vec::new(),
            relay_mode: crate::relay::name(&settings.relay).to_owned(),
            relay: None,
            relay_connected: false,
            relay_latency_ms: None,
            warning: None,
        },
        devices,
        live: Vec::new(),
        devices_note,
        observation: crate::observe::empty(),
        live_observations: Vec::new(),
        links: None,
        live_links: Vec::new(),
    })
}

/// This device's identity and saved hosts (the connecting side).
struct ClientView {
    device_key: Option<String>,
    saved_hosts: Vec<SavedHost>,
}

fn client_view(paths: &bmux_config::ConfigPaths) -> Result<ClientView> {
    let key_file = bmux_remote_transport::pairings::directory(&paths.state_dir)?
        .join("connections")
        .join("devices")
        .join(format!("{CLIENT_PROFILE}.key"));
    let device_key = if key_file.is_file() {
        Some(
            crate::identity::DeviceKey::load_or_create(&paths.state_dir, CLIENT_PROFILE)?
                .public()
                .to_string(),
        )
    } else {
        None
    };
    Ok(ClientView {
        device_key,
        saved_hosts: crate::connector::SavedHostConnector::new(paths.clone()).saved_hosts()?,
    })
}

pub async fn status(context: &NativeCommandContext) -> Result<i32> {
    let args = &context.arguments;
    ensure!(
        positional(args, &[]).is_empty(),
        "usage: bmux remote status [--json]"
    );
    let paths = super::paths(context);
    let host = host_view(&paths).await?;
    let client = client_view(&paths)?;
    if flag(args, "--json") {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&status_json(&host, &client))?
        );
    } else {
        print_status(&host, &client);
    }
    Ok(0)
}

fn device_json(device: &Device) -> Value {
    json!({
        "name": device.name,
        "device_key": device.device_key,
        "principal": device.principal.to_string(),
        "state": state_name(device.state),
        "role": role_name(device.role),
        "revision": device.revision,
        "approved_at": device.approved_at,
        "last_seen": device.last_seen,
    })
}

fn status_json(host: &HostView, client: &ClientView) -> Value {
    let status = &host.status;
    json!({
        "host": {
            "server_running": host.server_running,
            "enabled": status.enabled,
            "source": status.source,
            "reason": explain_source(status.enabled, &status.source),
            "endpoint_id": (!status.endpoint_id.is_empty()).then_some(&status.endpoint_id),
            "bound_addrs": status.bound_addrs,
            "relay_mode": status.relay_mode,
            "relay": status.relay,
            "relay_connected": status.relay_connected,
            "relay_latency_ms": status.relay_latency_ms,
            "warning": status.warning,
            "observation": crate::observe::to_json(&host.observation),
            "devices": host.devices.iter().map(device_json).collect::<Vec<_>>(),
            "devices_unavailable": host.devices_note,
            "live_connections": host.live.iter().map(|live| json!({
                "device_key": live.device_key,
                "name": live.name,
                "path": live.path,
                "rtt_ms": live.rtt_ms,
                "connected_secs": live.connected_secs,
                "paths": live.paths.iter().map(|path| json!({
                    "kind": path.kind,
                    "remote": path.remote,
                    "rtt_ms": path.rtt_ms,
                    "selected": path.selected,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "live_observations": host.live_observations.iter().map(|live| json!({
                "device_key": live.device_key,
                "name": live.name,
                "connected_secs": live.connected_secs,
                "observation": crate::observe::to_json(&live.observation),
            })).collect::<Vec<_>>(),
            "links": host.links,
            "live_links": host.live_links.iter().map(|(live, report)| json!({
                "device_key": live.device_key,
                "name": live.name,
                "connected_secs": live.connected_secs,
                "link": report,
            })).collect::<Vec<_>>(),
        },
        "client": {
            "device_key": client.device_key,
            "saved_hosts": client.saved_hosts.iter().map(|saved| json!({
                "alias": saved.alias,
                "host_key": saved.host_key,
                "last_path": saved.last_path,
            })).collect::<Vec<_>>(),
        },
    })
}

/// The host's live remote connections, each with its open paths when there are several.
fn print_live(live: &[LiveConnection]) {
    if live.is_empty() {
        switchy_process::println!("No live remote connections.");
    } else {
        switchy_process::println!("Live connections:");
        for connection in live {
            switchy_process::println!(
                "  {} ({}) via {}{}, connected {}s",
                connection.name,
                short(&connection.device_key),
                connection.path,
                connection
                    .rtt_ms
                    .map_or_else(String::new, |rtt| format!(", rtt {rtt}ms")),
                connection.connected_secs
            );
            if connection.paths.len() > 1 {
                for path in &connection.paths {
                    switchy_process::println!(
                        "      {} {} rtt {}ms{}",
                        path.kind,
                        path.remote,
                        path.rtt_ms,
                        if path.selected { " (selected)" } else { "" }
                    );
                }
            }
        }
    }
}

/// How each live connection was made.
fn print_live_observations(live: &[LiveObservation]) {
    for connection in live {
        crate::observe::print(
            &format!(
                "How {} ({}) connected, {}s ago",
                connection.name,
                short(&connection.device_key),
                connection.connected_secs
            ),
            "",
            &connection.observation,
            Some(LATEST_EVENTS),
        );
    }
}

fn print_status(host: &HostView, client: &ClientView) {
    let status = &host.status;
    if !host.server_running {
        switchy_process::println!(
            "bmux server: not running for this runtime (showing stored state)"
        );
    }
    switchy_process::println!(
        "Remote access: {} ({})",
        if status.enabled {
            "enabled"
        } else {
            "disabled"
        },
        status.source
    );
    switchy_process::println!("  {}", explain_source(status.enabled, &status.source));
    if status.endpoint_id.is_empty() {
        switchy_process::println!("Host key: none yet (created when this machine first hosts)");
    } else {
        switchy_process::println!("Host key: {}", status.endpoint_id);
    }
    if !status.bound_addrs.is_empty() {
        switchy_process::println!("Bound: {}", status.bound_addrs.join(", "));
    }
    let relay = match (&status.relay, status.enabled) {
        (Some(url), _) => format!(
            " ({url}, {}{})",
            if status.relay_connected {
                "connected"
            } else {
                "not connected"
            },
            status
                .relay_latency_ms
                .map_or_else(String::new, |ms| format!(", latency {ms}ms"))
        ),
        (None, true) if status.relay_mode != "disabled" => " (no home relay yet)".to_owned(),
        (None, _) => String::new(),
    };
    switchy_process::println!("Relay: {}{relay}", status.relay_mode);
    if let Some(warning) = &status.warning {
        switchy_process::println!("Warning: {warning}");
    }
    crate::observe::print(
        "Hosting endpoint",
        "",
        &host.observation,
        Some(LATEST_EVENTS),
    );
    switchy_process::println!();
    if let Some(note) = &host.devices_note {
        switchy_process::println!("Paired devices unavailable: {note}");
    } else {
        let live_keys: Vec<_> = host
            .live
            .iter()
            .map(|live| live.device_key.as_str())
            .collect();
        print_devices(&host.devices, &live_keys);
    }
    if host.server_running {
        switchy_process::println!();
        print_live(&host.live);
        print_live_observations(&host.live_observations);
        for (live, report) in &host.live_links {
            crate::observe_links::print_link(
                &format!(
                    "Link from {} ({}), {}s",
                    live.name,
                    short(&live.device_key),
                    live.connected_secs
                ),
                report,
            );
        }
        if let Some(links) = &host.links {
            crate::observe_links::print_connector("Hosting endpoints (links)", links);
        }
    }
    switchy_process::println!();
    match &client.device_key {
        Some(key) => switchy_process::println!("This device: {key}"),
        None => switchy_process::println!(
            "This device: no device key yet (created when it first pairs)"
        ),
    }
    if client.saved_hosts.is_empty() {
        switchy_process::println!("No saved hosts. Pair one with `bmux connect --pair`.");
    } else {
        switchy_process::println!("Saved hosts:");
        for saved in &client.saved_hosts {
            switchy_process::println!(
                "  {:<20} {:<13} last path {}",
                saved.alias,
                short(&saved.host_key),
                saved.last_path.as_deref().unwrap_or("-")
            );
        }
    }
}

pub async fn log(context: &NativeCommandContext) -> Result<i32> {
    let args = &context.arguments;
    ensure!(
        positional(args, &["--limit"]).is_empty(),
        "usage: bmux remote log [--limit N] [--json]"
    );
    let limit = option(args, "--limit").map_or(Ok(DEFAULT_LOG_LIMIT), |text| {
        text.parse::<u32>()
            .ok()
            .filter(|limit| (1..=MAX_LOG_LIMIT).contains(limit))
            .ok_or_else(|| bmux_error::err!("--limit takes 1..={MAX_LOG_LIMIT}"))
    })?;
    let paths = super::paths(context);
    let events = if let Some(mut client) = running_server(&paths).await {
        hosting_admin_state::client::audit_log(&mut client, limit).await?
    } else {
        offline_trust(&paths.state_dir, |trust| trust.audit(limit as usize))?
            .unwrap_or_default()
            .into_iter()
            .map(audit_event)
            .collect()
    };
    // Commands have their own record: where a command runs, whichever bmux runs it.
    let commands = if Records::exist(&paths.state_dir) {
        Records::open(&paths.state_dir)?.newest(limit as usize)?
    } else {
        Vec::new()
    };
    let entries = merged(events, commands, limit as usize);
    if flag(args, "--json") {
        let entries: Vec<_> = entries.iter().map(Entry::json).collect();
        switchy_process::println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(0);
    }
    if entries.is_empty() {
        switchy_process::println!("No remote access events.");
        return Ok(0);
    }
    switchy_process::println!(
        "{:<10} {:<14} {:<20} {:<10} DETAIL",
        "WHEN",
        "EVENT",
        "DEVICE",
        "ROLE"
    );
    for entry in &entries {
        entry.print();
    }
    Ok(0)
}

/// A line of the audit log.
enum Entry {
    Event(AuditEvent),
    Command(Record),
}

/// The newest `limit` of both, oldest first, as each of them is.
fn merged(events: Vec<AuditEvent>, commands: Vec<Record>, limit: usize) -> Vec<Entry> {
    let mut entries: Vec<_> = events.into_iter().map(Entry::Event).collect();
    entries.extend(commands.into_iter().map(Entry::Command));
    entries.sort_by_key(Entry::at);
    entries.drain(..entries.len().saturating_sub(limit));
    entries
}

impl Entry {
    const fn at(&self) -> u64 {
        match self {
            Self::Event(event) => event.at,
            Self::Command(command) => command.started_at,
        }
    }

    fn json(&self) -> Value {
        match self {
            Self::Event(event) => event_json(event),
            Self::Command(command) => json!({
                "at": command.started_at,
                "kind": "command",
                "device_key": (!command.device_key.is_empty()).then_some(&command.device_key),
                "device_name": command.device_name,
                "role": crate::host::role_name(command.role),
                "detail": command_detail(command),
                "id": command.id,
                "program": command.program,
                "ended_at": command.ended_at,
                "ending": command.ending,
                "stopped": command.stopped,
                "refused": command.refused,
            }),
        }
    }

    fn print(&self) {
        let (at, kind, device, role, detail) = match self {
            Self::Event(event) => (
                event.at,
                kind_name(event.kind),
                event
                    .device_name
                    .clone()
                    .or_else(|| event.device_key.as_deref().map(|key| short(key).to_owned()))
                    .unwrap_or_else(|| "-".to_owned()),
                event.role.map_or("-", role_name),
                event.detail.clone().unwrap_or_default(),
            ),
            Self::Command(command) => (
                command.started_at,
                "command",
                printable_line(&command.device_name).into_owned(),
                crate::host::role_name(command.role),
                printable_line(&command_detail(command)).into_owned(),
            ),
        };
        switchy_process::println!(
            "{:<10} {kind:<14} {device:<20} {role:<10} {detail}",
            ago(Some(at))
        );
    }
}

/// What ran and how it went; its arguments are never kept.
fn command_detail(command: &Record) -> String {
    let program = &command.program;
    if let Some(refused) = &command.refused {
        return format!("{program}: not started, {}", refused.message);
    }
    let ended = match command.ending {
        None => return format!("{program}: running"),
        Some(Ending::Exited { code }) => format!("{program}: exited with {code}"),
        Some(Ending::Signalled { signal }) => format!("{program}: ended by signal {signal}"),
        Some(Ending::Unknown) => {
            return format!("{program}: nobody saw how it ended, and it may still run");
        }
    };
    match command.stopped {
        Some(Stopped::ConnectionLost) => ended + " after the connection was lost",
        Some(Stopped::Asked) => ended + " as asked",
        _ => ended,
    }
}

const fn kind_name(kind: AuditEventKind) -> &'static str {
    match kind {
        AuditEventKind::Paired => "paired",
        AuditEventKind::PairRejected => "pair-rejected",
        AuditEventKind::Revoked => "revoked",
        AuditEventKind::RoleChanged => "role-changed",
        AuditEventKind::Connected => "connected",
        AuditEventKind::Disconnected => "disconnected",
        AuditEventKind::Refused => "refused",
    }
}

fn event_json(event: &AuditEvent) -> Value {
    json!({
        "at": event.at,
        "kind": kind_name(event.kind),
        "device_key": event.device_key,
        "device_name": event.device_name,
        "role": event.role.map(role_name),
        "detail": event.detail,
    })
}
