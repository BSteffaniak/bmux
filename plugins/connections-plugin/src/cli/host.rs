//! Host commands: `bmux remote enable|disable|pair|list|revoke|role`.
//! They call the running server's owner-local services over the local socket.
//! (`remote status` and `remote log` also work without a server: see
//! `status`.)
use super::{blocking, confirm, flag, json_line, option, positional, qr};
use bmux_client::BmuxClient;
use bmux_connections_plugin_api::hosting_types::{
    Device, DeviceRole, DeviceState, PairingEventKind,
};
use bmux_connections_plugin_api::pair_json::HostLine;
use bmux_connections_plugin_api::{hosting_admin_state, hosting_commands, hosting_identity};
use bmux_error::{Context, Result, bail, ensure};
use std::time::Duration;

const PAIR_TTL_SECS: u64 = 600;
const EVENT_WAIT_MS: u64 = 10_000;

pub(super) async fn connect(paths: &bmux_config::ConfigPaths) -> Result<BmuxClient> {
    let mut client = BmuxClient::connect_with_paths(paths, "bmux-remote-admin")
        .await
        .context("the bmux server for this runtime is not running; start bmux first")?;
    client.set_request_timeout(Duration::from_millis(EVENT_WAIT_MS + 15_000));
    Ok(client)
}

pub const fn role_name(role: DeviceRole) -> &'static str {
    match role {
        DeviceRole::Full => "full",
        DeviceRole::ViewOnly => "view-only",
    }
}

fn parse_role(text: &str) -> Result<DeviceRole> {
    match text {
        "full" => Ok(DeviceRole::Full),
        "view-only" => Ok(DeviceRole::ViewOnly),
        _ => bail!("role must be full or view-only"),
    }
}

pub(super) const fn state_name(state: DeviceState) -> &'static str {
    match state {
        DeviceState::Pending => "pending",
        DeviceState::Active => "active",
        DeviceState::Revoked => "revoked",
    }
}

pub(super) fn short(key: &str) -> &str {
    &key[..key.len().min(12)]
}

pub(super) fn ago(timestamp: Option<u64>) -> String {
    timestamp.map_or_else(
        || "never".to_owned(),
        |at| {
            let seconds = crate::trust::now_secs().saturating_sub(at);
            match seconds {
                0..60 => format!("{seconds}s ago"),
                60..3_600 => format!("{}m ago", seconds / 60),
                3_600..86_400 => format!("{}h ago", seconds / 3_600),
                _ => format!("{}d ago", seconds / 86_400),
            }
        },
    )
}

/// Prints the paired devices. A device with a live connection (`live_keys`)
/// shows `connected` rather than when it was last seen.
pub(super) fn print_devices(devices: &[Device], live_keys: &[&str]) {
    if devices.is_empty() {
        switchy_process::println!("No paired devices. Pair one with `bmux remote pair`.");
        return;
    }
    switchy_process::println!(
        "{:<20} {:<8} {:<10} {:<13} LAST SEEN",
        "NAME",
        "STATE",
        "ROLE",
        "KEY"
    );
    for device in devices {
        switchy_process::println!(
            "{:<20} {:<8} {:<10} {:<13} {}",
            device.name,
            state_name(device.state),
            role_name(device.role),
            short(&device.device_key),
            if live_keys.contains(&device.device_key.as_str()) {
                "connected".to_owned()
            } else {
                ago(device.last_seen)
            }
        );
    }
}

