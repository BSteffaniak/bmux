//! Acceptance gates for remote access (docs/development/remote-access-architecture.md,
//! "Tests and acceptance gates"). Each gate drives the real `bmux` binary as a person would:
//! an isolated host runtime, an isolated daemonless client profile, real pseudo-terminals,
//! and the public CLI only. Gate `N` is `gate{N}_*`.
//!
//! A gate that today's code cannot pass is `#[ignore]`d with the lane or feature it waits
//! for; the coordinator removes the ignore when that lane lands. Fixture self-tests run
//! everywhere, so the harness itself stays honest in CI.
//!
//! Run them with `cargo nextest run -p bmux_cli --test remote_access --run-ignored all`.
#![cfg(all(unix, feature = "bundled-plugin-connections"))]

#[allow(dead_code)] // Shared process fixture; this target uses the host-runtime part.
mod support;

#[cfg(feature = "bundled-plugin-marketplace")]
#[path = "remote_access/callers.rs"]
mod callers;
#[cfg(feature = "bundled-plugin-cluster")]
#[path = "remote_access/cluster.rs"]
mod cluster;
#[path = "remote_access/commands.rs"]
mod commands;
#[path = "remote_access/harness.rs"]
mod harness;
#[cfg(all(feature = "bundled-plugin-machines", feature = "bundled-plugin-boat"))]
#[path = "remote_access/machines.rs"]
mod machines;
#[path = "remote_access/mobile.rs"]
mod mobile;
#[path = "remote_access/probe.rs"]
mod probe;
#[path = "remote_access/relay.rs"]
mod relay;
#[path = "remote_access/tcp_proxy.rs"]
mod tcp_proxy;
#[path = "remote_access/terminal_copy.rs"]
mod terminal_copy;
#[path = "remote_access/terminals.rs"]
mod terminals;
#[path = "remote_access/udp_proxy.rs"]
mod udp_proxy;

use std::net::{Ipv6Addr, SocketAddr, UdpSocket};
use std::path::Path;
use std::time::{Duration, Instant};

use harness::{
    COLS, Client, Host, PREFIX, PREFIX_KEYMAP, QUIET, RemoteSettings, Role, STEP, Term, lines_with,
    marker, pair, pair_only, reserve_udp_port,
};
use probe::{Dial, PAIR_ALPN, Peer, SESSION_ALPN, SESSION_V2_ALPN, assert_refused};
use relay::LocalRelay;
use tcp_proxy::TcpProxy;
use udp_proxy::UdpProxy;

/// The old paired-terminal lease. Idle survival must outlast it several times over.
const OLD_LEASE: Duration = Duration::from_secs(60);

/// How long the idle gate stays idle: `BMUX_REMOTE_IDLE_SECS` (default 300, the gate's
/// five minutes), never less than three old leases.
fn idle_duration() -> Duration {
    let requested = std::env::var("BMUX_REMOTE_IDLE_SECS")
        .ok()
        .and_then(|secs| secs.parse().ok())
        .map_or(Duration::from_secs(300), Duration::from_secs);
    requested.max(OLD_LEASE * 3)
}

/// A host with one session, `work`, its owner's local view, and a paired client.
struct Paired {
    host: Host,
    client: Client,
    owner_view: Term,
}

const ALIAS: &str = "desktop";
const DEVICE: &str = "laptop";

