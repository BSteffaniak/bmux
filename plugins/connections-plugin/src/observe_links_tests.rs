//! Link and connector reports as `switchy_connect` serializes them (every
//! field), with the text bmux shows for them pinned as it was before
//! `switchy_connect` rendered routes, decisions, throttle evidence and
//! connector reports itself.

use super::{connector_lines, link_lines, route_lines};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};
use switchy_connect::observe::{
    BackendCounters, BackendReport, ConnectorCounters, ConnectorReport, CriterionScore,
    DecisionOutcome, LinkReport, ResumableKindReport, ResumableReport, RouteDecision, RouteReport,
    ScoredRoute, Security, SwitchReason, ThrottleEvidence, ThrottleSource, TrafficCounts,
};
use switchy_connect::{LinkEvent, LinkRoute};
use switchy_p2p::{
    CloseReason, Details, Observed, PeerAddr, RelayStatus, RouteInfo, RouteKind, SecretKey,
};

fn relayed(url: &str) -> RouteKind {
    RouteKind::Relayed {
        relay: url.to_owned(),
    }
}

fn link_route(id: u32, backend: &str, kind: RouteKind, remote: &str) -> LinkRoute {
    let info = RouteInfo {
        kind,
        remote: remote.to_owned(),
        rtt: None,
        selected: true,
        stats: None,
        details: Details::new(),
    };
    LinkRoute {
        id,
        backend: backend.to_owned(),
        route: info.clone(),
        paths: vec![info],
        current: false,
        draining: false,
        throughput: None,
        throttled: false,
    }
}

fn route(route: LinkRoute) -> RouteReport {
    RouteReport {
        route,
        security: Security::Native { description: None },
        joined_at: SystemTime::UNIX_EPOCH,
        attempt: Some(3),
        traffic: TrafficCounts::default(),
        throttle: None,
        details: Details::new(),
        path_history: Vec::new(),
    }
}

fn scored(
    route: u32,
    backend: &str,
    kind: RouteKind,
    total: f64,
    breakdown: &[(&str, f64, f64)],
) -> ScoredRoute {
    ScoredRoute {
        route,
        backend: backend.to_owned(),
        kind,
        rtt: None,
        throughput: None,
        throttled: false,
        total,
        breakdown: breakdown
            .iter()
            .map(|(criterion, weight, score)| CriterionScore {
                criterion: (*criterion).to_owned(),
                weight: *weight,
                score: *score,
            })
            .collect(),
    }
}

fn observed(seq: u64, uptime_ms: u64, event: LinkEvent) -> Observed<LinkEvent> {
    Observed {
        seq,
        at: SystemTime::UNIX_EPOCH,
        uptime: Duration::from_millis(uptime_ms),
        event,
    }
}

/// A switch off a throttled relay, with every candidate's scores.
fn switch_decision() -> RouteDecision {
    let mut best = scored(
        2,
        "bmux",
        RouteKind::Direct,
        5.5,
        &[("latency", 2.0, 0.75), ("avoid_throttled", 4.0, 1.0)],
    );
    best.rtt = Some(Duration::from_millis(3));
    best.throughput = Some(2_000_000);
    let mut worst = scored(
        1,
        "n0",
        relayed("https://n0.example/"),
        1.25,
        &[("latency", 2.0, 0.625), ("avoid_throttled", 4.0, 0.0)],
    );
    worst.throttled = true;
    worst.throughput = Some(16_000);
    RouteDecision {
        at: SystemTime::UNIX_EPOCH,
        candidates: vec![best, worst],
        current: Some(1),
        best: Some(2),
        chosen: Some(2),
        outcome: DecisionOutcome::Switch {
            reason: SwitchReason::Throttled,
        },
    }
}