/// Run one host command.
pub async fn run(paths: &bmux_config::ConfigPaths, command: &str, args: &[String]) -> Result<i32> {
    let mut client = connect(paths).await?;
    match command {
        "remote-enable" => {
            if !flag(args, "--yes")
                && !blocking(|| {
                    confirm(
                        "Paired devices will be able to reach this machine's bmux sessions over the network. Continue? [y/N] ",
                    )
                })
                .await?
            {
                bail!("cancelled");
            }
            let status = hosting_commands::client::set_enabled(&mut client, true).await?;
            switchy_process::println!("Remote access enabled.");
            switchy_process::println!("Host key: {}", status.endpoint_id);
            switchy_process::println!("Pair a device with: bmux remote pair");
        }
        "remote-disable" => {
            hosting_commands::client::set_enabled(&mut client, false).await?;
            switchy_process::println!("Remote access disabled. Remote connections were closed.");
        }
        "remote-reset" => {
            if !flag(args, "--yes")
                && !blocking(|| {
                    confirm(
                        "Every paired device loses access and must forget and pair with this machine again. Continue? [y/N] ",
                    )
                })
                .await?
            {
                bail!("cancelled");
            }
            let status = hosting_identity::client::reset(&mut client).await?;
            switchy_process::println!("This machine has a new host key: {}", status.endpoint_id);
        }
        "remote-pair" => pair(&mut client, args).await?,
        "remote-list" => {
            let devices = hosting_admin_state::client::list_devices(&mut client).await?;
            let live = hosting_admin_state::client::live_connections(&mut client).await?;
            let live_keys: Vec<_> = live.iter().map(|live| live.device_key.as_str()).collect();
            print_devices(&devices, &live_keys);
        }
        "remote-revoke" => {
            let [device] = positional(args, &[])
                .try_into()
                .map_err(|_| bmux_error::err!("usage: bmux remote revoke <device>"))?;
            let device = hosting_commands::client::revoke_device(&mut client, device).await?;
            switchy_process::println!(
                "Revoked {} ({}). Its connections were closed.",
                device.name,
                short(&device.device_key)
            );
            // A device admitted as a peer is a cluster member's: it stays
            // revoked here, but the cluster still lists the member.
            if device.principal == crate::peer_trust::peer_principal(&device.device_key) {
                switchy_process::println!(
                    "It belongs to a cluster member, which stays revoked here; to remove it from the cluster too, run `bmux cluster member revoke <node-id>` (see `bmux cluster members`)."
                );
            }
        }
        "remote-role" => {
            let [device, role] = positional(args, &[]).try_into().map_err(|_| {
                bmux_error::err!("usage: bmux remote role <device> <full|view-only>")
            })?;
            let device =
                hosting_commands::client::set_device_role(&mut client, device, parse_role(&role)?)
                    .await?;
            switchy_process::println!("{} is now {}.", device.name, role_name(device.role));
        }
        _ => bail!("unknown remote command"),
    }
    Ok(0)
}

/// Show the link to a person, with a code for phones.
fn print_invitation(link: &str) {
    switchy_process::println!("Pairing link: {link}");
    // Phones get the https form: the bmux app opens it as a verified App
    // Link (no app chooser another app could claim), and its code works in
    // the app's own scanner too. The secret stays in the URL's fragment, which
    // never reaches a server.
    let phone_link = crate::link::web_link(link);
    switchy_process::println!("Phone link: {phone_link}");
    if let Some(code) = qr(&phone_link) {
        switchy_process::println!("{code}");
    }
    if let Ok(link) = crate::link::PairingLink::decode(link) {
        switchy_process::println!(
            "Host key: {} (the phone shows it before pairing; check that it matches)",
            short(&link.host_key.to_string())
        );
    }
    switchy_process::println!(
        "On the other device run: bmux connect --pair; on a phone, scan the code (or use Scan QR in the bmux app)"
    );
    switchy_process::println!(
        "The link works once and expires in {} minutes. Waiting for a device (Ctrl-C to stop)...",
        PAIR_TTL_SECS / 60
    );
}

