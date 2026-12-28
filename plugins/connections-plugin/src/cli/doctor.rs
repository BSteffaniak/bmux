//! `bmux remote doctor <host> [--json] [--timeout SECS]`: diagnose the path to
//! a saved host step by step (resolve, endpoint, relay, dial, handshake,
//! delegate, hello, a typed round trip, the settled path, round-trip latency), timing
//! each, and name the first failure:
//! unknown host, host offline, device revoked or not paired, host key
//! changed, relay unreachable, or incompatible version. Then what the
//! endpoint and the connection recorded on the way (relays connecting or
//! refusing, each dial attempt and its outcome, paths opening and the
//! connection going direct) and what the transport knows beyond that, so a
//! slow or relayed connection can be explained. With links on, a last step
//! dials this device's link to the host (see
//! `bmux_remote_transport::transport::links`) and shows its routes, how it
//! scored them, its switches and throttling, and this device's homes. Runs
//! without a local server and never changes the saved host.
use super::{CLIENT_PROFILE, flag, option, positional};
use crate::config::RelayPolicy;
use crate::identity::DeviceKey;
use crate::transport::manager::{
    ClientTransport, ConnectionManager, SESSION_IDLE_TIMEOUT, refused, unsupported_protocol,
};
use crate::transport::{
    PathInfo, SESSION_ALPN, SESSION_V2_ALPN, close, delegation, describe_paths, endpoint_addr,
    erased, path_of, paths_of,
};
use bmux_client::{BmuxClient, ClientError};
use bmux_connections_plugin_api::hosting_state;
use bmux_connections_plugin_api::hosting_types::Observation;
use bmux_error::Result;
use bmux_ipc::compression_policy::{CompressionPolicy, ConnectionLocality};
use bmux_plugin_sdk::NativeCommandContext;
use bmux_remote_transport::transport::links::StreamKind;
use serde_json::{Value, json};
use std::time::Duration;
use switchy_time::Instant;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const RELAY_WAIT: Duration = Duration::from_secs(5);
/// How long to watch a relayed connection for a direct path: hole punching
/// usually succeeds within a few seconds of the handshake.
const PATH_SETTLE: Duration = Duration::from_secs(5);
/// How often to look at the connection's paths while it settles.
const PATH_POLL: Duration = Duration::from_millis(100);
/// Typed round trips timed for the latency step.
const LATENCY_SAMPLES: usize = 5;

/// Why the diagnosis stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    UnknownHost,
    HostOffline,
    DeviceRevoked,
    DeviceNotPaired,
    HostKeyChanged,
    RelayUnreachable,
    IncompatibleVersion,
    Failed,
}

impl Failure {
    const fn code(self) -> &'static str {
        match self {
            Self::UnknownHost => "unknown_host",
            Self::HostOffline => "host_offline",
            Self::DeviceRevoked => "device_revoked",
            Self::DeviceNotPaired => "device_not_paired",
            Self::HostKeyChanged => "host_key_changed",
            Self::RelayUnreachable => "relay_unreachable",
            Self::IncompatibleVersion => "incompatible_version",
            Self::Failed => "failed",
        }
    }
}

struct Step {
    name: &'static str,
    ok: bool,
    elapsed: Duration,
    detail: String,
}

struct Report {
    host: String,
    steps: Vec<Step>,
    path: Option<&'static str>,
    rtt: Option<Duration>,
    /// Every open path once the connection settled.
    paths: Vec<PathInfo>,
    /// Median of the timed typed round trips.
    round_trip: Option<Duration>,
    failure: Option<(Failure, String)>,
    /// What this device's endpoint recorded, kept even when the dial failed.
    endpoint: Option<Observation>,
    /// What the connection recorded, once there was one.
    connection: Option<Observation>,
    /// The link to the host (`switchy_connect`'s report), when links are on
    /// and the host serves them.
    link: Option<Value>,
    /// This device's link connector (its homes' endpoints, counters).
    links: Option<Value>,
}

impl Report {
    fn pass(&mut self, name: &'static str, started: Instant, detail: impl Into<String>) {
        self.steps.push(Step {
            name,
            ok: true,
            elapsed: started.elapsed(),
            detail: detail.into(),
        });
    }