/// A dialing side's link: a throttled, draining relay route and a current
/// direct one, a switch with every candidate's scores, switches, traffic,
/// streams, a close and some history.
fn busy_link() -> LinkReport {
    let mut relay = link_route(
        1,
        "n0",
        relayed("https://n0.example/"),
        "https://n0.example/",
    );
    relay.route.rtt = Some(Duration::from_millis(41));
    relay.throughput = Some(1_234_567);
    relay.draining = true;
    relay.throttled = true;
    let mut relay = route(relay);
    relay.throttle = Some(ThrottleEvidence {
        source: ThrottleSource::Peer,
        rates: vec![16_000, 16_100, 15_900],
        rtt: Some(Duration::from_millis(400)),
        min_rtt: Some(Duration::from_millis(2)),
        hold: Duration::from_millis(5_900),
        strikes: 2,
    });
    let mut direct = link_route(2, "bmux", RouteKind::Direct, "192.0.2.7:7443");
    direct.route.rtt = Some(Duration::from_micros(2_500));
    direct.throughput = Some(999);
    direct.current = true;
    LinkReport {
        id: 7,
        peer: SecretKey::generate().public(),
        protocol: b"bmux/session/2".to_vec(),
        dialer: true,
        opened_at: SystemTime::UNIX_EPOCH,
        routes: vec![route(direct), relay],
        decision: Some(switch_decision()),
        peer_decision: None,
        traffic: TrafficCounts {
            streams_open: 2,
            streams_opened: 5,
            streams_accepted: 1,
            bytes_sent: 4_096,
            bytes_received: 65_536,
            datagrams_sent: 0,
            datagrams_received: 0,
        },
        switches: BTreeMap::from([
            (SwitchReason::First, 1),
            (SwitchReason::Throttled, 2),
            (SwitchReason::Better, 1),
        ]),
        closed: Some(CloseReason::ApplicationClosed {
            code: 4,
            reason: b"released".to_vec(),
        }),
        history: (0..14)
            .map(|seq| observed(seq, seq * 1_250, LinkEvent::Reconnecting { attempt: seq }))
            .chain([observed(
                14,
                20_000,
                LinkEvent::RouteAdded {
                    route: link_route(3, "lan", RouteKind::Direct, "10.0.0.2:1"),
                    standby: true,
                },
            )])
            .collect(),
        resumable: Some(ResumableReport {
            buffered: 70_000,
            budget: 8_388_608,
            kinds: vec![ResumableKindReport {
                id: 0,
                kind: "session".to_owned(),
                open: 2,
                opened: 9,
                bytes_sent: 1_048_576,
                bytes_received: 65_536,
                buffered: 69_000,
                held_back: 1,
            }],
        }),
    }
}

/// The side that accepted a link: its own decisions keep, the peer's
/// settle or are not better enough, and names come with control
/// characters.
fn following_link(peer_outcome: DecisionOutcome) -> LinkReport {
    let mut other = link_route(
        4,
        "pipes\u{1b}[2J",
        RouteKind::Other {
            kind: "unix".to_owned(),
        },
        "/run/app.sock",
    );
    other.current = true;
    let mut quiet = link_route(5, "standby", relayed("https://b.example/"), "");
    quiet.throughput = Some(1_000_000);
    LinkReport {
        id: 8,
        peer: SecretKey::generate().public(),
        protocol: b"bmux/session/2".to_vec(),
        dialer: false,
        opened_at: SystemTime::UNIX_EPOCH,
        routes: vec![route(other), route(quiet)],
        decision: Some(RouteDecision {
            at: SystemTime::UNIX_EPOCH,
            candidates: vec![scored(
                4,
                "pipes\u{1b}[2J",
                RouteKind::Other {
                    kind: "unix".to_owned(),
                },
                0.5,
                &[("prefer\u{9b}", 1.0, 0.5)],
            )],
            current: Some(4),
            best: Some(4),
            chosen: Some(4),
            outcome: DecisionOutcome::Keep,
        }),
        peer_decision: Some(RouteDecision {
            at: SystemTime::UNIX_EPOCH,
            candidates: Vec::new(),
            current: None,
            best: Some(5),
            chosen: Some(5),
            outcome: peer_outcome,
        }),
        traffic: TrafficCounts::default(),
        switches: BTreeMap::new(),
        closed: None,
        history: Vec::new(),
        resumable: None,
    }
}

fn relay(url: &str, home: bool, connected: bool) -> RelayStatus {
    RelayStatus {
        url: url.to_owned(),
        home,
        connected,
        latency: None,
        preferred: false,
        refused: None,
    }
}

fn backend(name: &str, relays: Vec<RelayStatus>) -> BackendReport {
    BackendReport {
        name: name.to_owned(),
        hints: Vec::new(),
        relays,
        details: Details::new(),
        history: Vec::new(),
    }
}

fn connector() -> ConnectorReport {
    let secret = SecretKey::generate();
    let mut counters = ConnectorCounters::default();
    counters.backends.insert(
        "n0".to_owned(),
        BackendCounters {
            dials: 4,
            dials_connected: 3,
            dials_failed: 1,
            inbound: 2,
            throttled: 1,
            went_direct: 2,
            ..BackendCounters::default()
        },
    );
    counters.switches = BTreeMap::from([
        (SwitchReason::First, 3),
        (SwitchReason::Failover, 1),
        (SwitchReason::Peer, 2),
        (SwitchReason::Better, 1),
    ]);
    ConnectorReport {
        id: secret.public(),
        addr: PeerAddr::new(secret.public()),
        started_at: SystemTime::UNIX_EPOCH,
        backends: vec![
            backend(
                "n0",
                vec![
                    relay("https://n0.example/", true, true),
                    relay("https://n1.example/", false, false),
                ],
            ),
            backend(
                "bmux\u{7}",
                vec![relay("https://r\u{1b}.example/", true, false)],
            ),
            backend("lookup", Vec::new()),
        ],
        links: vec![busy_link()],
        counters,
        history: Vec::new(),
    }
}