async fn pair(client: &mut BmuxClient, args: &[String]) -> Result<()> {
    let role = option(args, "--role").map_or(Ok(DeviceRole::Full), |role| parse_role(&role))?;
    let name = option(args, "--name");
    ensure!(
        positional(args, &["--role", "--name"]).is_empty(),
        "usage: bmux remote pair [--role full|view-only] [--name NAME] [--json]"
    );
    let session =
        hosting_commands::client::begin_pairing(client, role, name, PAIR_TTL_SECS).await?;
    let json = flag(args, "--json");
    if json {
        json_line(&HostLine::Link { link: session.link })?;
    } else {
        print_invitation(&session.link);
    }
    // Ctrl-C ends the pairing session on the host too, so the link stops
    // working at once rather than when it expires. Where no interrupt can be
    // caught, Ctrl-C ends the command as before.
    let interrupt = bmux_plugin_sdk::rt::signal::Signal::new(
        bmux_plugin_sdk::rt::signal::SignalKind::Interrupt,
    )
    .ok();
    let result = match interrupt {
        Some(mut interrupt) => {
            let interrupted = async {
                // A closed listener delivers nothing more: wait on.
                if interrupt.recv().await.is_none() {
                    std::future::pending::<()>().await;
                }
            };
            let interrupted = switchy_async::select! {
                result = wait_for_requests(client, &session.session_id, role, json) => Some(result),
                () = interrupted => None,
            };
            if let Some(result) = interrupted {
                result
            } else {
                let _ =
                    hosting_commands::client::end_pairing(client, session.session_id.clone()).await;
                switchy_process::eprintln!("\nPairing cancelled; the link no longer works.");
                // A y/N prompt may be blocked reading the terminal, which no
                // future can cancel: end the process as Ctrl-C always did.
                switchy_process::exit(130);
            }
        }
        None => wait_for_requests(client, &session.session_id, role, json).await,
    };
    let _ = hosting_commands::client::end_pairing(client, session.session_id.clone()).await;
    result
}

/// Let the program reading the lines decide one request. Pairing ends either
/// way: a program that says no does not wait for another device.
async fn answer_request(
    client: &mut BmuxClient,
    session_id: &str,
    request_id: String,
    device_name: String,
    phrase: String,
) -> Result<()> {
    json_line(&HostLine::Request {
        device_name,
        phrase,
    })?;
    let approve = blocking(|| confirm("")).await.unwrap_or(false);
    let device = hosting_commands::client::decide_pairing(
        client,
        session_id.to_owned(),
        request_id,
        approve,
    )
    .await?
    .context("the device was rejected")?;
    json_line(&HostLine::Paired {
        device_name: device.name,
    })
}

async fn wait_for_requests(
    client: &mut BmuxClient,
    session_id: &str,
    role: DeviceRole,
    json: bool,
) -> Result<()> {
    loop {
        let event = hosting_commands::client::next_pairing_event(
            client,
            session_id.to_owned(),
            EVENT_WAIT_MS,
        )
        .await?;
        match event.kind {
            PairingEventKind::Idle => {}
            PairingEventKind::Withdrawn if json => {}
            PairingEventKind::Withdrawn => {
                switchy_process::println!("The waiting device disconnected.");
            }
            PairingEventKind::Ended => {
                if event.reason.as_deref() == Some("contested") {
                    bail!(
                        "more than one device used this pairing link, so pairing ended for all of them (the link may have been seen by someone else); run `bmux remote pair` again for a new link"
                    );
                }
                bail!(
                    "pairing ended ({}); run `bmux remote pair` again for a new link",
                    event.reason.as_deref().unwrap_or("expired")
                );
            }
            PairingEventKind::Request => {
                let request_id = event.request_id.context("pairing request without id")?;
                let name = event.device_name.unwrap_or_default();
                if json {
                    return answer_request(
                        client,
                        session_id,
                        request_id,
                        name,
                        event.phrase.unwrap_or_default(),
                    )
                    .await;
                }
                let key = event.device_key.unwrap_or_default();
                switchy_process::println!();
                switchy_process::println!("Device requesting access: {name} ({})", short(&key));
                switchy_process::println!(
                    "Compare this phrase on the other device: {}",
                    event.phrase.unwrap_or_default()
                );
                let question = format!(
                    "Approve this device with {} access? [y/N] ",
                    role_name(role)
                );
                let approve = blocking(move || confirm(&question)).await.unwrap_or(false);
                let device = hosting_commands::client::decide_pairing(
                    client,
                    session_id.to_owned(),
                    request_id,
                    approve,
                )
                .await?;
                if let Some(device) = device {
                    switchy_process::println!(
                        "Paired {} with {} access. Revoke it with `bmux remote revoke {}`.",
                        device.name,
                        role_name(device.role),
                        device.name
                    );
                    return Ok(());
                }
                switchy_process::println!("Rejected. Still waiting for a device...");
            }
        }
    }
}