    /// Record a failed step that ends the diagnosis with `failure`.
    fn fail(
        &mut self,
        name: &'static str,
        started: Instant,
        failure: Failure,
        message: String,
    ) -> Stop {
        self.steps.push(Step {
            name,
            ok: false,
            elapsed: started.elapsed(),
            detail: message.clone(),
        });
        self.failure = Some((failure, message));
        Stop
    }
}

/// The diagnosis stopped at a failure recorded in the report.
struct Stop;

pub async fn run(context: &NativeCommandContext) -> Result<i32> {
    let args = &context.arguments;
    let [host] = positional(args, &["--timeout"]).try_into().map_err(|_| {
        bmux_error::err!("usage: bmux remote doctor <host> [--json] [--timeout SECS]")
    })?;
    let timeout = option(args, "--timeout").map_or(Ok(DEFAULT_TIMEOUT), |text| {
        text.parse::<u64>()
            .ok()
            .filter(|secs| (1..=120).contains(secs))
            .map(Duration::from_secs)
            .ok_or_else(|| bmux_error::err!("--timeout takes 1..=120 seconds"))
    })?;
    let paths = super::paths(context);
    let mut report = Report {
        host,
        steps: Vec::new(),
        path: None,
        rtt: None,
        paths: Vec::new(),
        round_trip: None,
        failure: None,
        endpoint: None,
        connection: None,
        link: None,
        links: None,
    };
    let _ = diagnose(&paths, timeout, &mut report).await;
    if flag(args, "--json") {
        switchy_process::println!("{}", serde_json::to_string_pretty(&report_json(&report))?);
    } else {
        print_report(&report);
    }
    Ok(i32::from(report.failure.is_some()))
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn report_json(report: &Report) -> Value {
    json!({
        "host": report.host,
        "ok": report.failure.is_none(),
        "failure": report.failure.as_ref().map(|(failure, message)| json!({
            "kind": failure.code(),
            "message": message,
        })),
        "path": report.path,
        "rtt_ms": report.rtt.map(millis),
        "round_trip_ms": report.round_trip.map(millis),
        "paths": report.paths.iter().map(|path| json!({
            "kind": path.kind,
            "remote": path.remote,
            "rtt_ms": millis(path.rtt),
            "selected": path.selected,
        })).collect::<Vec<_>>(),
        "steps": report.steps.iter().map(|step| json!({
            "step": step.name,
            "ok": step.ok,
            "ms": millis(step.elapsed),
            "detail": step.detail,
        })).collect::<Vec<_>>(),
        "endpoint": report.endpoint.as_ref().map(crate::observe::to_json),
        "connection": report.connection.as_ref().map(crate::observe::to_json),
        "link": report.link,
        "links": report.links,
    })
}

fn print_report(report: &Report) {
    switchy_process::println!("Diagnosing {}:", report.host);
    for step in &report.steps {
        switchy_process::println!(
            "  {:<4} {:<10} {:>6} ms  {}",
            if step.ok { "ok" } else { "FAIL" },
            step.name,
            millis(step.elapsed),
            step.detail
        );
    }
    match &report.failure {
        None => switchy_process::println!(
            "{} is reachable{}.",
            report.host,
            match (report.path, report.rtt) {
                (Some(path), Some(rtt)) => format!(" via {path}, rtt {}ms", millis(rtt)),
                (Some(path), None) => format!(" via {path}"),
                _ => String::new(),
            } + &report
                .round_trip
                .map_or_else(String::new, |rt| format!(", round trip {}ms", millis(rt)))
        ),
        Some((failure, message)) => {
            switchy_process::println!("Problem ({}): {message}", failure.code());
        }
    }
    for (title, observation) in [
        ("This device's endpoint", &report.endpoint),
        ("The connection", &report.connection),
    ] {
        if let Some(observation) = observation {
            crate::observe::print(title, "", observation, None);
        }
    }
    if let Some(link) = &report.link {
        crate::observe_links::print_link("The link", link);
    }
    if let Some(links) = &report.links {
        crate::observe_links::print_connector("This device's homes (links)", links);
    }
}

/// Classify a dial or handshake error.
fn classify_connect(alias: &str, error: &str, relay_ok: Option<bool>) -> (Failure, String) {
    let lower = error.to_ascii_lowercase();
    if lower.contains("invalid peer certificate") {
        return (
            Failure::HostKeyChanged,
            format!("{:#}", crate::known_hosts::host_key_changed(alias)),
        );
    }
    if lower.contains("application protocol")
        || lower.contains("applicationprotocol")
        || lower.contains("known protocol")
    {
        return (
            Failure::IncompatibleVersion,
            format!(
                "{alias} does not speak this device's remote protocol ({} or {}); update bmux on both machines",
                String::from_utf8_lossy(SESSION_V2_ALPN),
                String::from_utf8_lossy(SESSION_ALPN)
            ),
        );
    }
    if relay_ok == Some(false) {
        return (
            Failure::RelayUnreachable,
            format!(
                "the relay is unreachable from this device and {alias} did not answer on its direct addresses; check the network or the relay settings (`remote.relay`)"
            ),
        );
    }
    (
        Failure::HostOffline,
        format!(
            "{alias} did not answer: it is offline, unreachable from this network, or has remote access disabled (`bmux remote status` on the host)"
        ),
    )
}

/// What the resolve step found.
struct Resolved {
    known: crate::known_hosts::KnownHost,
    host_key: bmux_plugin_sdk::rt::quic::PublicKey,
    device: DeviceKey,
    transport: ClientTransport,
}

/// Run the steps in order, recording each; stops at the first failure.
async fn diagnose(
    paths: &bmux_config::ConfigPaths,
    timeout: Duration,
    report: &mut Report,
) -> std::result::Result<(), Stop> {
    let resolved = resolve(paths, report)?;
    let endpoint = bind(&resolved, report).await?;
    let result = connect_and_call(&resolved, &endpoint, timeout, report).await;
    report.endpoint = Some(crate::observe::typed(&endpoint.observation()));
    // Whether or not the plain steps got through: a link may reach the host
    // through another home.
    link_step(&resolved, timeout, report).await;
    result
}

/// How long the link step waits for routes through every home to join.
const LINK_SETTLE: Duration = Duration::from_secs(5);

/// The link step: this device's link to the host, once its routes settled.
/// A failure here is reported but does not end the diagnosis (the plain
/// steps decide it).
async fn link_step(resolved: &Resolved, timeout: Duration, report: &mut Report) {
    if !resolved.transport.links {
        return;
    }
    let started = Instant::now();
    let manager = ConnectionManager::shared(resolved.device.secret(), &resolved.transport);
    let route = crate::transport::manager::HostRoute {
        host_key: resolved.host_key,
        addrs: resolved.known.addrs.clone(),
        relay: resolved.known.relay.clone(),
    };
    match manager.link(&route, timeout).await {
        Ok(Some(link)) => {
            let homes = crate::relay::relays(&resolved.transport.relay)
                .relay_homes()
                .len();
            let deadline = Instant::now() + LINK_SETTLE;
            while link.report().routes.len() < homes && Instant::now() < deadline {
                bmux_plugin_sdk::rt::time::sleep(PATH_POLL).await;
            }
            let link_report = link.report_json();
            let routes = crate::observe_links::route_lines(&link_report);
            // Whether forwarded streams ride the link too (and so survive
            // its route changes), or a plain `bmux/forward/1` connection.
            let forwards = match link.accepts(StreamKind::Forward).await {
                Ok(true) => "forwards go over the link",
                Ok(false) => "forwards use bmux/forward/1 (the host takes none on links)",
                Err(_) => "the host did not say whether it takes forwards on links",
            };
            report.pass(
                "link",
                started,
                format!(
                    "{} of {homes} home(s): {}; {forwards}",
                    routes.len(),
                    routes.join("; ")
                ),
            );
            report.link = Some(link_report);
        }
        Ok(None) => report.pass(
            "link",
            started,
            "the host does not serve links; sessions use bmux/session/2",
        ),
        Err(error) => report.steps.push(Step {
            name: "link",
            ok: false,
            elapsed: started.elapsed(),
            detail: format!("{error:#}"),
        }),
    }
    if let Ok(dialer) = manager.dialer().await {
        report.links = serde_json::to_value(dialer.report()).ok();
    }
}

/// The steps over `endpoint`: relay, handshake, then the calls.
async fn connect_and_call(
    resolved: &Resolved,
    endpoint: &bmux_plugin_sdk::rt::quic::Endpoint,
    timeout: Duration,
    report: &mut Report,
) -> std::result::Result<(), Stop> {
    let relay_ok = relay(&resolved.transport, endpoint, timeout, report).await;
    let connection = handshake(resolved, endpoint, relay_ok, timeout, report).await?;
    let result = admit_and_call(resolved, &connection, timeout, report).await;
    report.connection = Some(crate::observe::typed(&connection.observation()));
    connection.close(close::DONE, b"doctor done");
    result
}

/// Step 1, resolve: the saved host, this device's key and endpoint settings.
fn resolve(
    paths: &bmux_config::ConfigPaths,
    report: &mut Report,
) -> std::result::Result<Resolved, Stop> {
    let started = Instant::now();
    let alias = report.host.clone();
    let connector = crate::connector::SavedHostConnector::new(paths.clone());
    let known = match connector.saved(&alias) {
        Ok(Some(known)) => known,
        Ok(None) => {
            return Err(report.fail(
                "resolve",
                started,
                Failure::UnknownHost,
                format!("no saved host named '{alias}'; see `bmux remote hosts`"),
            ));
        }
        Err(error) => {
            return Err(report.fail("resolve", started, Failure::Failed, format!("{error:#}")));
        }
    };
    let Ok(host_key) = known
        .host_key
        .parse::<bmux_plugin_sdk::rt::quic::PublicKey>()
    else {
        return Err(report.fail(
            "resolve",
            started,
            Failure::Failed,
            format!("saved host '{alias}' has an invalid host key"),
        ));
    };
    let setup = DeviceKey::load_or_create(&paths.state_dir, CLIENT_PROFILE)
        .and_then(|device| Ok((device, crate::connector::client_transport(paths)?)));
    let (device, transport) = match setup {
        Ok(setup) => setup,
        Err(error) => {
            return Err(report.fail("resolve", started, Failure::Failed, format!("{error:#}")));
        }
    };
    report.pass(
        "resolve",
        started,
        format!(
            "host key {}, {} address hint(s), relay hint {}",
            super::host::short(&known.host_key),
            known.addrs.len(),
            known.relay.as_deref().unwrap_or("none")
        ),
    );
    Ok(Resolved {
        known,
        host_key,
        device,
        transport,
    })
}

/// Step 2, endpoint: this process's one endpoint (bound on first use).
async fn bind(
    resolved: &Resolved,
    report: &mut Report,
) -> std::result::Result<bmux_plugin_sdk::rt::quic::Endpoint, Stop> {
    let started = Instant::now();
    let manager = ConnectionManager::shared(resolved.device.secret(), &resolved.transport);
    let endpoint = match manager.endpoint().await {
        Ok(endpoint) => endpoint,
        Err(error) => {
            return Err(report.fail("endpoint", started, Failure::Failed, format!("{error:#}")));
        }
    };
    let mut bound: Vec<_> = endpoint
        .bound_sockets()
        .iter()
        .map(ToString::to_string)
        .collect();
    bound.sort();
    report.pass("endpoint", started, format!("bound {}", bound.join(", ")));
    Ok(endpoint)
}

/// Step 3, relay: whether this device reaches a relay. Not fatal by itself (a
/// direct path may work); it explains a later dial failure. `None` when
/// relays are disabled.
async fn relay(
    transport: &ClientTransport,
    endpoint: &bmux_plugin_sdk::rt::quic::Endpoint,
    timeout: Duration,
    report: &mut Report,
) -> Option<bool> {
    let started = Instant::now();
    if matches!(transport.relay, RelayPolicy::Disabled) {
        report.pass("relay", started, "relays disabled (direct only)");
        return None;
    }
    let wait = RELAY_WAIT.min(timeout);
    let online = bmux_plugin_sdk::rt::time::timeout(wait, endpoint.online())
        .await
        .is_ok();
    let relay = crate::host::relay_state(endpoint);
    let url = relay.url.unwrap_or_else(|| "none".to_owned());
    if online {
        report.pass(
            "relay",
            started,
            format!(
                "{url}{}",
                relay.latency.map_or_else(String::new, |latency| format!(
                    ", latency {}ms",
                    millis(latency)
                ))
            ),
        );
    } else {
        report.steps.push(Step {
            name: "relay",
            ok: false,
            elapsed: started.elapsed(),
            detail: format!(
                "not connected to a relay ({url}) within {}s",
                wait.as_secs()
            ),
        });
    }
    Some(online)
}

/// Steps 4 and 5, dial and handshake (QUIC and TLS: proves the pinned host
/// key), then on `bmux/session/2` the delegation (the host admits this
/// process's endpoint as this device).
async fn handshake(
    resolved: &Resolved,
    endpoint: &bmux_plugin_sdk::rt::quic::Endpoint,
    relay_ok: Option<bool>,
    timeout: Duration,
    report: &mut Report,
) -> std::result::Result<bmux_plugin_sdk::rt::quic::Connection, Stop> {
    let connection = handshake_with(
        resolved,
        endpoint,
        SESSION_V2_ALPN,
        relay_ok,
        timeout,
        report,
    )
    .await?;
    if connection.alpn() != SESSION_V2_ALPN {
        return Ok(connection);
    }
    let started = Instant::now();
    let presented = delegation::present(
        &connection,
        resolved.device.secret(),
        &resolved.host_key,
        &endpoint.id(),
    )
    .await;
    if let Err(error) = presented {
        let _ =
            bmux_plugin_sdk::rt::time::timeout(Duration::from_secs(2), connection.closed()).await;
        let alias = report.host.clone();
        let (failure, message) = refusal(&alias, &connection).unwrap_or_else(|| {
            (
                Failure::Failed,
                format!("{alias}: session delegation failed: {error:#}"),
            )
        });
        return Err(report.fail("delegate", started, failure, message));
    }
    report.pass(
        "delegate",
        started,
        "host admitted this process for the device",
    );
    Ok(connection)
}

/// Dial and handshake on `alpn` from `endpoint`; a host without
/// `bmux/session/2` is dialed again on `bmux/session/1` as the device.
async fn handshake_with(
    resolved: &Resolved,
    endpoint: &bmux_plugin_sdk::rt::quic::Endpoint,
    alpn: &'static [u8],
    relay_ok: Option<bool>,
    timeout: Duration,
    report: &mut Report,
) -> std::result::Result<bmux_plugin_sdk::rt::quic::Connection, Stop> {
    let alias = report.host.clone();
    let known = &resolved.known;
    let deadline = Instant::now() + timeout;
    let started = Instant::now();
    let addr = match endpoint_addr(resolved.host_key, &known.addrs, known.relay.as_deref()) {
        Ok(addr) => addr,
        Err(error) => {
            return Err(report.fail("dial", started, Failure::Failed, format!("{error:#}")));
        }
    };
    let limits = bmux_plugin_sdk::rt::quic::TransportLimits {
        max_idle_timeout: Some(SESSION_IDLE_TIMEOUT),
        ..bmux_plugin_sdk::rt::quic::TransportLimits::default()
    };
    // One host operation dials and completes the handshake; a failure names
    // the stage it stopped in.
    let connected =
        bmux_plugin_sdk::rt::time::timeout(timeout, endpoint.connect(&addr, alpn, limits)).await;
    let connection = match connected {
        Ok(Ok(connection)) => {
            report.pass(
                "dial",
                started,
                format!("{} address hint(s)", known.addrs.len()),
            );
            connection
        }
        Ok(Err(error)) if error.stage == bmux_plugin_sdk::rt::quic::ConnectStage::Dial => {
            let (failure, message) = classify_connect(&alias, &error.message, relay_ok);
            return Err(report.fail("dial", started, failure, format!("{message} ({error})")));
        }
        Ok(Err(error)) => {
            report.pass(
                "dial",
                started,
                format!("{} address hint(s)", known.addrs.len()),
            );
            let started = Instant::now();
            let error = bmux_error::Error::new(error);
            if alpn == SESSION_V2_ALPN && unsupported_protocol(&error) {
                report.pass(
                    "handshake",
                    started,
                    "host predates bmux/session/2; dialing bmux/session/1 as the device",
                );
                let manager =
                    ConnectionManager::shared(resolved.device.secret(), &resolved.transport);
                let endpoint = match manager.device_endpoint().await {
                    Ok(endpoint) => endpoint,
                    Err(error) => {
                        return Err(report.fail(
                            "endpoint",
                            started,
                            Failure::Failed,
                            format!("{error:#}"),
                        ));
                    }
                };
                let remaining = deadline.saturating_duration_since(Instant::now());
                return Box::pin(handshake_with(
                    resolved,
                    &endpoint,
                    SESSION_ALPN,
                    relay_ok,
                    remaining,
                    report,
                ))
                .await;
            }
            let text = format!("{error:#}");
            let (failure, message) = classify_connect(&alias, &text, relay_ok);
            let message = if failure == Failure::HostOffline {
                format!("{message} ({text})")
            } else {
                message
            };
            return Err(report.fail("handshake", started, failure, message));
        }
        Err(_) => {
            let (failure, message) = classify_connect(&alias, "timed out", relay_ok);
            return Err(report.fail("dial", started, failure, message));
        }
    };
    let started = Instant::now();
    let (path, rtt) = path_of(&connection);
    report.path = Some(path);
    report.rtt = rtt;
    report.pass(
        "handshake",
        started,
        format!(
            "host key verified, path {path}{}",
            rtt.map_or_else(String::new, |rtt| format!(", rtt {}ms", millis(rtt)))
        ),
    );
    Ok(connection)
}

/// The host's refusal of this device, read from the connection's close.
fn refusal(
    alias: &str,
    connection: &bmux_plugin_sdk::rt::quic::Connection,
) -> Option<(Failure, String)> {
    refused(connection).map(|refused| {
        let failure = if refused.is_revoked() {
            Failure::DeviceRevoked
        } else if refused.is_permanent() {
            Failure::DeviceNotPaired
        } else {
            Failure::HostOffline
        };
        (failure, format!("{alias}: {refused}"))
    })
}

/// Step 6, hello: the host admits this device (or closes the connection), and
/// step 7, a typed round trip (an observe route every role may call).
async fn admit_and_call(
    resolved: &Resolved,
    connection: &bmux_plugin_sdk::rt::quic::Connection,
    timeout: Duration,
    report: &mut Report,
) -> std::result::Result<(), Stop> {
    let alias = report.host.clone();
    let started = Instant::now();
    let hello = async {
        let (send, recv) = connection.open_bi().await?;
        BmuxClient::connect_with_bridge_stream(
            erased(send, recv),
            timeout,
            "bmux-remote-doctor".to_owned(),
            resolved.known.principal,
            ConnectionLocality::Remote(CompressionPolicy::default()),
        )
        .await
        .map_err(bmux_error::Error::new)
    };
    let mut client = match hello.await {
        Ok(client) => client,
        Err(error) => {
            // The host closes a refused device's connection right after the
            // handshake; give the close a moment to arrive.
            let _ = bmux_plugin_sdk::rt::time::timeout(Duration::from_secs(2), connection.closed())
                .await;
            let (failure, message) = refusal(&alias, connection).unwrap_or_else(|| {
                if matches!(
                    error.downcast_ref::<ClientError>(),
                    Some(ClientError::ProtocolIncompatible { .. })
                ) {
                    (
                        Failure::IncompatibleVersion,
                        format!(
                            "{alias} runs an incompatible bmux protocol ({error:#}); update bmux on both machines"
                        ),
                    )
                } else {
                    (Failure::Failed, format!("{alias}: hello failed: {error:#}"))
                }
            });
            return Err(report.fail("hello", started, failure, message));
        }
    };
    report.pass("hello", started, "device admitted");

    let started = Instant::now();
    match hosting_state::client::status(&mut client).await {
        Ok(status) => report.pass(
            "round-trip",
            started,
            format!(
                "hosting-state.status: remote access {} ({})",
                if status.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                status.source
            ),
        ),
        Err(error) => {
            let _ =
                bmux_plugin_sdk::rt::time::timeout(Duration::from_millis(500), connection.closed())
                    .await;
            let (failure, message) = refusal(&alias, connection).unwrap_or_else(|| {
                (
                    Failure::Failed,
                    format!("{alias}: typed call failed: {error:#}"),
                )
            });
            return Err(report.fail("round-trip", started, failure, message));
        }
    }
    settle_path(connection, timeout, report).await;
    latency(&mut client, connection, report).await
}

/// Step 8, path: iroh starts on the relay and moves to a direct path once hole
/// punching succeeds, usually within a few seconds. Watch a relayed connection
/// for that move, then report every open path with its RTT. Staying on the relay
/// is not a failure: the connection works, just with the relay's latency.
async fn settle_path(
    connection: &bmux_plugin_sdk::rt::quic::Connection,
    timeout: Duration,
    report: &mut Report,
) {
    let started = Instant::now();
    let window = PATH_SETTLE.min(timeout);
    let (initial, _) = path_of(connection);
    let mut moved_after = None;
    if initial != "direct" {
        while started.elapsed() < window {
            bmux_plugin_sdk::rt::time::sleep(PATH_POLL).await;
            if path_of(connection).0 == "direct" {
                moved_after = Some(started.elapsed());
                break;
            }
        }
    }
    let paths = paths_of(connection);
    let (path, rtt) = path_of(connection);
    report.path = Some(path);
    report.rtt = rtt.or(report.rtt);
    let selected = paths.iter().find(|path| path.selected);
    let summary = match (initial, path, moved_after) {
        ("direct", _, _) => format!(
            "direct{}",
            selected.map_or_else(String::new, |path| format!(" to {}", path.remote))
        ),
        (_, "direct", Some(after)) => format!(
            "relay -> direct after {:.1}s{}",
            after.as_secs_f64(),
            selected.map_or_else(String::new, |path| format!(" to {}", path.remote))
        ),
        _ => format!(
            "relay only: no direct path within {:.0}s (hole punching did not succeed; a symmetric NAT or a firewall blocking UDP on either side keeps traffic on the relay)",
            window.as_secs_f64()
        ),
    };
    let detail = describe_paths(&paths);
    report.pass(
        "path",
        started,
        if detail.is_empty() {
            summary
        } else {
            format!("{summary}; {}", detail.join("; "))
        },
    );
    report.paths = paths;
}

/// Step 9, latency: time several typed round trips on the settled path. QUIC's
/// RTT estimate lags on a mostly idle connection; these are measured now.
async fn latency(
    client: &mut BmuxClient,
    connection: &bmux_plugin_sdk::rt::quic::Connection,
    report: &mut Report,
) -> std::result::Result<(), Stop> {
    let alias = report.host.clone();
    let started = Instant::now();
    let mut samples = Vec::with_capacity(LATENCY_SAMPLES);
    for _ in 0..LATENCY_SAMPLES {
        let call = Instant::now();
        if let Err(error) = hosting_state::client::status(client).await {
            let (failure, message) = refusal(&alias, connection).unwrap_or_else(|| {
                (
                    Failure::Failed,
                    format!("{alias}: typed call failed: {error:#}"),
                )
            });
            return Err(report.fail("latency", started, failure, message));
        }
        samples.push(call.elapsed());
    }
    samples.sort();
    let median = samples[samples.len() / 2];
    report.round_trip = Some(median);
    let (path, _) = path_of(connection);
    report.pass(
        "latency",
        started,
        format!(
            "median {}ms over {} round trips on {path} (min {}ms, max {}ms)",
            millis(median),
            samples.len(),
            millis(samples[0]),
            millis(samples[samples.len() - 1])
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_errors_are_classified() {
        assert_eq!(
            classify_connect("desk", "invalid peer certificate: UnknownIssuer", None).0,
            Failure::HostKeyChanged
        );
        assert_eq!(
            classify_connect("desk", "peer doesn't support any known protocol", None).0,
            Failure::IncompatibleVersion
        );
        assert_eq!(
            classify_connect("desk", "received fatal alert: NoApplicationProtocol", None).0,
            Failure::IncompatibleVersion
        );
        assert_eq!(
            classify_connect("desk", "timed out", Some(false)).0,
            Failure::RelayUnreachable
        );
        assert_eq!(
            classify_connect("desk", "timed out", Some(true)).0,
            Failure::HostOffline
        );
        assert_eq!(
            classify_connect("desk", "timed out", None).0,
            Failure::HostOffline
        );
    }
}