fn paired(label: &str, role: Role) -> Paired {
    let host = Host::start(
        &format!("{label}-h"),
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    host.new_session("work");
    let owner_view = host.attach("work");
    let client = Client::new(&format!("{label}-c"), &RemoteSettings::default());
    pair_only(&host, &client, ALIAS, DEVICE, role);
    Paired {
        host,
        client,
        owner_view,
    }
}

// ---------------------------------------------------------------------------------------
// Gate 1: idle survival.
// ---------------------------------------------------------------------------------------

#[test]
#[ignore = "remote-access: needs lane A (pairing CLI, session listener) + lane D (connect over the connector); slow: idles 5 minutes"]
fn gate1_idle_attach_survives_and_input_arrives() {
    let mut fixture = paired("idle", Role::Full);
    let mut viewer = fixture.client.connect(ALIAS, "work");
    let before = marker("idle-before");
    viewer.type_marker(&before);
    viewer.wait_text(&before, STEP);

    // Idling is the gate: the viewer must not exit for this long.
    let idle = idle_duration();
    assert!(
        viewer.wait_exit(idle).is_none(),
        "the remote viewer exited while idle for {idle:?}"
    );

    let after = marker("idle-after");
    viewer.type_marker(&after);
    viewer.wait_text(&after, STEP);
    fixture.owner_view.wait_text(&after, STEP);
}

// ---------------------------------------------------------------------------------------
// Gate 2: parity with a local attach.
// ---------------------------------------------------------------------------------------

/// Presses the default keymap's prefix, then `key`.
fn prefixed(term: &mut Term, key: &[u8]) {
    term.send(PREFIX);
    term.send(key);
}

/// The pane frame alone puts `│` at both edges; a vertical split adds a divider between them.
fn two_pane_border(screen: &str) -> bool {
    screen
        .lines()
        .filter(|line| line.matches('│').count() >= 3)
        .count()
        >= 10
}

/// SGR mouse report for a left-button event at 1-based `col`, `row`.
fn sgr_mouse(code: u8, col: u16, row: u16, press: bool) -> Vec<u8> {
    format!("\x1b[<{code};{col};{row}{}", if press { 'M' } else { 'm' }).into_bytes()
}

#[test]
fn gate2_remote_attach_matches_local_attach() {
    let host = Host::start(
        "parity-h",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    // Tabs of one session: tab navigation cycles the workspace's tabs.
    host.new_tab("work");
    host.new_tab("side");
    let mut owner = host.attach("work");
    let existing = marker("existing");
    owner.type_marker(&existing);
    owner.wait_text(&existing, STEP);
    {
        let mut side = host.attach("side");
        let side_marker = marker("side");
        side.type_marker(&side_marker);
        side.wait_text(&side_marker, STEP);
    }

    let client = Client::new("parity-c", &RemoteSettings::default());
    client.configure(PREFIX_KEYMAP);
    // Releasing a mouse selection copies it and leaves the selection (scroll) mode.
    client.configure("\n[behavior.mouse]\nselection_release = \"copy_and_exit\"\n");
    pair_only(&host, &client, ALIAS, DEVICE, Role::Full);

    // List tabs through the saved host.
    let tabs = client.ok(&["--target", ALIAS, "list-tabs"], "list remote tabs");
    assert!(
        tabs.contains("work") && tabs.contains("side"),
        "the remote list misses the host's tabs: {tabs}"
    );

    // Attach to an EXISTING tab: it shows what was already there.
    let mut remote = client.connect(ALIAS, "work");
    remote.wait_text(&existing, STEP);

    // Tab switch: next tab shows `side`, previous returns to `work`.
    remote.send(b"\x13"); // ctrl+s: next tab
    remote.wait_screen("the `side` tab", STEP, |screen| screen.contains("SIDE-"));
    remote.send(b"\x08"); // ctrl+h: previous tab
    remote.wait_text(&existing, STEP);

    // Split vertically from the remote side; both viewers show two panes.
    prefixed(&mut remote, b"%");
    remote.wait_screen("a vertical split", STEP, two_pane_border);
    owner.wait_screen("the remote's split", STEP, two_pane_border);

    // Mouse: click the left pane to focus it, then type there.
    assert!(
        remote.raw_contains(b"\x1b[?1006h"),
        "the remote attach did not enable SGR mouse reporting"
    );
    remote.send(&sgr_mouse(0, 5, 5, true));
    remote.send(&sgr_mouse(0, 5, 5, false));
    let clicked = marker("clicked");
    remote.type_marker(&clicked);
    remote.wait_text(&clicked, STEP);
    let left_half = COLS as usize / 2;
    let row = remote
        .lines()
        .into_iter()
        .find(|line| line.contains(&clicked))
        .expect("clicked marker row");
    // Screen columns are characters; the frame's `│` is several bytes.
    let column = row[..row.find(&clicked).expect("marker column")]
        .chars()
        .count();
    assert!(
        column < left_half,
        "the click did not focus the left pane (marker at column {column}): {row}"
    );

    // Mouse selection: dragging over the marker copies it on the VIEWING machine. The copy
    // runs in the viewer's own process through its clipboard provider (here the harness's
    // `wl-copy` capture), never on the host and never as OSC 52 to the outer terminal.
    let screen_row = remote
        .lines()
        .iter()
        .position(|line| line.contains(&clicked))
        .expect("marker row index");
    let (row, start) = (
        u16::try_from(screen_row + 1).expect("row"),
        u16::try_from(column + 1).expect("col"),
    );
    let end = start + u16::try_from(clicked.len() - 1).expect("marker length");
    remote.send(&sgr_mouse(0, start, row, true));
    remote.send(&sgr_mouse(32, end, row, true));
    remote.send(&sgr_mouse(0, end, row, false));
    let deadline = Instant::now() + STEP;
    let copied = loop {
        if let Some(copied) = client.clipboard() {
            break copied;
        }
        assert!(
            Instant::now() < deadline,
            "the mouse selection copied nothing on the viewing machine:\n{}",
            remote.text()
        );
        assert!(!remote.has_exited(), "the remote viewer exited");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(
        copied.trim_end(),
        clicked,
        "the selection copied the wrong text"
    );
    assert!(
        host.clipboard().is_none(),
        "the remote viewer's selection was copied on the host"
    );
    assert!(
        !remote.raw_contains(b"\x1b]52;"),
        "the selection was written to the viewing terminal as OSC 52"
    );
    // `copy_and_exit` leaves the selection's scroll mode.
    remote.wait_screen("insert mode after the copy", STEP, |screen| {
        !screen.contains("SCROLL")
    });

    // Scrollback: 200 numbered lines, then scroll mode to the top shows the first.
    remote.send(b"i=1; while [ $i -le 200 ]; do printf 'SB%03d\\n' $i; i=$((i+1)); done\r");
    remote.wait_text("SB200", STEP);
    prefixed(&mut remote, b"[");
    remote.send(b"g");
    remote.wait_text("SB001", STEP);
    remote.send(b"\x1b");
    remote.wait_screen("scroll mode left", STEP, |screen| {
        !screen.contains("SCROLL")
    });
    remote.wait_text("SB200", STEP);

    // Screens match: what the owner sees locally of the same session, the remote sees too.
    // The bottom row is each viewer's own status bar (its mode, its transient messages, the
    // host's hosting state), so only the panes above it are compared.
    let needles = [existing.as_str(), clicked.as_str(), "SB200", "│"];
    let panes = |term: &Term| {
        let mut lines = term.lines();
        lines.pop();
        lines_with(&lines, &needles)
    };
    let settle = Instant::now() + STEP;
    loop {
        // Read what both terminals drew since the last look.
        assert!(!owner.has_exited(), "the owner's attach exited");
        assert!(!remote.has_exited(), "the remote viewer exited");
        let local = panes(&owner);
        let seen = panes(&remote);
        if local == seen && local.iter().any(|line| line.contains("SB200")) {
            break;
        }
        assert!(
            Instant::now() < settle,
            "remote and local screens differ.\nlocal:\n{}\nremote:\n{}",
            local.join("\n"),
            seen.join("\n")
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ---------------------------------------------------------------------------------------
// Gate 3: revocation and role change while attached.
// ---------------------------------------------------------------------------------------

#[test]
fn gate3_revoke_drops_viewer_and_refuses_reconnect() {
    let fixture = paired("revoke", Role::Full);
    let mut viewer = fixture.client.connect(ALIAS, "work");
    let proof = marker("before-revoke");
    viewer.type_marker(&proof);
    viewer.wait_text(&proof, STEP);

    fixture
        .host
        .ok(&["remote", "revoke", DEVICE], "revoke the device");
    // The host drops the viewer itself (no lease runs out). The viewer stays up (only its
    // user ends an attach), says the host refuses it, and keeps retrying.
    viewer.wait_text("host refuses this device", STEP);
    assert!(!viewer.has_exited(), "a revoked viewer exited to the shell");

    let mut again = fixture
        .client
        .terminal("reconnect", &["connect", ALIAS, "work"]);
    let exit = again
        .wait_exit(STEP)
        .expect("a revoked device's reconnect ends");
    assert!(!exit.success(), "a revoked device reconnected: {exit:?}");
    assert!(
        !again.text().contains(&proof),
        "a revoked device saw the session"
    );
    let listed = fixture.client.run(&["--target", ALIAS, "list-sessions"]);
    assert!(
        !listed.status.success(),
        "a revoked device still ran a command on the host"
    );
}

#[test]
fn gate3_role_change_to_view_only_refuses_input_and_keeps_output() {
    let mut fixture = paired("role", Role::Full);
    let mut viewer = fixture.client.connect(ALIAS, "work");
    let typed = marker("full-input");
    viewer.type_marker(&typed);
    fixture.owner_view.wait_text(&typed, STEP);

    // The server checks the role on every request the live connection makes, so input
    // sent once the change has returned is refused.
    fixture.host.ok(
        &["remote", "role", DEVICE, "view-only"],
        "change the device to view-only",
    );

    let refused = marker("refused-input");
    viewer.type_marker(&refused);
    fixture.owner_view.assert_never_shows(&refused, QUIET);
    viewer.assert_never_shows(&refused, Duration::from_millis(200));

    let output = marker("owner-output");
    fixture.owner_view.type_marker(&output);
    viewer.wait_text(&output, STEP);
    assert!(
        !viewer.has_exited(),
        "a view-only viewer must stay attached"
    );
    let listed = fixture.client.ok(
        &["--target", ALIAS, "list-sessions"],
        "view-only may observe",
    );
    assert!(listed.contains("work"), "{listed}");
    assert!(fixture.host.is_running());
}

#[test]
fn gate3_view_only_device_observes_but_cannot_type() {
    let mut fixture = paired("viewonly", Role::ViewOnly);
    let mut viewer = fixture.client.connect(ALIAS, "work");
    let refused = marker("view-only-input");
    viewer.type_marker(&refused);
    fixture.owner_view.assert_never_shows(&refused, QUIET);
    let output = marker("owner-output");
    fixture.owner_view.type_marker(&output);
    viewer.wait_text(&output, STEP);
    assert!(
        !viewer.has_exited(),
        "a view-only viewer must stay attached"
    );
    assert!(fixture.host.is_running());
}

// ---------------------------------------------------------------------------------------
// Gate 4: reconnect after the path drops.
// ---------------------------------------------------------------------------------------

#[test]
fn gate4_reconnect_after_blackholed_path_resumes_without_replaying_input() {
    // The host binds IPv4 only and the client IPv6 only, so the proxy (IPv6 in, IPv4 out) is
    // the ONLY path: NAT traversal cannot find a direct route around it.
    let host_port = reserve_udp_port();
    let proxy = UdpProxy::start(
        SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        SocketAddr::from(([127, 0, 0, 1], host_port)),
    );
    let mut settings = RemoteSettings::loopback_host(host_port);
    settings.external_addrs = vec![proxy.addr()];
    let host = Host::start("reconn-h", settings);
    // Two tabs: the viewer starts on `work` and switches to `side` before the drop, so the
    // resume must return to the session it was last on, not the one it was started with.
    host.new_tab("work");
    host.new_tab("side");
    let mut owner = host.attach("side");
    let side_ready = marker("side-ready");
    owner.type_marker(&side_ready);
    owner.wait_text(&side_ready, STEP);
    let client = Client::new(
        "reconn-c",
        &RemoteSettings {
            bind_addr: Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
            ..RemoteSettings::default()
        },
    );
    pair_only(&host, &client, ALIAS, DEVICE, Role::Full);
    let mut viewer = client.connect(ALIAS, "work");
    viewer.send(b"\x13"); // ctrl+s: next tab, `side`
    viewer.wait_text(&side_ready, STEP);
    let before = marker("before-drop");
    viewer.type_marker(&before);
    owner.wait_text(&before, STEP);
    assert!(
        proxy.forwarded() > 0,
        "the session did not go through the proxy"
    );

    proxy.blackhole(true);
    let during = marker("during-drop");
    owner.type_marker(&during);
    // Typed while the path is down: must never be delivered, now or after the resume.
    let lost = marker("lost-input");
    viewer.type_marker(&lost);
    // Down until the connection really drops (the session transport's idle timeout), not
    // only rides out a gap on retransmits: the viewer says so.
    viewer.wait_screen("the connection lost", STEP, |screen| {
        assert!(
            !screen.contains(&during),
            "output reached the viewer over a dropped path"
        );
        screen.contains("connection lost")
    });
    assert!(proxy.dropped() > 0, "nothing tried the dropped path");
    assert!(
        !viewer.has_exited(),
        "the client gave up instead of reconnecting; output tail: {:?}",
        String::from_utf8_lossy(&viewer.raw()[viewer.raw().len().saturating_sub(1600)..])
    );

    proxy.blackhole(false);
    // Resumed from a snapshot of `side`, the session it was on: output produced there
    // during the drop shows up.
    viewer.wait_text(&during, STEP);
    let after = marker("after-drop");
    viewer.type_marker(&after);
    owner.wait_text(&after, STEP);
    owner.assert_never_shows(&lost, QUIET);
    viewer.assert_never_shows(&lost, Duration::from_millis(200));
}

// ---------------------------------------------------------------------------------------
// Gate 5: relay only.
// ---------------------------------------------------------------------------------------

#[test]
fn gate5_relay_only_pairs_attaches_and_types() {
    let relay = LocalRelay::start();
    let relay_urls = Some(vec![relay.url().to_owned()]);
    // IPv4-only host and IPv6-only client have no direct path; only the relay joins them.
    let host = Host::start(
        "relay-h",
        RemoteSettings {
            relay_urls: relay_urls.clone(),
            ..RemoteSettings::loopback_host(reserve_udp_port())
        },
    );
    host.new_session("work");
    let mut owner = host.attach("work");
    let client = Client::new(
        "relay-c",
        &RemoteSettings {
            bind_addr: Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
            relay_urls,
            ..RemoteSettings::default()
        },
    );
    pair_only(&host, &client, ALIAS, DEVICE, Role::Full);
    let mut viewer = client.connect(ALIAS, "work");
    let typed = marker("over-relay");
    viewer.type_marker(&typed);
    owner.wait_text(&typed, STEP);
    viewer.wait_text(&typed, STEP);
    let host_id = host.endpoint_id().to_string();
    let admitted = relay.admitted();
    assert!(
        admitted.contains(&host_id) && admitted.len() >= 2,
        "the relay did not carry both endpoints: {admitted:?}"
    );
}

// ---------------------------------------------------------------------------------------
// Gate 13: links, one connection over every route, and peers without them.
// ---------------------------------------------------------------------------------------

/// The host's `remote status --json`.
fn host_status(host: &Host) -> serde_json::Value {
    let output = host.run(&["remote", "status", "--json"]);
    support::assert_success(&output, "host status --json");
    json_of(&output, "host status")
}

/// The host's live links, each with its `switchy_connect` report under `link`.
fn live_links(host: &Host) -> Vec<serde_json::Value> {
    host_status(host)["host"]["live_links"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Wait (at most [`STEP`]) for the host's only live link to satisfy `ready`; returns its
/// report.
fn wait_link(
    host: &Host,
    what: &str,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + STEP;
    loop {
        let links = live_links(host);
        if let [only] = links.as_slice()
            && ready(&only["link"])
        {
            return only["link"].clone();
        }
        assert!(
            Instant::now() < deadline,
            "hung waiting for {what}: {links:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The backend of a link report's current route.
fn current_backend(link: &serde_json::Value) -> Option<String> {
    link["routes"]
        .as_array()?
        .iter()
        .find(|route| route["route"]["current"] == true)
        .and_then(|route| route["route"]["backend"].as_str())
        .map(str::to_owned)
}

/// Host and client homed on two relays each (custom relays with a standby): the link has a
/// route through each. The relay under the current route goes away mid-session; the link
/// moves to the other route and the attach's session stream resumes on it, so input typed
/// across the failure arrives exactly once and the viewer never drops its connection.
#[test]
fn gate13_a_session_survives_the_route_under_its_link_failing() {
    let mut relays = [Some(LocalRelay::start()), Some(LocalRelay::start())];
    let urls: Vec<String> = relays
        .iter()
        .map(|relay| relay.as_ref().expect("relay").url().to_owned())
        .collect();
    let homed = |base: RemoteSettings| RemoteSettings {
        relay_urls: Some(vec![urls[0].clone()]),
        standby_relay_urls: vec![urls[1].clone()],
        ..base
    };
    // IPv4-only host and IPv6-only client: only the relays join them.
    let host = Host::start(
        "linkfail-h",
        homed(RemoteSettings::loopback_host(reserve_udp_port())),
    );
    host.new_session("work");
    let mut owner = host.attach("work");
    let client = Client::new(
        "linkfail-c",
        &homed(RemoteSettings {
            bind_addr: Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
            ..RemoteSettings::default()
        }),
    );
    pair_only(&host, &client, ALIAS, DEVICE, Role::Full);
    let mut viewer = client.connect(ALIAS, "work");
    let before = marker("before-failover");
    viewer.type_marker(&before);
    owner.wait_text(&before, STEP);
    viewer.wait_text(&before, STEP);

    // One route through each relay, one of them current.
    let link = wait_link(&host, "a route through each relay", |link| {
        link["routes"]
            .as_array()
            .is_some_and(|routes| routes.len() == 2)
            && current_backend(link).is_some()
    });
    let failing = current_backend(&link).expect("a current route");
    let (gone, kept) = if failing == "custom" {
        (0, "standby")
    } else {
        (1, "custom")
    };
    drop(relays[gone].take());

    // Typed while the route is failing: arrives once the stream resumes on the other one.
    let across = marker("across-failover");
    viewer.type_marker(&across);
    owner.wait_text(&across, STEP);
    let moved = wait_link(&host, "the link to move to the surviving route", |link| {
        current_backend(link).as_deref() == Some(kept) && !peer_decisions(link).is_empty()
    });
    assert!(
        moved["switches"]
            .as_object()
            .is_some_and(|switches| !switches.is_empty()),
        "the host recorded no switch: {moved}"
    );
    let after = marker("after-failover");
    viewer.type_marker(&after);
    owner.wait_text(&after, STEP);
    viewer.wait_text(&after, STEP);
    // Typed once (the shell echoes it in octal), so printed once: never replayed.
    assert_eq!(
        owner.text().matches(across.as_str()).count(),
        1,
        "input lost or repeated across the failover: {}",
        owner.text()
    );
    assert!(
        !viewer.raw_contains(b"connection lost"),
        "the viewer dropped its connection instead of resuming"
    );
    assert!(!viewer.has_exited());
    let text = host.ok(&["remote", "status"], "host status text");
    assert!(
        text.contains("Link from") && text.contains(DEVICE),
        "{text}"
    );
    assert!(
        text.contains(&format!("{kept}:")) && text.contains("[current]"),
        "{text}"
    );
    // The client leads the link; the host shows the decision it sent.
    assert!(text.contains("Peer's latest decision: "), "{text}");
    drop(relays);
}

/// Links that measure quickly, for both sides of a test that throttles a relay: readings a
/// quarter second apart, a plateau of four of them within a third of their mean, a better
/// route taken at once, and a caught route held long enough to stay throttled until the test
/// has looked.
const FAST_LINK_TUNING: &str = r#"
[plugins.settings."bmux.connections".remote.link_tuning]
interval_ms = 250
settle_ms = 0
plateau_intervals = 4
plateau_band = 0.35
throttle_hold_ms = 600000
"#;

/// A decision as `remote status --json` serializes it is a switch for `reason`.
fn switched_for(decision: &serde_json::Value, reason: &str) -> bool {
    decision["outcome"]["outcome"] == "switch" && decision["outcome"]["reason"] == reason
}

/// The dialer's decisions a host's link report holds: its latest, and each one it recorded.
fn peer_decisions(link: &serde_json::Value) -> Vec<serde_json::Value> {
    let mut decisions: Vec<serde_json::Value> = link["history"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|record| record["event"]["type"] == "peer_decided")
        .map(|record| record["event"]["decision"].clone())
        .collect();
    if !link["peer_decision"].is_null() {
        decisions.push(link["peer_decision"].clone());
    }
    decisions
}

/// Host and client homed on two relays (custom relays with a standby, each behind a TCP
/// proxy), with no direct path. While the attach streams steady output, the proxy in front
/// of the relay under the current route throttles: the host, which sends that output,
/// catches the throttle, tells the client, and the client moves the link to the other route.
/// The attach never drops its connection, input typed across the switch arrives exactly
/// once, and the host's status shows the client's decision and the throttle's evidence.
#[test]
fn gate13_a_throttled_route_is_left_for_the_other_without_dropping_the_session() {
    let relays = [LocalRelay::start(), LocalRelay::start()];
    let proxies = [
        TcpProxy::start(relays[0].url()),
        TcpProxy::start(relays[1].url()),
    ];
    // The standby relay is far away, so the link settles on the custom route and stays:
    // the standby can never score enough better to take it back unless it is throttled.
    // Far from the start: a delay added to a route already measured looks like a queue on it,
    // which is how the link tells a throttled route, and it would leave the standby too.
    proxies[1].delay(Duration::from_millis(150));
    let homed = |base: RemoteSettings| RemoteSettings {
        relay_urls: Some(vec![proxies[0].url()]),
        standby_relay_urls: vec![proxies[1].url()],
        ..base
    };
    // IPv4-only host and IPv6-only client: only the relays join them.
    let host = Host::start_with(
        "throttle-h",
        homed(RemoteSettings::loopback_host(reserve_udp_port())),
        FAST_LINK_TUNING,
    );
    host.new_session("work");
    let mut owner = host.attach("work");
    let client = Client::new(
        "throttle-c",
        &homed(RemoteSettings {
            bind_addr: Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
            ..RemoteSettings::default()
        }),
    );
    client.configure(FAST_LINK_TUNING);
    client.configure(PREFIX_KEYMAP);
    pair_only(&host, &client, ALIAS, DEVICE, Role::Full);
    let mut viewer = client.connect(ALIAS, "work");

    wait_link(&host, "the link to settle on the near relay", |link| {
        link["routes"]
            .as_array()
            .is_some_and(|routes| routes.len() == 2)
            && current_backend(link).as_deref() == Some("custom")
    });
    let (proxy, throttled, kept) = (&proxies[0], "custom", "standby");

    // Steady output in one pane, typing in the other: the left pane prints lines as fast as
    // the shell can, then a split gives the viewer a fresh shell on the right.
    viewer.send(b"i=0; while :; do i=$((i+1)); echo \"flow $i abcdefghijklmnopqrstuvwxyz0123456789\"; done\r");
    viewer.wait_text("flow ", STEP);
    prefixed(&mut viewer, b"%");
    viewer.wait_screen("a vertical split", STEP, two_pane_border);
    owner.wait_screen("the viewer's split", STEP, two_pane_border);
    let before = marker("before-throttle");
    viewer.type_marker(&before);
    owner.wait_text(&before, STEP);
    viewer.wait_text(&before, STEP);

    // The relay under the link throttles to far below what the output needs.
    let forwarded = proxy.forwarded();
    proxy.throttle(16_000);
    // Typed on the throttled route: arrives however the link moves.
    let across = marker("across-throttle");
    viewer.type_marker(&across);
    owner.wait_text(&across, STEP);

    let moved = wait_link(&host, "the link to leave the throttled route", |link| {
        current_backend(link).as_deref() == Some(kept)
            && peer_decisions(link)
                .iter()
                .any(|decision| switched_for(decision, "throttled"))
    });
    assert!(
        proxy.forwarded() > forwarded,
        "nothing went through the throttled relay: {moved}"
    );
    let evidence = moved["routes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|route| route["route"]["backend"] == throttled)
        .map(|route| route["throttle"].clone())
        .unwrap_or_default();
    assert!(
        evidence["rates"]
            .as_array()
            .is_some_and(|rates| !rates.is_empty()),
        "the host holds no throttle evidence for the {throttled} route: {moved}"
    );
    let decision = peer_decisions(&moved)
        .into_iter()
        .find(|decision| switched_for(decision, "throttled"))
        .expect("the client's switch");
    assert!(
        decision["candidates"]
            .as_array()
            .is_some_and(|candidates| candidates.len() == 2
                && candidates.iter().all(|candidate| candidate["breakdown"]
                    .as_array()
                    .is_some_and(|parts| !parts.is_empty()))),
        "the client's decision carries no scores: {decision}"
    );

    let after = marker("after-throttle");
    viewer.type_marker(&after);
    owner.wait_text(&after, STEP);
    viewer.wait_text(&after, STEP);
    // Typed once (the shell echoes it in octal), so printed once: never replayed.
    assert_eq!(
        owner.text().matches(across.as_str()).count(),
        1,
        "input lost or repeated across the switch: {}",
        owner.text()
    );
    assert!(
        !viewer.raw_contains(b"connection lost"),
        "the viewer dropped its connection instead of moving with the link"
    );
    assert!(!viewer.has_exited());

    let text = host.ok(&["remote", "status"], "host status text");
    assert!(
        text.contains("Peer's latest decision:") || text.contains("peer_decided"),
        "{text}"
    );
    assert!(
        text.contains(&format!("{throttled}: ")) && text.contains("[throttled]"),
        "{text}"
    );
    assert!(text.contains("(caught by "), "{text}");
    drop(proxies);
    drop(relays);
}

/// A TCP echo service on loopback: every connection gets back what it sends.
#[cfg(feature = "bundled-plugin-ports")]
fn serve_tcp_echo() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind echo");
    let port = listener.local_addr().expect("echo address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut reader = stream.try_clone().expect("clone echo stream");
                let mut writer = stream;
                let _ = std::io::copy(&mut reader, &mut writer);
                let _ = writer.shutdown(std::net::Shutdown::Write);
            });
        }
    });
    port
}

/// `bmux ports forward TARGET` on `host`, running; the local address it forwards from.
#[cfg(feature = "bundled-plugin-ports")]
fn ports_forward(host: &Host, target: &str) -> (std::process::Child, SocketAddr) {
    let mut forward = host
        .command(&["ports", "forward", target])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start bmux ports forward");
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(forward.stdout.take().expect("forward stdout")),
        &mut line,
    )
    .expect("forward prints its port");
    let address = line
        .split_whitespace()
        .find_map(|word| word.parse::<SocketAddr>().ok())
        .unwrap_or_else(|| panic!("no address in {line:?}"));
    (forward, address)
}

/// A kind's streams in a host's link report (`resumable`).
#[cfg(feature = "bundled-plugin-ports")]
fn link_streams(link: &serde_json::Value, kind: &str) -> serde_json::Value {
    link["resumable"]["kinds"]
        .as_array()
        .and_then(|kinds| kinds.iter().find(|entry| entry["kind"] == kind))
        .cloned()
        .unwrap_or_default()
}

/// Wait (at most [`STEP`]) for one of the host's live links to carry an open forward and
/// satisfy `ready`; returns its report.
#[cfg(feature = "bundled-plugin-ports")]
fn wait_forwarding_link(
    host: &Host,
    what: &str,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + STEP;
    loop {
        let links = live_links(host);
        if let Some(found) = links.iter().map(|live| &live["link"]).find(|link| {
            link_streams(link, "forward")["open"]
                .as_u64()
                .is_some_and(|open| open >= 1)
                && ready(link)
        }) {
            return found.clone();
        }
        assert!(
            Instant::now() < deadline,
            "hung waiting for {what}: {links:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Node B forwards a local port to a TCP echo service node A exposes; both are homed on two
/// relays (custom relays with a standby) with no direct path, so the forward rides node B's
/// link to node A as a stream of its own. The relay under the link's current route goes away
/// while the forwarded connection carries data both ways: the link moves to the other route,
/// the forwarded stream resumes on it, and every byte comes back intact and exactly once over
/// the one TCP connection, which never drops.
#[test]
#[cfg(feature = "bundled-plugin-ports")]
fn gate13_a_forwarded_connection_survives_the_route_under_its_link_failing() {
    use std::io::{Read as _, Write as _};
    const TOTAL: usize = 4 * 1024 * 1024;
    const CHUNK: usize = 16 * 1024;

    let mut relays = [Some(LocalRelay::start()), Some(LocalRelay::start())];
    let urls: Vec<String> = relays
        .iter()
        .map(|relay| relay.as_ref().expect("relay").url().to_owned())
        .collect();
    let homed = |base: RemoteSettings| RemoteSettings {
        relay_urls: Some(vec![urls[0].clone()]),
        standby_relay_urls: vec![urls[1].clone()],
        ..base
    };
    // IPv4-only node A and IPv6-only node B: only the relays join them.
    let node_a = Host::start(
        "fwdfail-a",
        homed(RemoteSettings::loopback_host(reserve_udp_port())),
    );
    let node_b = Host::start(
        "fwdfail-b",
        homed(RemoteSettings {
            bind_addr: Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
            ..RemoteSettings::default()
        }),
    );
    pair_only(&node_a, &node_b, "node-a", "node-b", Role::Full);
    let echo_port = serve_tcp_echo();
    node_a.ok(
        &["ports", "expose", &echo_port.to_string(), "--name", "echo"],
        "expose the echo service on node a",
    );
    let (mut forward, address) = ports_forward(&node_b, "echo.node-a");

    let mut stream = std::net::TcpStream::connect(address).expect("connect to the forward");
    stream.set_read_timeout(Some(STEP)).expect("read timeout");
    let sent: Vec<u8> = (0..TOTAL)
        .map(|index| u8::try_from((index * 31 + index / 251) % 256).expect("a byte"))
        .collect();
    let writer = {
        let mut stream = stream.try_clone().expect("clone the forwarded connection");
        let sent = sent.clone();
        std::thread::spawn(move || {
            for chunk in sent.chunks(CHUNK) {
                stream.write_all(chunk).expect("write to the forward");
                // Spread the transfer out, so the route fails in the middle of it.
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };

    let mut received = Vec::with_capacity(TOTAL);
    let mut buffer = vec![0; CHUNK];
    let mut failed = None;
    while received.len() < TOTAL {
        let count = stream.read(&mut buffer).expect("read the echo");
        assert!(
            count > 0,
            "the forwarded connection ended after {} bytes",
            received.len()
        );
        received.extend_from_slice(&buffer[..count]);
        if failed.is_none() && received.len() >= TOTAL / 8 {
            // The link carrying the forward, and the relay under its current route.
            let link = wait_forwarding_link(&node_a, "the forward on a link", |link| {
                link["routes"]
                    .as_array()
                    .is_some_and(|routes| routes.len() == 2)
                    && current_backend(link).is_some()
            });
            let failing = current_backend(&link).expect("a current route");
            let (gone, kept) = if failing == "custom" {
                (0, "standby")
            } else {
                (1, "custom")
            };
            drop(relays[gone].take());
            failed = Some((kept, received.len()));
        }
    }
    writer.join().expect("the writer finished");
    let (kept, at) = failed.expect("the route failed mid-transfer");
    assert!(at < TOTAL, "the route failed only after the transfer");
    // Nothing more: a byte sent again would arrive past the end.
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("short read timeout");
    let extra = stream.read(&mut buffer);
    assert!(
        matches!(&extra, Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)),
        "bytes past the end, or the connection ended: {extra:?}"
    );
    assert_eq!(received.len(), TOTAL);
    assert!(
        received == sent,
        "the echo differs from what was sent (first difference at byte {:?})",
        received.iter().zip(&sent).position(|(a, b)| a != b)
    );

    // The link moved, and still carries the forward.
    let moved = wait_forwarding_link(&node_a, "the link to move to the surviving route", |link| {
        current_backend(link).as_deref() == Some(kept)
    });
    assert!(
        moved["switches"]
            .as_object()
            .is_some_and(|switches| !switches.is_empty()),
        "the host recorded no switch: {moved}"
    );
    let forwards = link_streams(&moved, "forward");
    assert!(
        forwards["bytes_received"]
            .as_u64()
            .is_some_and(|bytes| bytes >= u64::try_from(TOTAL).expect("a length")),
        "the link counted fewer forwarded bytes than went through it: {moved}"
    );
    let text = node_a.ok(&["remote", "status"], "host status text");
    assert!(
        text.contains("Streams: ") && text.contains("forward 1 open"),
        "{text}"
    );
    assert!(
        forward.try_wait().expect("poll the forward").is_none(),
        "`bmux ports forward` exited"
    );
    drop(stream);
    let _ = forward.kill();
    let _ = forward.wait();
    drop(relays);
}

/// The pairing link names the host's primary relay, which the connecting device cannot reach
/// (the proxy in front of it takes no new connections, while the host keeps its own): pairing
/// fails over that route and is tried once more through the device's standby relay, where
/// the host has an endpoint too, and says so.
#[test]
fn gate13_pairing_retries_through_the_standby_relay_when_the_primary_route_fails() {
    let relays = [LocalRelay::start(), LocalRelay::start()];
    let primary = TcpProxy::start(relays[0].url());
    let homed = |base: RemoteSettings| RemoteSettings {
        relay_urls: Some(vec![primary.url()]),
        standby_relay_urls: vec![relays[1].url().to_owned()],
        ..base
    };
    let host = Host::start(
        "pairretry-h",
        homed(RemoteSettings::loopback_host(reserve_udp_port())),
    );
    host.new_session("work");
    let mut owner = host.attach("work");
    let client = Client::new(
        "pairretry-c",
        &homed(RemoteSettings {
            bind_addr: Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
            ..RemoteSettings::default()
        }),
    );
    // The host's primary endpoint is homed through the proxy before it closes.
    let deadline = Instant::now() + STEP;
    while relays[0].admitted().is_empty() {
        assert!(
            Instant::now() < deadline,
            "the host never reached its primary relay"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    primary.refuse_new(true);
    let refused_before = primary.accepted();

    let mut owner_pair = host.terminal(
        "host-pair",
        &["remote", "pair", "--role", "full", "--name", DEVICE],
    );
    let link = owner_pair.expect("Pairing link: (bmux-pair:[^ \\t\\r\\n\\x1b]+)", STEP)[1].clone();
    let mut connecting = client.terminal(
        "client-pair",
        &[
            "connect",
            "--pair",
            "--name",
            ALIAS,
            "--device-name",
            DEVICE,
        ],
    );
    connecting.expect("Pairing link \\(input hidden\\): ", STEP);
    connecting.send(format!("{link}\r").as_bytes());
    owner_pair.expect("Compare this phrase on the other device: ", STEP);
    owner_pair.expect("\\[y/N\\]", STEP);
    owner_pair.send(b"y\r");
    connecting.expect(
        &format!(
            "Paired through the standby relay {} \\(the primary route failed",
            // Its dots match themselves too.
            relays[1].url()
        ),
        STEP,
    );
    connecting.expect(&format!("Paired\\. Saved host: {ALIAS}"), STEP);
    let exit = owner_pair
        .wait_exit(STEP)
        .expect("`remote pair` exits after approval");
    assert!(exit.success(), "`remote pair` failed: {exit:?}");
    assert!(
        primary.accepted() > refused_before,
        "the device never tried the primary relay"
    );
    drop(connecting);

    // Paired for real: the saved host attaches (over the standby relay; the primary still
    // takes no new connections).
    let mut viewer = client.connect(ALIAS, "work");
    let typed = marker("after-pair-retry");
    viewer.type_marker(&typed);
    owner.wait_text(&typed, STEP);
}

/// The host's status once it has exactly one live connection: the attach's. The pairing
/// terminal's own attach, which [`pair_only`] closes, is gone only once the host sees its
/// connection end, which may take until the connection's idle timeout.
fn one_live_connection(host: &Host) -> serde_json::Value {
    let deadline = Instant::now() + STEP;
    loop {
        let status = host_status(host);
        if status["host"]["live_connections"].as_array().map(Vec::len) == Some(1) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "never exactly one live connection: {status}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Peers without links: a client reaches a host that refuses links on the plain ALPN, and a
/// client without links reaches a host that serves them on the plain ALPN; two hosts with
/// links talk over a link.
#[test]
fn gate13_links_fall_back_for_peers_without_them() {
    // A new client and an old host.
    let old_host = Host::start(
        "nolink-h",
        RemoteSettings {
            links: Some(false),
            ..RemoteSettings::loopback_host(reserve_udp_port())
        },
    );
    old_host.new_session("work");
    let mut old_owner = old_host.attach("work");
    let client = Client::new("link-c", &RemoteSettings::default());
    pair_only(&old_host, &client, ALIAS, DEVICE, Role::Full);
    let mut viewer = client.connect(ALIAS, "work");
    let typed = marker("to-old-host");
    viewer.type_marker(&typed);
    old_owner.wait_text(&typed, STEP);
    let status = one_live_connection(&old_host);
    assert_eq!(
        status["host"]["live_links"],
        serde_json::json!([]),
        "{status}"
    );
    assert!(status["host"]["links"].is_null(), "{status}");

    // An old client and a new host.
    let host = Host::start("link-h", RemoteSettings::loopback_host(reserve_udp_port()));
    host.new_session("work");
    let mut owner = host.attach("work");
    let old_client = Client::new(
        "nolink-c",
        &RemoteSettings {
            links: Some(false),
            ..RemoteSettings::default()
        },
    );
    pair_only(&host, &old_client, ALIAS, DEVICE, Role::Full);
    let mut old_viewer = old_client.connect(ALIAS, "work");
    let typed = marker("from-old-client");
    old_viewer.type_marker(&typed);
    owner.wait_text(&typed, STEP);
    let status = one_live_connection(&host);
    assert_eq!(
        status["host"]["live_links"],
        serde_json::json!([]),
        "{status}"
    );

    // A new client and the new host: a link.
    pair_only(&host, &client, "linked", "phone", Role::Full);
    let mut linked = client.connect("linked", "work");
    let typed = marker("over-a-link");
    linked.type_marker(&typed);
    owner.wait_text(&typed, STEP);
    let link = wait_link(&host, "the new client's link", |link| {
        current_backend(link).as_deref() == Some("direct")
    });
    assert_eq!(link["dialer"], false, "{link}");
    assert!(host_status(&host)["host"]["links"]["backends"].is_array());
}

// ---------------------------------------------------------------------------------------
// Gate 6: pre-auth surface.
// ---------------------------------------------------------------------------------------

fn hosting(label: &str) -> (Host, SocketAddr) {
    let port = reserve_udp_port();
    let host = Host::start(label, RemoteSettings::loopback_host(port));
    (host, SocketAddr::from(([127, 0, 0, 1], port)))
}

#[test]
fn gate6_unknown_device_is_refused_during_the_session_handshake() {
    let (mut host, addr) = hosting("preauth-s");
    let id = host.endpoint_id();
    let peer = Peer::new();
    // A Hello-shaped first frame: whatever it is, an unknown key must never get it read.
    let dial = peer.dial(id, addr, SESSION_ALPN, b"\x00\x00\x00\x08hello!!!");
    assert_refused(&dial, "unknown device on bmux/session/1");
    assert!(host.is_running());
}

#[test]
fn gate6_a_bogus_session_delegation_is_refused() {
    let (mut host, addr) = hosting("preauth-d");
    let id = host.endpoint_id();
    let peer = Peer::new();
    // A short frame, and one of a delegation's length that no device signed.
    let mut forged = vec![1u8];
    forged.extend_from_slice(&[7u8; 96]);
    for payload in [&b"\x00\x00\x00\x08hello!!!"[..], &forged[..]] {
        let dial = peer.dial(id, addr, SESSION_V2_ALPN, payload);
        assert_refused(&dial, "bogus delegation on bmux/session/2");
    }
    assert!(host.is_running());
}

#[test]
fn gate6_pair_alpn_is_refused_without_a_pairing_session() {
    let (mut host, addr) = hosting("preauth-p");
    let id = host.endpoint_id();
    let peer = Peer::new();
    let dial = peer.dial(id, addr, PAIR_ALPN, b"bmux-pair-request");
    assert_refused(&dial, "bmux/pair/1 without a pairing session");
    assert!(host.is_running());
}

/// Opening a pairing session cancels the one before it. The replaced session's owner
/// giving up (here with Ctrl-C) must not stop the host accepting pairing connections
/// for its replacement.
#[test]
fn gate6_a_replacement_pairing_session_still_accepts_its_device() {
    let host = Host::start(
        "pair-replace",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    let client = Client::new("pair-replace-c", &RemoteSettings::default());
    let mut first = host.terminal(
        "host-pair-first",
        &["remote", "pair", "--role", "full", "--name", "laptop"],
    );
    first.expect("Pairing link: bmux-pair:", STEP);
    let mut second = host.terminal(
        "host-pair-second",
        &["remote", "pair", "--role", "full", "--name", "laptop"],
    );
    let link = second.expect("Pairing link: (bmux-pair:[^ \\t\\r\\n\\x1b]+)", STEP)[1].clone();
    first.send(b"\x03");
    assert!(
        first.wait_exit(STEP).is_some(),
        "the replaced `remote pair` keeps waiting after Ctrl-C"
    );
    let mut connecting = client.terminal(
        "client-pair",
        &[
            "connect",
            "--pair",
            "--name",
            "desk",
            "--device-name",
            "laptop",
        ],
    );
    connecting.expect("Pairing link \\(input hidden\\): ", STEP);
    connecting.send(format!("{link}\r").as_bytes());
    second.expect(
        &format!(
            "Compare this phrase on the other device: {}",
            harness::PHRASE
        ),
        STEP,
    );
    second.expect("\\[y/N\\]", STEP);
    second.send(b"y\r");
    connecting.expect("Paired\\. Saved host: desk", STEP);
}

/// The host's approval must reach a device whose path stalls while the owner decides:
/// the host waits for the device to receive the outcome before closing the pairing
/// connection, rather than a fixed moment, which a slow or lossy path (a phone on
/// cellular, an emulator's NAT) outlasts.
#[test]
fn gate6_an_approval_reaches_a_device_across_a_stalled_path() {
    // As in gate4: the host binds IPv4 only and the client IPv6 only, so the proxy is
    // the only path.
    let host_port = reserve_udp_port();
    let proxy = UdpProxy::start(
        SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        SocketAddr::from(([127, 0, 0, 1], host_port)),
    );
    let mut settings = RemoteSettings::loopback_host(host_port);
    settings.external_addrs = vec![proxy.addr()];
    let host = Host::start("pair-stall-h", settings);
    let client = Client::new(
        "pair-stall-c",
        &RemoteSettings {
            bind_addr: Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
            ..RemoteSettings::default()
        },
    );
    let mut owner = host.terminal(
        "host-pair",
        &["remote", "pair", "--role", "full", "--name", "phone"],
    );
    let link = owner.expect("Pairing link: (bmux-pair:[^ \\t\\r\\n\\x1b]+)", STEP)[1].clone();
    let mut connecting = client.terminal(
        "client-pair",
        &[
            "connect",
            "--pair",
            "--name",
            "desk",
            "--device-name",
            "phone",
        ],
    );
    connecting.expect("Pairing link \\(input hidden\\): ", STEP);
    connecting.send(format!("{link}\r").as_bytes());
    owner.expect("\\[y/N\\]", STEP);
    // The path goes dark across the approval, for longer than the host once waited: the
    // host decides in the dark, then the dark lasts on. This sleep is the fault's length,
    // not a wait for anything; the host must hold the outcome however long it lasts.
    proxy.blackhole(true);
    owner.send(b"y\r");
    owner.expect("Paired phone with full access", STEP);
    std::thread::sleep(Duration::from_secs(3));
    proxy.blackhole(false);
    connecting.expect("Paired\\. Saved host: desk", STEP);
}

#[test]
fn gate6_malformed_pairing_frames_are_bounded_and_refused() {
    let (mut host, addr) = hosting("preauth-m");
    let id = host.endpoint_id();
    let mut owner = host.terminal(
        "host-pair",
        &["remote", "pair", "--role", "full", "--name", "intruder"],
    );
    owner.expect("Pairing link: bmux-pair:", STEP);

    let peer = Peer::new();
    // The host must give up on a silent or slow peer by itself (its per-frame deadline): it
    // closes the connection, rather than leaving it to go idle.
    let oversized_prefix = [0xff_u8; 8];
    let garbage = vec![0xa5_u8; 256 * 1024];
    let truncated = b"\x00\x00\x10\x00{\"v\":1,".to_vec();
    for (what, payload) in [
        ("an oversized length prefix", &oversized_prefix[..]),
        ("256 KiB of garbage", &garbage[..]),
        ("a truncated frame", &truncated[..]),
        ("nothing at all", &[][..]),
    ] {
        match peer.dial(id, addr, PAIR_ALPN, payload) {
            Dial::Refused(_) => {}
            Dial::Connected(after) => {
                assert!(
                    after.reply_bytes <= 1024,
                    "{what}: the host sent {} bytes back",
                    after.reply_bytes
                );
                assert!(
                    after.closed_by_host(),
                    "{what}: the host kept the pairing connection open: {after:?}"
                );
            }
        }
        assert!(host.is_running(), "{what}: the host server died");
        assert!(
            !owner.text().contains("Compare this phrase"),
            "{what}: a malformed request reached approval"
        );
    }
    drop(owner);

    // The host still pairs a real device afterwards.
    host.new_session("work");
    let client = Client::new("preauth-mc", &RemoteSettings::default());
    pair_only(&host, &client, ALIAS, DEVICE, Role::Full);
    let listed = client.ok(&["--target", ALIAS, "list-sessions"], "list after pairing");
    assert!(listed.contains("work"), "{listed}");
}

// ---------------------------------------------------------------------------------------
// Gate 7: the connecting side runs no daemon.
// ---------------------------------------------------------------------------------------

#[test]
fn gate7_connecting_side_creates_no_socket_server_or_runtime_dir() {
    let host = Host::start(
        "daemonless-h",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    host.new_session("work");
    let client = Client::new("daemonless-c", &RemoteSettings::default());
    client.assert_daemonless();

    // Pairing, then the attach that follows it, run without a local server.
    let mut pairing = pair(&host, &client, ALIAS, DEVICE, Role::Full);
    pairing.wait_screen("the post-pairing attach", STEP, |screen| {
        screen.contains(harness::PROMPT)
    });
    client.assert_daemonless();
    drop(pairing);

    let hosts = client.ok(&["remote", "hosts"], "list saved hosts");
    assert!(hosts.contains(ALIAS), "{hosts}");
    let mut viewer = client.connect(ALIAS, "work");
    let typed = marker("daemonless");
    viewer.type_marker(&typed);
    viewer.wait_text(&typed, STEP);
    client.ok(&["--target", ALIAS, "list-sessions"], "remote command");
    client.assert_daemonless();
    drop(viewer);

    client.ok(&["remote", "forget", ALIAS], "forget the saved host");
    let hosts = client.ok(&["remote", "hosts"], "list saved hosts after forget");
    assert!(!hosts.contains(ALIAS), "{hosts}");
    client.assert_daemonless();
    // Forgetting is local: the host still lists the device.
    let devices = host.ok(&["remote", "list"], "list devices");
    assert!(devices.contains(DEVICE), "{devices}");
}

// ---------------------------------------------------------------------------------------
// Gate 8: owner-local routes.
// ---------------------------------------------------------------------------------------

#[test]
fn gate8_owner_local_routes_are_refused_for_a_full_remote_principal() {
    let mut fixture = paired("ownerlocal", Role::Full);
    let owner_local: [&[&str]; 7] = [
        &["server", "stop"],
        &["server", "save"],
        &["remote", "disable"],
        &["remote", "list"],
        &["remote", "revoke", DEVICE],
        &["remote", "role", DEVICE, "view-only"],
        &["remote", "pair", "--role", "full", "--name", "intruder"],
    ];
    for command in owner_local {
        let mut args = vec!["--target", ALIAS];
        args.extend_from_slice(command);
        let output = fixture.client.run(&args);
        let text = support::combined_output(&output);
        assert!(
            !output.status.success(),
            "owner-local `{}` ran for a remote principal: {text}",
            command.join(" ")
        );
        assert!(
            !text.contains("bmux-pair:"),
            "a remote principal opened a pairing session"
        );
        assert!(
            fixture.host.is_running(),
            "`{}` stopped the host",
            command.join(" ")
        );
    }
    // Nothing above took effect: hosting is on, the device is still full and still paired.
    let listed = fixture.client.ok(
        &["--target", ALIAS, "list-sessions"],
        "full principal observes",
    );
    assert!(listed.contains("work"), "{listed}");
    let mut viewer = fixture.client.connect(ALIAS, "work");
    let typed = marker("still-full");
    viewer.type_marker(&typed);
    fixture.owner_view.wait_text(&typed, STEP);
}

/// The owner-local route by which the pane runtime reports a detached client is
/// no obstacle to a device that detaches its own.
#[test]
fn gate8_a_full_device_detaches_its_own_client_and_no_other() {
    let mut fixture = paired("detach", Role::Full);
    let mut viewer = fixture.client.connect(ALIAS, "work");
    let typed = marker("attached");
    viewer.type_marker(&typed);
    viewer.wait_text(&typed, STEP);
    let said = fixture
        .client
        .ok(&["--target", ALIAS, "detach"], "the device detaches");
    assert_eq!(said.matches("detached client").count(), 1, "{said}");
    let exit = viewer.wait_exit(STEP).expect("the detached viewer ends");
    assert!(exit.success(), "{exit:?}");
    let typed = marker("still-attached");
    fixture.owner_view.type_marker(&typed);
    fixture.owner_view.wait_text(&typed, STEP);
}

// ---------------------------------------------------------------------------------------
// Gate 9: cluster over the paired transport.
// ---------------------------------------------------------------------------------------

/// Pairs every node's own profile with every node, itself included, saving each under that
/// node's name: a member reaches every member, itself too, by its advertised endpoint.
/// Pairing never grants cluster membership; enrollment does.
#[cfg(feature = "bundled-plugin-cluster")]
fn pair_mesh(nodes: &[(&Host, &str)]) {
    for (host, host_name) in nodes {
        for (connecting, connecting_name) in nodes {
            let device = if host_name == connecting_name {
                format!("{connecting_name}-self")
            } else {
                (*connecting_name).to_owned()
            };
            pair_only(host, *connecting, host_name, &device, Role::Full);
        }
    }
}

#[test]
#[cfg(feature = "bundled-plugin-cluster")]
fn gate9_cluster_nodes_over_paired_transport_attach_across_hosts() {
    let node_a = Host::start(
        "cluster-a",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    let node_b = Host::start(
        "cluster-b",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    pair_mesh(&[(&node_a, "node-a"), (&node_b, "node-b")]);

    // Each node advertises the saved-host name the other paired with it under.
    node_a.ok(&["cluster", "init", "--endpoint", "node-a"], "init cluster");
    let token_output = node_a.ok(
        &[
            "cluster",
            "enrollment-token",
            "create",
            "--endpoint",
            "node-a",
            // A worker verifies each lease against linearizable membership, which takes
            // a consensus voter.
            "--role",
            "voter",
            "--worker",
        ],
        "create enrollment token",
    );
    let token = token_output
        .lines()
        .find(|line| line.starts_with("bmux-enroll-v1:"))
        .expect("enrollment token")
        .to_owned();
    let joined = node_b.ok(
        &[
            "cluster",
            "join",
            &token,
            "--issuer",
            "node-a",
            "--endpoint",
            "node-b",
        ],
        "join over the paired transport",
    );
    assert!(joined.contains("joined cluster:"), "{joined}");
    for node in [&node_a, &node_b] {
        let members = node.ok(&["cluster", "members"], "read members");
        assert_eq!(
            members.matches(" state=Active ").count(),
            2,
            "unexpected membership: {members}"
        );
    }

    // A pane placed on the worker (node B) through the ingress (node A).
    let word = marker("worker");
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test runtime");
    let cluster_id = runtime.block_on(async {
        let mut worker = cluster::owner(&node_b).await;
        let (worker_node, _) = cluster::identity(&mut worker).await;
        let mut ingress = cluster::owner(&node_a).await;
        let (_, cluster_id) = cluster::identity(&mut ingress).await;
        let mut ingress = cluster::Ingress::watch(ingress).await;
        cluster::place_pane(
            &mut ingress,
            "gate9",
            &worker_node,
            &word.to_ascii_lowercase(),
        )
        .await;
        cluster_id.expect("initialized node has a cluster id")
    });

    // Node A's owner attaches to the cluster workspace: frames come from node B over the
    // paired transport, and typed input reaches node B's pane.
    let target = format!("cluster://{cluster_id}/gate9");
    let mut attach = node_a.terminal("cluster-attach", &["attach", &target]);
    attach.wait_text(&format!("ready:{}", word.to_ascii_lowercase()), STEP);
    let typed = marker("typed");
    attach.send(format!("{}\r", typed.to_ascii_lowercase()).as_bytes());
    attach.wait_text(&format!("SEEN:{typed}"), STEP);

    // Node B's owner attaches through its own ingress, and both type in turn.
    let mut other = node_b.terminal("cluster-attach-other", &["attach", &target]);
    other.wait_text(&format!("SEEN:{typed}"), STEP);
    let typed = marker("other");
    other.send(format!("{}\r", typed.to_ascii_lowercase()).as_bytes());
    other.wait_text(&format!("SEEN:{typed}"), STEP);
    let typed = marker("again");
    attach.send(format!("{}\r", typed.to_ascii_lowercase()).as_bytes());
    attach.wait_text(&format!("SEEN:{typed}"), STEP);
}

// ---------------------------------------------------------------------------------------
// Gate 11: apps on a paired host by name through this machine's ports gateway.
// ---------------------------------------------------------------------------------------

/// Wait until `host`'s gateway listens on `port`. A gateway that can't only says so in
/// `ports list`, and whatever holds its port would answer in its place.
#[cfg(feature = "bundled-plugin-ports")]
fn gateway_listens(host: &Host, port: u16) {
    let deadline = Instant::now() + STEP;
    while let Err(error) = std::net::TcpStream::connect(("127.0.0.1", port)) {
        let listed = host.ok(&["ports", "list"], "list the apps");
        assert!(!listed.contains("gateway: "), "{listed}");
        assert!(Instant::now() < deadline, "gateway on {port}: {error}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let listed = host.ok(&["ports", "list"], "list the apps");
    assert!(!listed.contains("gateway: "), "{listed}");
}

/// One HTTP/1.1 request to the gateway on `port` for `host`; the whole response.
#[cfg(feature = "bundled-plugin-ports")]
fn gateway_get(port: u16, host: &str) -> String {
    use std::io::{Read as _, Write as _};
    let mut stream =
        std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect to the gateway");
    stream.set_read_timeout(Some(STEP)).expect("read timeout");
    write!(
        stream,
        "GET / HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
    )
    .expect("send request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read response");
    response
}

/// An HTTP server on loopback answering every request with `body`.
#[cfg(feature = "bundled-plugin-ports")]
fn serve_http(body: &'static str) -> u16 {
    use std::io::{BufRead as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind app");
    let port = listener.local_addr().expect("app address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 0) && line != "\r\n" {
                line.clear();
            }
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    port
}

/// The gateway on one machine reaches an app on a paired host as
/// `<app>.<host>.localhost`, answers 404 for an app the host doesn't have,
/// and names an alias no host is saved under.
#[test]
#[cfg(feature = "bundled-plugin-ports")]
fn gate11_apps_on_a_paired_host_are_reached_through_the_gateway() {
    let gateway = |port: u16| format!("[plugins.settings.\"bmux.ports\".gateway]\nport = {port}\n");
    let (a_gateway, b_gateway) = (
        bmux_test_support::port::reserve(),
        bmux_test_support::port::reserve(),
    );
    let node_a = Host::start_with(
        "ports-a",
        RemoteSettings::loopback_host(reserve_udp_port()),
        &gateway(a_gateway),
    );
    let node_b = Host::start_with(
        "ports-b",
        RemoteSettings::loopback_host(reserve_udp_port()),
        &gateway(b_gateway),
    );
    gateway_listens(&node_a, a_gateway);
    gateway_listens(&node_b, b_gateway);
    // Node B's owner saves node A as `node-a`.
    pair_only(&node_a, &node_b, "node-a", "node-b", Role::Full);
    let app_port = serve_http("hello from node a");
    node_a.ok(
        &["ports", "expose", &app_port.to_string(), "--name", "api"],
        "expose the app on node a",
    );
    // Node A's own gateway serves it locally.
    let local = gateway_get(a_gateway, "api.localhost");
    assert!(local.ends_with("hello from node a"), "{local}");

    let remote = gateway_get(b_gateway, "api.node-a.localhost");
    assert!(remote.starts_with("HTTP/1.1 200"), "{remote}");
    assert!(remote.ends_with("hello from node a"), "{remote}");
    // Every request is its own forwarded stream on the one connection.
    let again = gateway_get(b_gateway, "api.node-a.localhost");
    assert!(again.ends_with("hello from node a"), "{again}");

    let missing = gateway_get(b_gateway, "nothing.node-a.localhost");
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    let unknown = gateway_get(b_gateway, "api.nowhere.localhost");
    assert!(unknown.starts_with("HTTP/1.1 502"), "{unknown}");
    // Nor is it a workspace here.
    assert!(
        unknown.contains("no saved host or workspace here is named"),
        "{unknown}"
    );

    // Any TCP protocol, not only HTTP: node B forwards a local port to the
    // app on node A, and raw bytes go both ways.
    let mut forward = node_b
        .command(&["ports", "forward", "api.node-a"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start bmux ports forward");
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(forward.stdout.take().expect("forward stdout")),
        &mut line,
    )
    .expect("forward prints its port");
    let address = line
        .split_whitespace()
        .find_map(|word| word.parse::<std::net::SocketAddr>().ok())
        .unwrap_or_else(|| panic!("no address in {line:?}"));
    let raw = {
        use std::io::{Read as _, Write as _};
        let mut stream = std::net::TcpStream::connect(address).expect("connect to the forward");
        stream.set_read_timeout(Some(STEP)).expect("read timeout");
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: anything\r\nConnection: close\r\n\r\n")
            .expect("send raw bytes");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read raw bytes");
        response
    };
    let _ = forward.kill();
    let _ = forward.wait();
    assert!(raw.ends_with("hello from node a"), "{raw}");

    // UDP: an app exposed with --udp on node A, forwarded with --udp from
    // node B; each datagram keeps its boundary and the reply comes back.
    let udp_app = serve_udp_reversed();
    node_a.ok(
        &[
            "ports",
            "expose",
            &udp_app.to_string(),
            "--name",
            "dns",
            "--udp",
        ],
        "expose the UDP app on node a",
    );
    let mut forward = node_b
        .command(&["ports", "forward", "dns.node-a", "--udp"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start bmux ports forward --udp");
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(forward.stdout.take().expect("forward stdout")),
        &mut line,
    )
    .expect("forward prints its port");
    let address = line
        .split_whitespace()
        .find_map(|word| word.parse::<std::net::SocketAddr>().ok())
        .unwrap_or_else(|| panic!("no address in {line:?}"));
    let client = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind a UDP client");
    client.set_read_timeout(Some(STEP)).expect("read timeout");
    let mut replies = Vec::new();
    for datagram in [&b"abc"[..], b"hello"] {
        client.send_to(datagram, address).expect("send a datagram");
        let mut buffer = [0; 64];
        let (length, _) = client.recv_from(&mut buffer).expect("a reply");
        replies.push(buffer[..length].to_vec());
    }
    let _ = forward.kill();
    let _ = forward.wait();
    assert_eq!(replies, [b"cba".to_vec(), b"olleh".to_vec()]);
}

/// A UDP service on loopback answering each datagram with it, reversed.
#[cfg(feature = "bundled-plugin-ports")]
fn serve_udp_reversed() -> u16 {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind the UDP app");
    let port = socket.local_addr().expect("UDP app address").port();
    std::thread::spawn(move || {
        let mut buffer = [0; 2048];
        while let Ok((length, peer)) = socket.recv_from(&mut buffer) {
            let mut reply = buffer[..length].to_vec();
            reply.reverse();
            let _ = socket.send_to(&reply, peer);
        }
    });
    port
}

// ---------------------------------------------------------------------------------------
// Gate 12: public share links through a relay the host dials.
// ---------------------------------------------------------------------------------------

/// Whether binding failed because the address is taken. The endpoint reports it as text only:
/// the system's error number on Linux, macOS or Windows.
#[cfg(feature = "bundled-plugin-ports")]
fn address_in_use(error: &std::io::Error) -> bool {
    let text = error.to_string();
    error.kind() == std::io::ErrorKind::AddrInUse
        || ["(os error 98)", "(os error 48)", "(os error 10048)"]
            .iter()
            .any(|code| text.contains(code))
}

/// A share relay on loopback: the share protocol's relay side and a minimal
/// public front that routes `<slug>.share.localhost` requests to it.
#[cfg(feature = "bundled-plugin-ports")]
struct ShareRelay {
    address: String,
    front: SocketAddr,
    runtime: tokio::runtime::Runtime,
}

#[cfg(feature = "bundled-plugin-ports")]
impl ShareRelay {
    fn start() -> Self {
        Self::start_with(
            bmux_plugin_runtime::rt::quic::SecretKey::generate(),
            "127.0.0.1:0".parse().unwrap(),
            None,
        )
    }

    /// A relay with key `secret` on `bind`, publishing with bmux's names,
    /// its tokens `token_len` characters long when given.
    fn start_with(
        secret: bmux_plugin_runtime::rt::quic::SecretKey,
        bind: SocketAddr,
        token_len: Option<usize>,
    ) -> Self {
        use bmux_remote_transport::transport::share::{self, SHARE_ALPN};
        use switchy_share_relay::{PublicBase, ShareRelay};
        let mut config = share::config();
        if let Some(token_len) = token_len {
            config.slugs = config.slugs.clone().with_token_len(token_len);
        }
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("relay runtime");
        // The relay is a host process: its scope holds the QUIC grant.
        let scope = bmux_plugin_runtime::background::BackgroundTasks::new().with_host_io(
            bmux_plugin_runtime::rt::io::HostIoSet::NONE
                .with(bmux_plugin_runtime::rt::io::HostIo::Quic),
        );
        let (address, front) = runtime.block_on(scope.clone().scoped(async move {
            use bmux_plugin_runtime::rt::quic;
            let endpoint_config = quic::EndpointConfig {
                alpns: vec![SHARE_ALPN.to_vec()],
                ..bmux_remote_transport::transport::config(
                    &secret,
                    &bmux_remote_transport::relay::RelayPolicy::Disabled,
                    Some(bind),
                    &[],
                )
            };
            // A relay restarting at its old address can find it still bound: a child another
            // test is starting shares this process's sockets, closed here or not, until it
            // executes. The host knows the relay by that address, so wait for it.
            let deadline = Instant::now() + STEP;
            let endpoint = loop {
                match quic::Endpoint::bind(&endpoint_config).await {
                    Ok(endpoint) => break endpoint,
                    Err(error)
                        if bind.port() != 0
                            && address_in_use(&error)
                            && Instant::now() < deadline =>
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("bind the relay endpoint at {bind}: {error:?}"),
                }
            };
            let address = format!("{}@{}", secret.public(), endpoint.bound_sockets()[0]);
            let relay = ShareRelay::new(
                PublicBase {
                    scheme: "http".to_owned(),
                    domain: "share.localhost".to_owned(),
                    port: 80,
                },
                config,
            );
            let hosts = std::sync::Arc::clone(&relay);
            let accepting = scope.clone();
            tokio::spawn(scope.scoped(async move {
                while let Ok(Some(incoming)) = endpoint.accept().await {
                    let relay = std::sync::Arc::clone(&hosts);
                    tokio::spawn(accepting.scoped(async move {
                        if let Ok(connection) = incoming.accept().await {
                            relay.serve_host(share::session(connection)).await;
                        }
                    }));
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let front = listener.local_addr().unwrap();
            let visiting = scope.clone();
            tokio::spawn(async move {
                while let Ok((mut visitor, _)) = listener.accept().await {
                    let relay = std::sync::Arc::clone(&relay);
                    tokio::spawn(visiting.scoped(async move {
                        let mut head = Vec::new();
                        let mut byte = [0; 1];
                        while !head.ends_with(b"\r\n\r\n")
                            && visitor.read_exact(&mut byte).await.is_ok()
                        {
                            head.push(byte[0]);
                        }
                        let text = String::from_utf8_lossy(&head).to_string();
                        let slug = text
                            .lines()
                            .find_map(|line| line.strip_prefix("Host: "))
                            .and_then(|host| relay.links().slug_of(host.trim()));
                        let opened = match slug {
                            Some(slug) => relay.open(&slug).await.ok(),
                            None => None,
                        };
                        let Some(forwarded) = opened else {
                            let _ = visitor
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                            return;
                        };
                        let mut stream = forwarded.stream;
                        if stream.write_all(&head).await.is_ok() {
                            let _ = tokio::io::copy_bidirectional(&mut visitor, &mut stream).await;
                        }
                    }));
                }
            });
            (address, front)
        }));
        Self {
            address,
            front,
            runtime,
        }
    }

    /// `GET /` for `url`'s host through the front; the whole response.
    fn get(&self, url: &str) -> String {
        use std::io::{Read as _, Write as _};
        let _ = &self.runtime;
        let host = url
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_owned();
        let mut stream = std::net::TcpStream::connect(self.front).expect("connect to the relay");
        stream.set_read_timeout(Some(STEP)).expect("read timeout");
        write!(
            stream,
            "GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )
        .expect("send request");
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        response
    }
}

/// The link `bmux ports share` printed.
#[cfg(feature = "bundled-plugin-ports")]
fn link(output: &str) -> String {
    output
        .split_whitespace()
        .find(|word| word.starts_with("http://"))
        .unwrap_or_else(|| panic!("no link in {output:?}"))
        .to_owned()
}

/// An app shared through a relay is reached by its link from anywhere,
/// keeps its link when shared again and across a server restart, stops at
/// once when unshared, and gets a new link when shared after that.
#[test]
#[cfg(feature = "bundled-plugin-ports")]
fn gate12_a_shared_app_is_reached_through_its_public_link() {
    let relay = ShareRelay::start();
    let config = format!(
        "[plugins.settings.\"bmux.ports\".gateway]\nport = {}\n\n[plugins.settings.\"bmux.ports\".share]\nrelay = \"{}\"\n",
        bmux_test_support::port::reserve(),
        relay.address
    );
    let mut host = Host::start_with(
        "share-h",
        RemoteSettings::loopback_host(reserve_udp_port()),
        &config,
    );
    let app_port = serve_http("hello through a share link");
    host.ok(
        &["ports", "expose", &app_port.to_string(), "--name", "api"],
        "expose the app",
    );
    let first = link(&host.ok(&["ports", "share", "api", "--for", "1h"], "share the app"));
    // A link gets a long token (`api-<20 characters>`), one no other host can find.
    assert_eq!(token_of(&first).len(), 20, "{first}");
    let visit = relay.get(&first);
    assert!(visit.ends_with("hello through a share link"), "{visit}");
    // Sharing again keeps the link; on a relay other than bmux's, a share
    // without --for lasts until unshared.
    let again = host.ok(&["ports", "share", "api"], "share again");
    assert_eq!(link(&again), first);
    assert!(again.contains("until unshared"), "{again}");
    let listed = host.ok(&["ports", "shares"], "list shares");
    assert!(listed.contains(&first), "{listed}");
    // --no-expiry keeps it until unshared too, and can't be given with --for.
    let kept = host.ok(
        &["ports", "share", "api", "--no-expiry"],
        "share with no expiry",
    );
    assert!(kept.contains("until unshared"), "{kept}");
    let both = host.run(&["ports", "share", "api", "--for", "1h", "--no-expiry"]);
    assert!(
        !both.status.success(),
        "{}",
        support::combined_output(&both)
    );

    host.ok(&["ports", "unshare", "api"], "unshare");
    let stopped = relay.get(&first);
    assert!(stopped.starts_with("HTTP/1.1 404"), "{stopped}");

    // Shared after an unshare, an app gets a new link: whoever held the old
    // one doesn't get it back.
    let shared = link(&host.ok(&["ports", "share", "api"], "share once more"));
    assert_ne!(shared, first);
    assert!(relay.get(&first).starts_with("HTTP/1.1 404"));
    // The link survives the server restarting: the grant is saved and
    // republished.
    host.restart();
    let deadline = Instant::now() + STEP;
    let mut visit = relay.get(&shared);
    while !visit.ends_with("hello through a share link") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        visit = relay.get(&shared);
    }
    assert!(visit.ends_with("hello through a share link"), "{visit}");
}

/// The token of a share link `http://api-<token>.share.localhost/`.
#[cfg(feature = "bundled-plugin-ports")]
fn token_of(url: &str) -> &str {
    url.trim_start_matches("http://")
        .split('.')
        .next()
        .and_then(|label| label.strip_prefix("api-"))
        .unwrap_or_default()
}

/// A relay that makes links differently once it restarts (one from before
/// long tokens, then bmux's own) answers the running server's republish
/// with another link: the share moves to it, listed and reached, without
/// the server restarting, and the old link reaches nothing.
#[test]
#[cfg(feature = "bundled-plugin-ports")]
fn gate12_a_share_follows_its_link_when_the_relay_makes_it_anew() {
    let secret = bmux_plugin_runtime::rt::quic::SecretKey::generate();
    let relay = ShareRelay::start_with(
        secret.clone(),
        // Reserved: the relay comes back at this address below.
        SocketAddr::from(([127, 0, 0, 1], bmux_test_support::port::reserve())),
        Some(12),
    );
    let bound: SocketAddr = relay
        .address
        .rsplit_once('@')
        .and_then(|(_, at)| at.parse().ok())
        .expect("the relay's address");
    let config = format!(
        "[plugins.settings.\"bmux.ports\".gateway]\nport = {}\n\n[plugins.settings.\"bmux.ports\".share]\nrelay = \"{}\"\n",
        bmux_test_support::port::reserve(),
        relay.address
    );
    let host = Host::start_with(
        "share-m",
        RemoteSettings::loopback_host(reserve_udp_port()),
        &config,
    );
    let app_port = serve_http("hello through a moved link");
    host.ok(
        &["ports", "expose", &app_port.to_string(), "--name", "api"],
        "expose the app",
    );
    let first = link(&host.ok(&["ports", "share", "api", "--for", "1h"], "share the app"));
    assert_eq!(token_of(&first).len(), 12, "{first}");
    assert!(relay.get(&first).ends_with("hello through a moved link"));

    // The relay restarts at the same address and key, making long tokens.
    drop(relay);
    let relay = ShareRelay::start_with(secret, bound, None);
    let deadline = Instant::now() + STEP * 3;
    let moved = loop {
        let listed = host.ok(&["ports", "shares"], "list shares");
        if let Some(url) = listed
            .split_whitespace()
            .find(|word| word.starts_with("http://") && token_of(word).len() == 20)
        {
            break url.to_owned();
        }
        assert!(Instant::now() < deadline, "the share never moved: {listed}");
        std::thread::sleep(Duration::from_millis(250));
    };
    assert!(
        moved.starts_with(
            first
                .trim_end_matches('/')
                .trim_end_matches(".share.localhost")
        ),
        "the same hash, cut longer: {first} then {moved}"
    );
    let visit = relay.get(&moved);
    assert!(visit.ends_with("hello through a moved link"), "{visit}");
    assert!(relay.get(&first).starts_with("HTTP/1.1 404"));
}

// ---------------------------------------------------------------------------------------
// Gate 10: a cluster from fresh machines with `cluster create`, `invite` and `join`.
// ---------------------------------------------------------------------------------------

/// Two fresh hosts made one cluster, `home`, with one invite: `node-a` created it and
/// `node-b` joined.
#[cfg(feature = "bundled-plugin-cluster")]
fn cluster_home(label: &str) -> (Host, Host) {
    cluster_home_with(label, "")
}

/// [`cluster_home`] with `extra` appended to `node-a`'s configuration.
#[cfg(feature = "bundled-plugin-cluster")]
fn cluster_home_with(label: &str, extra: &str) -> (Host, Host) {
    use std::io::{BufRead, BufReader};
    let node_a = Host::start_with(
        &format!("{label}-a"),
        RemoteSettings::loopback_host(reserve_udp_port()),
        extra,
    );
    let node_b = Host::start(
        &format!("{label}-b"),
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    let created = node_a.ok(
        &["cluster", "create", "home", "--node-name", "node-a"],
        "create the cluster",
    );
    assert!(created.contains("Cluster 'home' is ready"), "{created}");

    let mut invite = node_a
        .env
        .command(&["cluster", "invite"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start cluster invite");
    let mut lines = BufReader::new(invite.stdout.take().expect("invite stdout")).lines();
    let join_line = lines
        .by_ref()
        .map_while(Result::ok)
        .find(|line| line.trim_start().starts_with("bmux cluster join "))
        .expect("invite prints a join command");
    let code = join_line
        .trim()
        .strip_prefix("bmux cluster join ")
        .expect("join command")
        .to_owned();
    let joined = node_b.ok(
        &["cluster", "join", &code, "--node-name", "node-b"],
        "join with the invite",
    );
    assert!(
        joined.contains("Joined cluster 'home' as 'node-b'"),
        "{joined}"
    );
    let rest: Vec<String> = lines.map_while(Result::ok).collect();
    let status = invite.wait().expect("invite exits");
    assert!(status.success(), "invite failed: {rest:?}");
    assert!(
        rest.iter()
            .any(|line| line.contains("'node-b' joined the cluster")),
        "{rest:?}"
    );
    for node in [&node_a, &node_b] {
        let members = node.ok(&["cluster", "members"], "read members");
        assert_eq!(
            members.matches(" state=Active role=Voter ").count(),
            2,
            "unexpected membership: {members}"
        );
    }
    (node_a, node_b)
}

/// Two machines that never paired form a cluster with one invite, and a workspace pane
/// created from the joiner runs on the creator and is attached across hosts by name:
/// membership, not a pairing ceremony per machine pair, makes members reach each other.
#[test]
#[cfg(feature = "bundled-plugin-cluster")]
fn gate10_cluster_create_invite_join_and_workspace_across_hosts() {
    let (node_a, node_b) = cluster_home("seamless");
    // From the joiner, a workspace whose pane runs on the creator.
    let word = marker("seamless").to_ascii_lowercase();
    let script = format!(
        "printf 'ready:%s\\n' {word}; while read line; do printf 'seen:%s\\n' \"$line\" | tr a-z A-Z; done"
    );
    let workspace = node_b.ok(
        &[
            "cluster",
            "workspace",
            "create",
            "dev",
            "--on",
            "node-a",
            "--program",
            "/bin/sh",
            // A value starting with `-` takes the `=` form.
            "--arg=-c",
            "--arg",
            &script,
        ],
        "create a workspace",
    );
    assert!(workspace.contains("running on 'node-a'"), "{workspace}");
    let listed = node_a.ok(&["cluster", "workspace", "list"], "list workspaces");
    assert!(
        listed.contains("dev") && listed.contains("node-a"),
        "{listed}"
    );
    let again = node_a.run(&["cluster", "workspace", "create", "dev"]);
    assert!(!again.status.success(), "a workspace name is created once");
    let removed = node_a.run(&["cluster", "workspace", "remove", "dev"]);
    assert!(
        !removed.status.success()
            && support::combined_output(&removed).contains("has a pane that started"),
        "a running workspace is not removed: {}",
        support::combined_output(&removed)
    );

    let mut attach = node_b.terminal("seamless-attach", &["attach", "cluster://home/dev"]);
    attach.wait_text(&format!("ready:{word}"), STEP);
    let typed = marker("typed");
    attach.send(format!("{}\r", typed.to_ascii_lowercase()).as_bytes());
    attach.wait_text(&format!("SEEN:{typed}"), STEP);
    drop(attach);

    // Leaving undoes the trust the cluster created, the invite's pairing included: the
    // leaver keeps no saved host or admitted device, and the creator forgets the leaver.
    let left = node_b.ok(&["cluster", "leave"], "leave the cluster");
    assert!(left.contains("left cluster:"), "{left}");
    let trust = |node: &Host| {
        let output = node.run(&["remote", "status", "--json"]);
        support::assert_success(&output, "remote status --json");
        let status = json_of(&output, "remote status");
        let saved: Vec<String> = status["client"]["saved_hosts"]
            .as_array()
            .expect("saved hosts")
            .iter()
            .filter_map(|host| host["alias"].as_str().map(str::to_owned))
            .collect();
        let active: Vec<String> = status["host"]["devices"]
            .as_array()
            .expect("devices")
            .iter()
            .filter(|device| device["state"] == "active")
            .filter_map(|device| device["name"].as_str().map(str::to_owned))
            .collect();
        (saved, active)
    };
    assert_eq!(
        trust(&node_b),
        (Vec::new(), Vec::new()),
        "the leaver keeps no cluster trust"
    );
    // The creator reconciles once the departure commits.
    let deadline = std::time::Instant::now() + STEP;
    loop {
        let (saved, active) = trust(&node_a);
        if saved == ["node-a"] && active.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the creator still trusts the leaver: saved={saved:?} active={active:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

// ---------------------------------------------------------------------------------------
// Gate 10, continued: an attached cluster workspace outlives its ingress restarting.
// ---------------------------------------------------------------------------------------

/// The reconnecting banner over a lost attachment.
#[cfg(feature = "bundled-plugin-cluster")]
const LOST: &str = "connection lost";

/// Creates workspace `name` from `ingress` with one pane on `worker`, which answers each
/// input line with `SEEN:<LINE>.`.
#[cfg(feature = "bundled-plugin-cluster")]
fn echo_workspace(ingress: &Host, name: &str, worker: &str) {
    let script = "echo ready; while read line; do printf 'seen:%s.\n' \"$line\" | tr a-z A-Z; done";
    script_workspace(ingress, name, worker, script);
}

/// Creates workspace `name` with one pane on `worker` that runs `script`.
#[cfg(feature = "bundled-plugin-cluster")]
fn script_workspace(ingress: &Host, name: &str, worker: &str, script: &str) {
    let create = [
        "cluster",
        "workspace",
        "create",
        name,
        "--on",
        worker,
        "--program",
        "/bin/sh",
        "--arg=-c",
        "--arg",
        script,
    ];
    // A cluster whose node just restarted refuses changes until it has a leader again.
    let deadline = Instant::now() + STEP;
    let mut output = ingress.run(&create);
    while support::combined_output(&output).contains("NotLeader") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        output = ingress.run(&create);
    }
    support::assert_success(&output, "create a workspace");
    let created = support::combined_output(&output);
    // A try the cluster refused can have got part of the way; the next one finishes it.
    assert!(
        created.contains(&format!("Workspace '{name}' is running on '{worker}'."))
            || created.contains(&format!(
                "Finished creating workspace '{name}' on '{worker}'."
            )),
        "{created}"
    );
}

/// Types a line and waits for the pane's answer to it.
#[cfg(feature = "bundled-plugin-cluster")]
fn answered(attach: &mut Term, line: &str) {
    attach.send(format!("{}\r", line.to_ascii_lowercase()).as_bytes());
    attach.wait_text(&format!("SEEN:{line}."), STEP);
}

/// Waits until a lost attach shows the pane again, with its answer to `line`. The ingress may be
/// back before it reaches the pane's machine: the pane says so meanwhile, and refuses input.
#[cfg(feature = "bundled-plugin-cluster")]
fn shown_again(attach: &mut Term, line: &str) {
    let answer = format!("SEEN:{line}.");
    attach.wait_screen("the pane again", STEP, |screen| {
        !screen.contains(LOST) && screen.contains(&answer)
    });
}

/// How often the pane answered `line`.
#[cfg(feature = "bundled-plugin-cluster")]
fn answers(attach: &Term, line: &str) -> usize {
    attach.text().matches(&format!("SEEN:{line}.")).count()
}

/// The ingress is killed and comes back: the attach reconnects to it by itself, the pane
/// (on the other node) kept running, and no line typed before, across or after the break
/// reaches it twice.
#[test]
#[cfg(feature = "bundled-plugin-cluster")]
fn gate10_a_cluster_attach_outlives_its_ingress_restarting() {
    let (mut node_a, _node_b) = cluster_home("ingress");
    echo_workspace(&node_a, "dev", "node-b");
    let mut attach = node_a.terminal("ingress-attach", &["attach", "cluster://home/dev"]);
    attach.wait_text("ready", STEP);
    let [before, across, after] = ["before", "across", "after"].map(marker);
    answered(&mut attach, &before);

    // Written as the ingress dies: it may reach the pane or not, never twice.
    attach.send(format!("{}\r", across.to_ascii_lowercase()).as_bytes());
    node_a.env.kill();
    attach.wait_text(LOST, STEP);
    // Typed under the banner: goes nowhere.
    attach.send(b"nowhere\r");
    node_a.env.start();
    shown_again(&mut attach, &before);
    // Ends whatever part of a line arrived before the break.
    attach.send(b"\r");
    answered(&mut attach, &after);

    assert_eq!(answers(&attach, &before), 1, "{}", attach.text());
    assert!(answers(&attach, &across) <= 1, "{}", attach.text());
    assert_eq!(answers(&attach, &after), 1, "{}", attach.text());
    assert!(!attach.text().contains("NOWHERE"), "{}", attach.text());
}

/// Text with the letters of the banner's keys, typed as the ingress dies and on under the
/// banner, does not end the attach; one of them pressed by itself does.
#[test]
#[cfg(feature = "bundled-plugin-cluster")]
fn gate10_typed_text_does_not_answer_the_banner_of_a_cluster_attach() {
    let (mut node_a, _node_b) = cluster_home("banner");
    echo_workspace(&node_a, "dev", "node-b");
    let mut attach = node_a.terminal("banner-attach", &["attach", "cluster://home/dev"]);
    attach.wait_text("ready", STEP);
    let [before, after] = ["before", "after"].map(marker);
    answered(&mut attach, &before);

    attach.send(b"add quid\r");
    node_a.env.kill();
    // Some of it is read only once the connection is lost.
    attach.send(b"dq");
    attach.wait_text(LOST, STEP);
    attach.send(b"quid add\r");
    node_a.env.start();
    shown_again(&mut attach, &before);
    // Ends whatever part of a line arrived before the break.
    attach.send(b"\r");
    answered(&mut attach, &after);

    node_a.env.kill();
    attach.wait_text(LOST, STEP);
    // Longer than the banner has to be seen before a key counts.
    std::thread::sleep(Duration::from_secs(2));
    attach.send(b"q");
    let exit = attach.wait_exit(STEP).expect("q ends the attach");
    assert_eq!(exit.code(), Some(0), "{}", attach.text());
}

/// The control state moves on while the attach is cut off: the resume no longer matches,
/// and the attach takes a fresh snapshot. The viewer is stopped meanwhile, so that it
/// cannot reconnect before the commit.
#[test]
#[cfg(feature = "bundled-plugin-cluster")]
fn gate10_a_cluster_attach_resumes_after_a_commit_during_the_break() {
    let (mut node_a, _node_b) = cluster_home("commit");
    echo_workspace(&node_a, "dev", "node-b");
    let mut attach =
        node_a.terminal_under_shell("commit-attach", &["attach", "cluster://home/dev"]);
    attach.wait_text("ready", STEP);
    let [before, after] = ["before", "after"].map(marker);
    answered(&mut attach, &before);

    let viewer = attach.child_pid();
    signal(viewer, "STOP");
    node_a.restart();
    echo_workspace(&node_a, "meanwhile", "node-b");
    signal(viewer, "CONT");
    attach.wait_text(LOST, STEP);
    shown_again(&mut attach, &before);
    answered(&mut attach, &after);
    assert_eq!(answers(&attach, &before), 1, "{}", attach.text());
    assert_eq!(answers(&attach, &after), 1, "{}", attach.text());
}

/// The ingress is a follower, and the pane runs on the leader: typing goes on after the follower
/// restarted. Whether the cluster's term outlives the restart is up to the timing here; the
/// cluster plugin's own tests cover the leases of a follower that comes back within its term.
#[test]
#[cfg(feature = "bundled-plugin-cluster")]
fn gate10_a_cluster_attach_types_on_after_its_follower_restarts() {
    let (node_a, mut node_b) = cluster_home("follower");
    echo_workspace(&node_a, "dev", "node-a");
    let mut attach = node_b.terminal("follower-attach", &["attach", "cluster://home/dev"]);
    attach.wait_text("ready", STEP);
    // Each answer is waited for, so each line is an input of its own.
    for line in 0..5 {
        answered(&mut attach, &format!("LINE{line}"));
    }
    // Down until the banner shows: an attach that reconnects at once has it only briefly.
    node_b.env.kill();
    attach.wait_text(LOST, STEP);
    node_b.env.start();
    shown_again(&mut attach, "LINE4");
    let after = marker("after");
    answered(&mut attach, &after);
    assert_eq!(answers(&attach, &after), 1, "{}", attach.text());
}

/// Two viewers of a pane, each through its own node, type in turn: one that typed much does not
/// shut out the other.
#[test]
#[cfg(feature = "bundled-plugin-cluster")]
fn gate10_cluster_viewers_on_two_ingresses_type_in_turn() {
    let (node_a, node_b) = cluster_home("two");
    echo_workspace(&node_a, "dev", "node-a");
    let mut viewers = [&node_a, &node_b]
        .map(|node| node.terminal("two-attach", &["attach", "cluster://home/dev"]));
    for viewer in &mut viewers {
        viewer.wait_text("ready", STEP);
    }
    let [first, second] = &mut viewers;
    for line in 0..15 {
        answered(first, &format!("FIRST{line}"));
    }
    for turn in 0..3 {
        answered(second, &format!("SECOND{turn}"));
        answered(first, &format!("AGAIN{turn}"));
    }
}

/// The highest number a pane that counts (`tick:<number>.`) shows on `screen`.
#[cfg(feature = "bundled-plugin-cluster")]
fn last_tick(screen: &str) -> u64 {
    screen
        .lines()
        .filter_map(|line| line.trim().strip_prefix("tick:")?.strip_suffix('.'))
        .filter_map(|number| number.parse().ok())
        .max()
        .unwrap_or_default()
}

/// Two viewers whose windows differ in size share a pane that prints all the time. It takes the
/// size of the last one resized, and the other stays attached and goes on showing its output.
#[test]
#[cfg(feature = "bundled-plugin-cluster")]
fn gate10_cluster_viewers_of_different_sizes_stay_attached() {
    let (node_a, node_b) = cluster_home("sizes");
    let script = "i=0; while :; do i=$((i+1)); echo \"tick:$i.\"; sleep 0.02; done";
    script_workspace(&node_a, "dev", "node-a", script);
    let [mut first, mut second] = [&node_a, &node_b]
        .map(|node| node.terminal("sizes-attach", &["attach", "cluster://home/dev"]));
    for viewer in [&mut first, &mut second] {
        viewer.wait_screen("a tick", STEP, |screen| last_tick(screen) > 0);
    }
    // Smaller than the first one's window, larger, and mixed.
    for (cols, rows) in [(70, 20), (140, 45), (60, 40), (130, 12)].repeat(3) {
        second.resize(cols, rows);
        for viewer in [&mut first, &mut second] {
            // What came before the resize, while it was on its way, and well after it.
            let shown = last_tick(&viewer.text());
            viewer.wait_screen("later ticks", STEP, |screen| last_tick(screen) > shown + 25);
            assert!(!viewer.text().contains(LOST), "{}", viewer.text());
        }
    }
    assert!(!first.has_exited() && !second.has_exited());
}

/// A saved host that has the cluster's name, and is no member of it, is never taken for
/// the ingress: the attach reopens on the server it was opened on.
#[test]
#[cfg(feature = "bundled-plugin-cluster")]
fn gate10_a_cluster_attach_ignores_a_saved_host_named_like_the_cluster() {
    let (mut node_a, _node_b) = cluster_home("namesake");
    let namesake = Host::start(
        "namesake-c",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    pair_only(&namesake, &node_a, "home", "node-a", Role::Full);
    echo_workspace(&node_a, "dev", "node-b");
    let mut attach = node_a.terminal("namesake-attach", &["attach", "cluster://home/dev"]);
    attach.wait_text("ready", STEP);
    let [before, after] = ["before", "after"].map(marker);
    answered(&mut attach, &before);

    node_a.env.kill();
    // Attempts run while only the namesake answers.
    attach.wait_text("(attempt 3", STEP);
    node_a.env.start();
    shown_again(&mut attach, &before);
    answered(&mut attach, &after);
    assert_eq!(answers(&attach, &before), 1, "{}", attach.text());
}

/// An ingress chosen with `--target` is reopened like the default one. The target names
/// this machine's own server: a cluster refuses attaches from paired devices.
#[test]
#[cfg(feature = "bundled-plugin-cluster")]
fn gate10_a_cluster_attach_through_a_target_reopens_on_that_target() {
    let (mut node_a, _node_b) = cluster_home_with(
        "target",
        "[connections.targets.here]\ntransport = \"local\"\n",
    );
    echo_workspace(&node_a, "dev", "node-b");
    let mut attach = node_a.terminal(
        "target-attach",
        &["--target", "here", "attach", "cluster://home/dev"],
    );
    attach.wait_text("ready", STEP);
    let [before, after] = ["before", "after"].map(marker);
    answered(&mut attach, &before);

    node_a.env.kill();
    attach.wait_text(LOST, STEP);
    node_a.env.start();
    shown_again(&mut attach, &before);
    answered(&mut attach, &after);
    assert_eq!(answers(&attach, &before), 1, "{}", attach.text());
}

/// An ingress that left the cluster cannot serve the workspace again: the attach ends and
/// says why, instead of reconnecting for ever.
#[test]
#[cfg(feature = "bundled-plugin-cluster")]
fn gate10_a_cluster_attach_ends_when_its_ingress_left_the_cluster() {
    let (_node_a, mut node_b) = cluster_home("leaver");
    echo_workspace(&node_b, "dev", "node-a");
    let mut attach = node_b.terminal("leaver-attach", &["attach", "cluster://home/dev"]);
    attach.wait_text("ready", STEP);
    node_b.ok(&["cluster", "leave"], "leave the cluster");
    node_b.restart();
    let exit = attach.wait_exit(STEP).expect("the attach ends");
    assert!(!exit.success(), "{exit:?}");
    assert!(
        attach.raw_contains(b"the selected server is in no cluster"),
        "{}",
        attach.text()
    );
}

// ---------------------------------------------------------------------------------------
// Operations: `remote status`, `remote doctor`, `remote log` (architecture section 8).
// ---------------------------------------------------------------------------------------

/// Stdout of a successful command, parsed as JSON.
fn json_of(output: &std::process::Output, what: &str) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{what}: stdout is not JSON ({error}): {}",
            support::combined_output(output)
        )
    })
}

/// The doctor's per-step deadline for a host expected to answer: the hang guard (its
/// maximum), since a loaded host may answer slowly and still be healthy.
const DOCTOR_ANSWERS: &str = "120";
/// The doctor's per-step deadline for a host expected NOT to answer: how long it listens
/// before naming it offline. Nothing answers however long it listens.
const DOCTOR_SILENT: &str = "3";

/// `bmux remote doctor <alias> --json --timeout <timeout>` on `client`: its exit success and
/// report.
fn doctor_within(client: &Client, alias: &str, timeout: &str) -> (bool, serde_json::Value) {
    let output = client.run(&["remote", "doctor", alias, "--json", "--timeout", timeout]);
    let report = json_of(&output, "remote doctor");
    assert_eq!(
        output.status.success(),
        report["ok"] == true,
        "the exit status must match the report: {report}"
    );
    (output.status.success(), report)
}

/// The kinds of the events in a doctor report's observation.
fn event_kinds(observation: &serde_json::Value) -> Vec<&str> {
    observation["events"]
        .as_array()
        .map(|events| {
            events
                .iter()
                .filter_map(|event| event["kind"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

/// [`doctor_within`] a host expected to answer.
fn doctor(client: &Client, alias: &str) -> (bool, serde_json::Value) {
    doctor_within(client, alias, DOCTOR_ANSWERS)
}

fn failure_kind(report: &serde_json::Value) -> &str {
    report["failure"]["kind"].as_str().unwrap_or("none")
}

#[test]
fn operations_status_shows_hosting_devices_live_connections_and_saved_hosts() {
    let fixture = paired("opstatus", Role::Full);
    let mut viewer = fixture.client.connect(ALIAS, "work");
    let typed = marker("status");
    viewer.type_marker(&typed);
    viewer.wait_text(&typed, STEP);

    let output = fixture.host.run(&["remote", "status", "--json"]);
    support::assert_success(&output, "host status --json");
    let status = json_of(&output, "host status");
    let host = &status["host"];
    assert_eq!(host["server_running"], true, "{status}");
    assert_eq!(host["enabled"], true, "{status}");
    assert_eq!(host["source"], "remote enable", "{status}");
    assert!(
        host["reason"]
            .as_str()
            .is_some_and(|r| r.contains("remote enable")),
        "{status}"
    );
    assert!(
        host["endpoint_id"]
            .as_str()
            .is_some_and(|id| id.len() >= 52),
        "{status}"
    );
    assert_eq!(host["relay_mode"], "disabled", "{status}");
    let devices = host["devices"].as_array().expect("devices");
    assert!(
        devices.iter().any(|device| device["name"] == DEVICE
            && device["role"] == "full"
            && device["state"] == "active"
            && device["last_seen"].is_u64()),
        "{status}"
    );
    let live = host["live_connections"]
        .as_array()
        .expect("live connections");
    assert!(
        live.iter().any(|connection| connection["name"] == DEVICE
            && connection["path"] == "direct"
            && connection["rtt_ms"].is_u64()
            && connection["paths"].as_array().is_some_and(|paths| paths
                .iter()
                .any(|path| path["selected"] == true && path["kind"] == "direct"))),
        "{status}"
    );
    // How the device reached the host: the hosting endpoint's accepted
    // connection, and what the transport knows about the live one.
    assert!(
        event_kinds(&host["observation"]).contains(&"incoming_accepted"),
        "{status}"
    );
    assert!(
        host["live_observations"].as_array().is_some_and(|live| live
            .iter()
            .any(|connection| connection["name"] == DEVICE
                && connection["observation"]["details"]["handshake"].is_object())),
        "{status}"
    );
    let text = fixture.host.ok(&["remote", "status"], "host status");
    for needle in [
        "Remote access: enabled (remote enable)",
        "Host key: ",
        DEVICE,
        "via direct",
        // A device with a live connection reads `connected`, not when it was last seen.
        "connected\n",
        "Hosting endpoint:",
        " incoming_accepted attempt=",
        &format!("How {DEVICE} ("),
    ] {
        assert!(text.contains(needle), "`{needle}` missing: {text}");
    }
    assert!(!text.contains("logging.initialized"), "{text}");
    let list = fixture.host.ok(&["remote", "list"], "host list");
    assert!(list.contains("connected"), "{list}");
    drop(viewer);

    // A bare `bmux connect` offers the saved hosts with their online state.
    let mut picker = fixture.client.terminal("picker", &["connect"]);
    picker.expect(&format!("1\\) {ALIAS} +online \\(direct"), STEP);
    picker.expect("Host \\[1-1\\]: ", STEP);
    picker.send(b"1\r");
    picker.wait_attached();
    drop(picker);

    // The connecting side has no server: status shows its saved hosts, creates nothing.
    let output = fixture.client.run(&["remote", "status", "--json"]);
    support::assert_success(&output, "client status --json");
    let status = json_of(&output, "client status");
    assert_eq!(status["host"]["server_running"], false, "{status}");
    assert_eq!(status["host"]["enabled"], false, "{status}");
    assert!(status["client"]["device_key"].is_string(), "{status}");
    let saved = status["client"]["saved_hosts"]
        .as_array()
        .expect("saved hosts");
    assert!(
        saved
            .iter()
            .any(|host| host["alias"] == ALIAS && host["last_path"] == "direct"),
        "{status}"
    );
    let text = fixture.client.ok(&["remote", "status"], "client status");
    assert!(text.contains("not running"), "{text}");
    assert!(text.contains(ALIAS), "{text}");
    let log = fixture.client.ok(&["remote", "log"], "client log");
    assert!(log.contains("No remote access events"), "{log}");
    fixture.client.assert_daemonless();
}

#[test]
fn operations_doctor_times_each_step_and_names_offline_revoked_and_changed_hosts() {
    let fixture = paired("opdoctor", Role::ViewOnly);

    // Healthy: every step passes, in order, over a direct path.
    let (ok, report) = doctor(&fixture.client, ALIAS);
    assert!(ok, "{report}");
    let steps: Vec<_> = report["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .map(|step| step["step"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        steps,
        [
            "resolve",
            "endpoint",
            "relay",
            "dial",
            "handshake",
            "delegate",
            "hello",
            "round-trip",
            "path",
            "latency",
            "link"
        ],
        "{report}"
    );
    // The link step: this device's link to the host, one route per home (one here,
    // relays disabled), and its homes' endpoints.
    let routes = report["link"]["routes"].as_array().expect("link routes");
    assert_eq!(routes.len(), 1, "{report}");
    assert_eq!(routes[0]["route"]["current"], true, "{report}");
    assert_eq!(report["links"]["backends"][0]["name"], "direct", "{report}");
    assert!(
        report["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .all(|step| step["ok"] == true && step["ms"].is_u64()),
        "{report}"
    );
    assert_eq!(report["path"], "direct", "{report}");
    assert!(report["round_trip_ms"].is_u64(), "{report}");
    let paths = report["paths"].as_array().expect("paths");
    assert!(
        paths
            .first()
            .is_some_and(|path| path["kind"] == "direct" && path["selected"] == true),
        "the selected direct path is listed first: {report}"
    );
    // How it connected: the endpoint's dial with its outcome, and what the
    // transport knows about the connection.
    let dialed = event_kinds(&report["endpoint"]);
    assert!(
        dialed.contains(&"dial_started") && dialed.contains(&"dial_succeeded"),
        "{report}"
    );
    assert!(
        report["endpoint"]["details"]["relay_mode"].is_object(),
        "{report}"
    );
    assert!(
        report["connection"]["details"]["handshake"].is_object(),
        "{report}"
    );
    let text = fixture.client.ok(
        &["remote", "doctor", ALIAS, "--timeout", DOCTOR_ANSWERS],
        "doctor text",
    );
    assert!(text.contains("is reachable via direct"), "{text}");
    assert!(text.contains("round trip"), "{text}");
    assert!(text.contains("This device's endpoint:"), "{text}");
    assert!(text.contains(" dial_succeeded attempt="), "{text}");
    assert!(text.contains("The connection:"), "{text}");
    assert!(
        text.contains("The link:") && text.contains("[current]"),
        "{text}"
    );
    // Informational log records stay in the log file, off the command's output.
    assert!(!text.contains("logging.initialized"), "{text}");

    // Unknown saved host.
    let (ok, report) = doctor(&fixture.client, "nowhere");
    assert!(!ok);
    assert_eq!(failure_kind(&report), "unknown_host", "{report}");

    // Host offline: hosting off, nothing answers.
    fixture.host.ok(&["remote", "disable"], "disable hosting");
    let (ok, report) = doctor_within(&fixture.client, ALIAS, DOCTOR_SILENT);
    assert!(!ok);
    assert_eq!(failure_kind(&report), "host_offline", "{report}");
    // The failed attempt is still shown, from the endpoint that made it.
    assert!(
        event_kinds(&report["endpoint"]).contains(&"dial_started"),
        "{report}"
    );
    assert!(report["connection"].is_null(), "{report}");
    let text = support::combined_output(&fixture.client.run(&[
        "remote",
        "doctor",
        ALIAS,
        "--timeout",
        DOCTOR_SILENT,
    ]));
    assert!(text.contains("host_offline"), "{text}");
    fixture
        .host
        .ok(&["remote", "enable", "--yes"], "enable hosting again");

    // Host key changed: the saved host's pinned key no longer matches.
    let known = fixture
        .client
        .root()
        .join("state/connections/known-hosts/default.json");
    let original = std::fs::read_to_string(&known).expect("read known hosts");
    let record: serde_json::Value = serde_json::from_str(&original).expect("known hosts JSON");
    let pinned = record["hosts"][ALIAS]["host_key"]
        .as_str()
        .expect("pinned host key")
        .to_owned();
    let other = iroh::SecretKey::generate().public().to_string();
    std::fs::write(&known, original.replace(&pinned, &other)).expect("change pinned key");
    let (ok, report) = doctor(&fixture.client, ALIAS);
    assert!(!ok);
    assert_eq!(failure_kind(&report), "host_key_changed", "{report}");
    std::fs::write(&known, &original).expect("restore pinned key");
    let (ok, report) = doctor(&fixture.client, ALIAS);
    assert!(ok, "{report}");

    // Revoked: the host tells the device, and the doctor names it.
    fixture.host.ok(&["remote", "revoke", DEVICE], "revoke");
    let (ok, report) = doctor(&fixture.client, ALIAS);
    assert!(!ok);
    assert_eq!(failure_kind(&report), "device_revoked", "{report}");
    fixture.client.assert_daemonless();

    // The audit log recorded it all, with no secrets.
    // Connections write theirs after they were answered, so the last may still
    // be on its way to the disk.
    let deadline = Instant::now() + STEP;
    let events = loop {
        let output = fixture.host.run(&["remote", "log", "--json"]);
        support::assert_success(&output, "remote log --json");
        let events = json_of(&output, "remote log");
        let missing = ["paired", "connected", "disconnected", "revoked", "refused"]
            .into_iter()
            .find(|kind| {
                !events
                    .as_array()
                    .expect("events")
                    .iter()
                    .any(|event| event["kind"] == *kind)
            });
        let Some(kind) = missing else { break events };
        assert!(Instant::now() < deadline, "`{kind}` missing: {events}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        events
            .as_array()
            .expect("events")
            .iter()
            .all(|event| { event["device_name"] == DEVICE && event["at"].is_u64() }),
        "{events}"
    );
    let text = fixture
        .host
        .ok(&["remote", "log", "--limit", "5"], "remote log");
    assert!(text.contains("refused") && text.contains(DEVICE), "{text}");
    assert!(!text.contains("bmux-pair:"), "{text}");
}

// ---------------------------------------------------------------------------------------
// Fixture self-tests: always run, so the harness is known good before the gates are.
// ---------------------------------------------------------------------------------------

#[test]
fn fixture_terminal_renders_screen_and_answers_typed_commands() {
    let root = switchy_fs::standard::temp_dir::tempdir().expect("terminal root");
    let env: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)> = vec![
        ("ENV".into(), None),
        ("PS1".into(), Some("$ ".into())),
        ("HOME".into(), Some(root.path().as_os_str().to_owned())),
    ];
    let mut term = Term::start("sh", Path::new("/bin/sh"), &["-i"], root.path(), &env);
    let typed = marker("fixture");
    term.type_marker(&typed);
    term.wait_text(&typed, STEP);
    // The echo of the typed command never contains the marker itself.
    let echoed = term
        .lines()
        .into_iter()
        .filter(|line| line.contains("printf"))
        .any(|line| line.contains(&typed));
    assert!(!echoed, "the marker leaked into the typed command");
    term.send(b"exit\r");
    let exit = term.wait_exit(STEP).expect("shell exits");
    assert!(exit.success(), "{exit:?}");
}

#[test]
fn fixture_udp_proxy_forwards_across_families_and_blackholes() {
    let server = UdpSocket::bind("127.0.0.1:0").expect("echo server");
    let server_addr = server.local_addr().expect("echo address");
    std::thread::spawn(move || {
        let mut buffer = [0u8; 1500];
        while let Ok((len, from)) = server.recv_from(&mut buffer) {
            if &buffer[..len] == b"stop" {
                return;
            }
            let _ = server.send_to(&buffer[..len], from);
        }
    });
    let proxy = UdpProxy::start(SocketAddr::from((Ipv6Addr::LOCALHOST, 0)), server_addr);
    let client = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).expect("IPv6 client");
    client.set_read_timeout(Some(STEP)).expect("client timeout");
    let mut buffer = [0u8; 1500];
    let mut echo = |payload: &[u8]| -> Option<Vec<u8>> {
        client
            .send_to(payload, proxy.addr())
            .expect("send through proxy");
        client
            .recv_from(&mut buffer)
            .ok()
            .map(|(len, _)| buffer[..len].to_vec())
    };
    assert_eq!(echo(b"one").as_deref(), Some(&b"one"[..]));
    proxy.blackhole(true);
    client
        .send_to(b"two", proxy.addr())
        .expect("send while blackholed");
    proxy.wait_dropped(1);
    proxy.blackhole(false);
    // Had the proxy forwarded `two`, its echo would come back before this one.
    assert_eq!(
        echo(b"three").as_deref(),
        Some(&b"three"[..]),
        "a blackholed proxy forwarded"
    );
    assert!(proxy.forwarded() >= 4);
    let _ = UdpSocket::bind("127.0.0.1:0").and_then(|socket| socket.send_to(b"stop", server_addr));
}

#[test]
fn fixture_local_relay_serves_plain_http_on_loopback() {
    let relay = LocalRelay::start();
    assert!(
        relay.url().starts_with("http://127.0.0.1:"),
        "{}",
        relay.url()
    );
    assert!(relay.is_serving(), "the local relay does not answer HTTP");
    assert!(relay.admitted().is_empty());
}

#[test]
fn fixture_idle_duration_outlasts_the_old_lease() {
    assert!(idle_duration() >= OLD_LEASE * 3);
}

// ---------------------------------------------------------------------------------------
// Two local attaches to one tab: what gate 2's owner view relies on.
// ---------------------------------------------------------------------------------------

/// A split made by one attachment reaches every other attachment of the same tab, not only
/// the one that ran the command (which refreshes from its own command's reply).
#[test]
fn local_split_reaches_every_attach_of_the_tab() {
    let host = Host::start_with(
        "split-h",
        RemoteSettings::loopback_host(reserve_udp_port()),
        PREFIX_KEYMAP,
    );
    host.new_tab("work");
    host.new_tab("side");
    let mut first = host.attach("work");
    let existing = marker("existing");
    first.type_marker(&existing);
    first.wait_text(&existing, STEP);
    let mut second = host.attach("work");
    second.wait_text(&existing, STEP);
    prefixed(&mut second, b"%");
    second.wait_screen("a vertical split", STEP, two_pane_border);
    first.wait_screen("the other attach's split", STEP, two_pane_border);
}

// ---------------------------------------------------------------------------------------
// Performance budgets (docs/development/remote-access-architecture.md, "Budgets").
// ---------------------------------------------------------------------------------------

/// Pairing (dial + proof, then approval), attach over the paired connection, and keystroke
/// to echo, each timed apart from process and server startup, and what an idle viewer costs
/// on the wire. Time and idle-traffic budgets hold on a quiet machine, so they are enforced
/// only in a performance run (`BMUX_ENFORCE_LATENCY_BUDGETS=1`, as the recording latency
/// test does): a loaded machine stretches every one of them. Otherwise the test measures,
/// prints, and checks only what load cannot change. Run with `--no-capture` to see the
/// measurements.
#[test]
fn budget_pairing_attach_and_keystroke_round_trip() {
    const PAIR_BUDGET: Duration = Duration::from_secs(10);
    const ATTACH_BUDGET: Duration = Duration::from_secs(15);
    const KEY_MEDIAN_BUDGET: Duration = Duration::from_millis(1_000);
    const KEY_MAX_BUDGET: Duration = Duration::from_secs(5);
    const IDLE_WINDOW: Duration = Duration::from_secs(10);
    const BULK_LINES: u64 = 400_000;
    const IDLE_PACKETS_BUDGET: u64 = 150;
    const IDLE_BYTES_BUDGET: u64 = 30_000;

    // As in gate 4: the host binds IPv4 and the client IPv6, so the proxy, which counts
    // what crosses the wire, is the only path.
    let host_port = reserve_udp_port();
    let proxy = UdpProxy::start(
        SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        SocketAddr::from(([127, 0, 0, 1], host_port)),
    );
    let mut settings = RemoteSettings::loopback_host(host_port);
    settings.external_addrs = vec![proxy.addr()];
    let host = Host::start("budget-h", settings);
    host.new_session("work");
    let mut owner_view = host.attach("work");
    owner_view.wait_attached();
    let client = Client::new(
        "budget-c",
        &RemoteSettings {
            bind_addr: Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
            ..RemoteSettings::default()
        },
    );

    // Both commands are up (excluded); the clock starts when the link is pasted.
    let mut owner = host.terminal(
        "host-pair",
        &["remote", "pair", "--role", "full", "--name", DEVICE],
    );
    let link = owner.expect("Pairing link: (bmux-pair:[^ \\t\\r\\n\\x1b]+)", STEP)[1].clone();
    let mut viewer = client.terminal(
        "client-pair",
        &[
            "connect",
            "--pair",
            "--name",
            ALIAS,
            "--device-name",
            DEVICE,
        ],
    );
    viewer.expect("Pairing link \\(input hidden\\): ", STEP);
    let pasted = Instant::now();
    viewer.send(format!("{link}\r").as_bytes());
    viewer.expect(&format!("Verify on the host: {}", harness::PHRASE), STEP);
    let proof = pasted.elapsed();
    owner.expect("\\[y/N\\]", STEP);
    let approved = Instant::now();
    owner.send(b"y\r");
    viewer.expect(&format!("Paired\\. Saved host: {ALIAS}"), STEP);
    let approval = approved.elapsed();
    let saved = Instant::now();
    viewer.wait_attached();
    let attach = saved.elapsed();

    let local = keystroke_echo_times(&mut owner_view, "LOCAL");
    let remote = keystroke_echo_times(&mut viewer, "REMOTE");
    let median = |samples: &[Duration]| {
        let mut sorted = samples.to_vec();
        sorted.sort();
        sorted[sorted.len() / 2]
    };
    let (local_median, remote_median) = (median(&local), median(&remote));
    let remote_max = remote.iter().max().copied().unwrap_or_default();

    // Idle: only QUIC keepalives and path probes cross the wire, never bmux frames. The
    // pause lets the last echo's frames drain before counting; it only shapes the idle
    // measurement, which a performance run enforces.
    std::thread::sleep(Duration::from_secs(2));
    let (packets, bytes) = (proxy.forwarded(), proxy.forwarded_bytes());
    viewer.assert_never_shows("nothing", IDLE_WINDOW);
    let idle_packets = proxy.forwarded() - packets;
    let idle_bytes = proxy.forwarded_bytes() - bytes;

    // Output volume: a few MiB printed costs the frames the viewer is shown, not the bytes.
    let done = marker("bulk-done");
    let bytes = proxy.forwarded_bytes();
    owner_view.send(
        format!(
            "seq 1 {BULK_LINES}; {}",
            String::from_utf8(harness::printf_line(&done)).unwrap()
        )
        .as_bytes(),
    );
    viewer.wait_text(&done, STEP);
    let bulk_bytes = proxy.forwarded_bytes() - bytes;
    let output_bytes: u64 = (1..=BULK_LINES)
        .map(|n: u64| n.to_string().len() as u64 + 1)
        .sum();

    eprintln!(
        "remote-access budgets: pair proof {proof:?}, approval {approval:?}, attach {attach:?}, \
         keystroke echo median local {local_median:?} remote {remote_median:?} (max {remote_max:?}), \
         idle {idle_packets} datagrams / {idle_bytes} bytes in {IDLE_WINDOW:?}, \
         bulk output {output_bytes} bytes cost {bulk_bytes} wire bytes"
    );
    if std::env::var("BMUX_ENFORCE_LATENCY_BUDGETS").as_deref() == Ok("1") {
        assert!(proof <= PAIR_BUDGET, "dial and proof took {proof:?}");
        assert!(approval <= PAIR_BUDGET, "approval took {approval:?}");
        assert!(attach <= ATTACH_BUDGET, "attach took {attach:?}");
        assert!(
            remote_median <= KEY_MEDIAN_BUDGET,
            "remote keystroke echo median {remote_median:?} (local {local_median:?})"
        );
        assert!(
            remote_max <= KEY_MAX_BUDGET,
            "slowest remote keystroke echo {remote_max:?}"
        );
        // Measured about 5 datagrams (under 400 bytes) a second: QUIC keepalives and path
        // probes. Anything bmux pushed while idle would add frames on top.
        assert!(
            idle_packets <= IDLE_PACKETS_BUDGET && idle_bytes <= IDLE_BYTES_BUDGET,
            "idle viewer: {idle_packets} datagrams, {idle_bytes} bytes in {IDLE_WINDOW:?}"
        );
    }
    // Measured about a quarter of the output volume; streaming every output byte would
    // cost at least the volume itself.
    assert!(
        bulk_bytes < output_bytes,
        "printing {output_bytes} bytes cost {bulk_bytes} bytes on the wire"
    );
}

/// Types a unique marker at the shell prompt one key at a time and returns how long each
/// key took to show on `term`'s screen, then clears the line.
fn keystroke_echo_times(term: &mut Term, label: &str) -> Vec<Duration> {
    let typed = marker(label);
    // A unique prefix first, so every later check matches only this run's keys.
    let (prefix, rest) = typed.split_at(label.len() + 1);
    term.send(prefix.as_bytes());
    term.wait_text(prefix, STEP);
    let mut shown = prefix.to_owned();
    let mut samples = Vec::new();
    for key in rest.chars() {
        shown.push(key);
        let sent = Instant::now();
        term.send(key.to_string().as_bytes());
        term.wait_text(&shown, STEP);
        samples.push(sent.elapsed());
    }
    clear_line(term, &typed);
    samples
}

/// Clears the shell's line with ctrl+u from `term` and waits until the shell has taken
/// it, which is when `typed` leaves the screen. Input from two views has no order between
/// them: a clear still on its way would erase the keys the next view types.
fn clear_line(term: &mut Term, typed: &str) {
    term.send(b"\x15");
    term.wait_screen(&format!("`{typed}` cleared"), STEP, |screen| {
        !screen.contains(typed)
    });
}

/// Sends `signal` (`STOP` or `CONT`) to process `pid`.
fn signal(pid: u32, signal: &str) {
    let status = std::process::Command::new("kill")
        .args([format!("-{signal}"), pid.to_string()])
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{signal} {pid}: {status}");
}

/// The owner's ctrl+u reaches the shell after the remote viewer's first keys when the
/// owner's input is slow, as under load (the budget gate lost `REM` this way). With the
/// owner's attach stopped, its ctrl+u waits in its terminal until it resumes; the next
/// view types only once the clear has landed, so none of its keys are erased.
#[test]
fn a_late_line_clear_never_erases_the_next_views_keys() {
    let fixture = paired("clear", Role::Full);
    let mut viewer = fixture.client.connect(ALIAS, "work");
    let mut owner = fixture.host.attach_under_shell("work");
    let typed = marker("LOCAL");
    owner.send(typed.as_bytes());
    viewer.wait_text(&typed, STEP);

    let pid = owner.child_pid();
    signal(pid, "STOP");
    let resume = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        signal(pid, "CONT");
    });
    clear_line(&mut owner, &typed);
    let line = format!("{} REMOTE-", harness::PROMPT);
    viewer.send(b"REMOTE-");
    viewer.wait_text(&line, STEP);
    resume.join().expect("resume the owner's attach");
    owner.wait_text(&line, STEP);
}

/// The highest `flow N` line of the flood on `screen`.
fn highest_flow(screen: &str) -> u64 {
    screen
        .split("flow ")
        .skip(1)
        .filter_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .max()
        .unwrap_or(0)
}

/// A pane floods output to a viewer behind a slow route (one relay, behind a proxy adding 150 ms
/// each way to both sides' connections; only the relay joins IPv4 host and IPv6 client): what the
/// viewer types beside it still reaches the host in about a round trip. Frames are pushed paced, at
/// most two the viewer has not applied, and pushes do not set off an output event for every client
/// each, so neither the route nor the viewer holds a backlog its input and replies wait behind
/// (unpaced, input took minutes here), and the flooding pane keeps updating on the viewer.
#[test]
fn typing_beside_a_flooding_pane_over_a_slow_route_arrives_promptly() {
    /// Far above what pacing allows (a few round trips), far below the unpaced backlog.
    const WITHIN: Duration = Duration::from_secs(15);
    const ROUNDS: usize = 3;
    let relays = [LocalRelay::start()];
    let proxies = [TcpProxy::start(relays[0].url())];
    let homed = |base: RemoteSettings| RemoteSettings {
        relay_urls: Some(vec![proxies[0].url()]),
        ..base
    };
    let host = Host::start(
        "flood-h",
        homed(RemoteSettings::loopback_host(reserve_udp_port())),
    );
    host.new_session("work");
    let mut owner = host.attach("work");
    let client = Client::new(
        "flood-c",
        &homed(RemoteSettings {
            bind_addr: Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
            ..RemoteSettings::default()
        }),
    );
    client.configure(PREFIX_KEYMAP);
    pair_only(&host, &client, ALIAS, DEVICE, Role::Full);
    let mut viewer = client.connect(ALIAS, "work");
    proxies[0].delay(Duration::from_millis(150));
    let idle = marker("idle");
    viewer.type_marker(&idle);
    owner.wait_text(&idle, STEP);

    viewer.send(
        b"i=0; while :; do i=$((i+1)); echo \"flow $i abcdefghijklmnopqrstuvwxyz0123456789\"; done\r",
    );
    viewer.wait_text("flow ", STEP);
    prefixed(&mut viewer, b"%");
    // A layout change costs the viewer several round trips; typing is measured after it.
    viewer.wait_screen("a vertical split", STEP, two_pane_border);
    owner.wait_screen("the viewer's split", STEP, two_pane_border);
    for round in 0..ROUNDS {
        let typed = marker(&format!("flood{round}"));
        let forwarded = proxies[0].forwarded();
        let started = Instant::now();
        viewer.type_marker(&typed);
        owner.wait_text(&typed, WITHIN);
        eprintln!(
            "typed beside the flood (round {round}) reached the host in {:?} ({} bytes through \
             the relay meanwhile)",
            started.elapsed(),
            proxies[0].forwarded() - forwarded
        );
    }
    let seen = highest_flow(&viewer.text());
    viewer.wait_screen("the flooding pane to keep updating", STEP, |screen| {
        highest_flow(screen) > seen
    });
}