fn json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).expect("serialize")
}

#[test]
fn a_busy_links_text_is_pinned() {
    let report = json(&busy_link());
    assert_eq!(
        route_lines(&report),
        [
            "#2 bmux: direct (192.0.2.7:7443), rtt 2ms, 0 kB/s [current]",
            "#1 n0: relay https://n0.example/, rtt 41ms, 1.2 MB/s [draining] [throttled]",
        ]
    );
    assert_eq!(
        link_lines(&report),
        [
            "#2 bmux: direct (192.0.2.7:7443), rtt 2ms, 0 kB/s [current]",
            "#1 n0: relay https://n0.example/, rtt 41ms, 1.2 MB/s [draining] [throttled]",
            "Latest decision: switch (throttled) from #1 to #2",
            "  #2 bmux: direct, rtt 3ms, 2.0 MB/s, score 5.50 (latency 0.75x2, avoid_throttled 1.00x4)",
            "  #1 n0: relay https://n0.example/, 16 kB/s [throttled], score 1.25 (latency 0.62x2, avoid_throttled 0.00x4)",
            "Switches: better 1, first 1, throttled 2",
            "Throttled #1 n0 (caught by the peer): rates 16000/16100/15900 B/s, rtt 400ms over a minimum 2ms, held 5s, 2 strike(s)",
            "Traffic: 2 stream(s) open, 5 opened, 1 accepted; 4096 B sent, 65536 B received",
            "Streams: session 2 open (9 opened), 1048576 B sent, 65536 B received; 70000 B unacknowledged of 8388608 B",
            "Closed: {\"ApplicationClosed\":{\"code\":4,\"reason\":[114,101,108,101,97,115,101,100]}}",
            "Latest events:",
            "      3750ms reconnecting",
            "      5000ms reconnecting",
            "      6250ms reconnecting",
            "      7500ms reconnecting",
            "      8750ms reconnecting",
            "     10000ms reconnecting",
            "     11250ms reconnecting",
            "     12500ms reconnecting",
            "     13750ms reconnecting",
            "     15000ms reconnecting",
            "     16250ms reconnecting",
            "     20000ms route_added",
        ]
    );
}

#[test]
fn a_following_links_text_is_pinned() {
    let settling = json(&following_link(DecisionOutcome::Settling {
        remaining: Duration::from_millis(1_500),
    }));
    assert_eq!(
        link_lines(&settling),
        [
            "#4 pipes\u{fffd}[2J: unix (/run/app.sock) [current]",
            "#5 standby: relay https://b.example/, 1.0 MB/s",
            "Latest decision: keep #4",
            "  #4 pipes\u{fffd}[2J: unix, score 0.50 (prefer\u{fffd} 0.50x1)",
            "Peer's latest decision: keep #5: the best must keep winning 1500ms more",
            "Traffic: 0 stream(s) open, 0 opened, 0 accepted; 0 B sent, 0 B received",
        ]
    );
    let not_better = json(&following_link(DecisionOutcome::NotBetterEnough {
        improvement: 0.046,
    }));
    assert_eq!(
        link_lines(&not_better),
        [
            "#4 pipes\u{fffd}[2J: unix (/run/app.sock) [current]",
            "#5 standby: relay https://b.example/, 1.0 MB/s",
            "Latest decision: keep #4",
            "  #4 pipes\u{fffd}[2J: unix, score 0.50 (prefer\u{fffd} 0.50x1)",
            "Peer's latest decision: keep #5: the best is only 5% better",
            "Traffic: 0 stream(s) open, 0 opened, 0 accepted; 0 B sent, 0 B received",
        ]
    );
}

#[test]
fn a_connectors_text_is_pinned() {
    assert_eq!(
        connector_lines(&json(&connector())),
        [
            "n0: relays https://n0.example/ (home), https://n1.example/ (not connected); dials 4 (3 connected, 1 failed), inbound 2, throttled 1, went direct 2",
            "bmux\u{fffd}: relays https://r\u{fffd}.example/ (home) (not connected); dials 0 (0 connected, 0 failed), inbound 0, throttled 0, went direct 0",
            "lookup: relays none; dials 0 (0 connected, 0 failed), inbound 0, throttled 0, went direct 0",
            "Switches: better 1, failover 1, first 3, peer 2",
        ]
    );
    let empty = ConnectorReport {
        backends: Vec::new(),
        counters: ConnectorCounters::default(),
        ..connector()
    };
    assert_eq!(connector_lines(&json(&empty)), Vec::<String>::new());
}
