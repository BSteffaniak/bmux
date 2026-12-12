//! Links as people read them: `switchy_connect`'s link and connector
//! reports (in their serde JSON form, the same on both sides of the hosting
//! service) as text. `remote doctor` shows this device's link to a host and
//! its homes' endpoints, `remote status` every live link to this host and
//! the hosting endpoints. `--json` prints the reports as they are.
use serde_json::Value;
use std::fmt::Write as _;

/// How many of a link's latest events the text shows.
const LATEST_EVENTS: usize = 12;

/// `text` with every control character (C0, DEL and C1: escape sequences
/// included) replaced, so text a peer chose (the names, relay URLs and
/// criteria in the decisions it sends) cannot drive the reader's terminal.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

/// Milliseconds of a serialized `Duration` (`{"secs": .., "nanos": ..}`).
fn millis(duration: &Value) -> Option<u64> {
    let secs = duration.get("secs")?.as_u64()?;
    let nanos = duration.get("nanos")?.as_u64()?;
    Some(secs.saturating_mul(1_000).saturating_add(nanos / 1_000_000))
}

/// `direct`, `relay <url>` or the other kind's name, of a serialized
/// `RouteKind`.
fn kind(kind: &Value) -> String {
    match kind {
        Value::String(name) => name.to_ascii_lowercase(),
        Value::Object(map) => {
            if let Some(relayed) = map.get("Relayed") {
                return format!(
                    "relay {}",
                    relayed.get("relay").and_then(Value::as_str).unwrap_or("?")
                );
            }
            if let Some(other) = map.get("Other") {
                return other
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("other")
                    .to_owned();
            }
            "unknown".to_owned()
        }
        _ => "unknown".to_owned(),
    }
}

fn rate(bytes_per_second: Option<u64>) -> String {
    bytes_per_second.map_or_else(String::new, |rate| {
        if rate >= 1_000_000 {
            format!(
                ", {:.1} MB/s",
                f64::from(u32::try_from(rate / 1_000).unwrap_or(u32::MAX)) / 1_000.0
            )
        } else {
            format!(", {} kB/s", rate / 1_000)
        }
    })
}

/// One line per route of a link report: backend, kind, remote, RTT,
/// throughput and state.
#[must_use]
pub fn route_lines(report: &Value) -> Vec<String> {
    let Some(routes) = report.get("routes").and_then(Value::as_array) else {
        return Vec::new();
    };
    routes
        .iter()
        .filter_map(|route| route.get("route"))
        .map(|route| {
            let path = route.get("route").unwrap_or(&Value::Null);
            let mut line = format!(
                "#{} {}: {}",
                route.get("id").and_then(Value::as_u64).unwrap_or_default(),
                route.get("backend").and_then(Value::as_str).unwrap_or("?"),
                kind(path.get("kind").unwrap_or(&Value::Null)),
            );
            if let Some(remote) = path.get("remote").and_then(Value::as_str)
                && !remote.is_empty()
                && !line.ends_with(remote)
            {
                let _ = write!(line, " ({remote})");
            }
            if let Some(rtt) = path.get("rtt").and_then(millis) {
                let _ = write!(line, ", rtt {rtt}ms");
            }
            line.push_str(&rate(route.get("throughput").and_then(Value::as_u64)));
            for (flag, label) in [
                ("current", "current"),
                ("draining", "draining"),
                ("throttled", "throttled"),
            ] {
                if route.get(flag).and_then(Value::as_bool) == Some(true) {
                    let _ = write!(line, " [{label}]");
                }
            }
            printable(&line)
        })
        .collect()
}

/// `#id` of a route id field, or `none`.
fn route_id(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_u64)
        .map_or_else(|| "none".to_owned(), |id| format!("#{id}"))
}

/// What a serialized `DecisionOutcome` concluded, with the routes it
/// moved between (`current` to `chosen`) for a switch.
fn outcome_text(decision: &Value) -> String {
    let outcome = decision.get("outcome").unwrap_or(&Value::Null);
    match outcome.get("outcome").and_then(Value::as_str) {
        Some("switch") => format!(
            "switch ({}) from {} to {}",
            outcome.get("reason").and_then(Value::as_str).unwrap_or("?"),
            route_id(decision.get("current")),
            route_id(decision.get("chosen")),
        ),
        Some("keep") => format!("keep {}", route_id(decision.get("chosen"))),
        Some("not_better_enough") => format!(
            "keep {}: the best is only {:.0}% better",
            route_id(decision.get("chosen")),
            outcome
                .get("improvement")
                .and_then(Value::as_f64)
                .unwrap_or_default()
                * 100.0
        ),
        Some("settling") => format!(
            "keep {}: the best must keep winning {}ms more",
            route_id(decision.get("chosen")),
            outcome
                .get("remaining")
                .and_then(millis)
                .unwrap_or_default()
        ),
        Some(other) => other.to_owned(),
        None => "?".to_owned(),
    }
}

/// A route decision under `label`: what it concluded, and every
/// candidate (best first) with its kind, measurements and score by
/// criterion.
fn decision_lines(label: &str, decision: &Value) -> Vec<String> {
    let mut lines = vec![format!("{label}: {}", outcome_text(decision))];
    for candidate in decision
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let parts: Vec<String> = candidate
            .get("breakdown")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|part| {
                format!(
                    "{} {:.2}x{}",
                    part.get("criterion").and_then(Value::as_str).unwrap_or("?"),
                    part.get("score")
                        .and_then(Value::as_f64)
                        .unwrap_or_default(),
                    part.get("weight")
                        .and_then(Value::as_f64)
                        .unwrap_or_default()
                )
            })
            .collect();
        let mut line = format!(
            "  {} {}: {}",
            route_id(candidate.get("route")),
            candidate
                .get("backend")
                .and_then(Value::as_str)
                .unwrap_or("?"),
            kind(candidate.get("kind").unwrap_or(&Value::Null)),
        );
        if let Some(rtt) = candidate.get("rtt").and_then(millis) {
            let _ = write!(line, ", rtt {rtt}ms");
        }
        line.push_str(&rate(candidate.get("throughput").and_then(Value::as_u64)));
        if candidate.get("throttled").and_then(Value::as_bool) == Some(true) {
            line.push_str(" [throttled]");
        }
        let _ = write!(
            line,
            ", score {:.2} ({})",
            candidate
                .get("total")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            parts.join(", ")
        );
        lines.push(line);
    }
    lines
}

/// Each throttled route's evidence: who caught it, the plateau's rates,
/// the round trip over its lowest, how long it stays throttled and how
/// often it was caught.
fn throttle_lines(report: &Value) -> Vec<String> {
    report
        .get("routes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|route| {
            let throttle = route.get("throttle").filter(|throttle| !throttle.is_null())?;
            Some(format!(
                "Throttled {} {} (caught by {}): rates {} B/s, rtt {}ms over a minimum {}ms, held {}s, {} strike(s)",
                route_id(route.pointer("/route/id")),
                route
                    .pointer("/route/backend")
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
                match throttle.get("source").and_then(Value::as_str) {
                    Some("local") => "this side",
                    Some("peer") => "the peer",
                    _ => "?",
                },
                throttle
                    .get("rates")
                    .and_then(Value::as_array)
                    .map(|rates| rates
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("/"))
                    .unwrap_or_default(),
                throttle.get("rtt").and_then(millis).unwrap_or_default(),
                throttle.get("min_rtt").and_then(millis).unwrap_or_default(),
                throttle
                    .get("hold")
                    .and_then(millis)
                    .unwrap_or_default()
                    / 1_000,
                throttle
                    .get("strikes")
                    .and_then(Value::as_u64)
                    .unwrap_or_default(),
            ))
        })
        .collect()
}

/// This side's streams on the link by kind (the report's `resumable`,
/// `switchy_connect`'s resumable streams): how many are open and were
/// opened, and the bytes each kind's applications wrote and read; then the
/// bytes they hold unacknowledged together, of the link's budget.
fn stream_lines(report: &Value) -> Vec<String> {
    let Some(streams) = report.get("resumable").filter(|streams| !streams.is_null()) else {
        return Vec::new();
    };
    let number =
        |value: &Value, field: &str| value.get(field).and_then(Value::as_u64).unwrap_or_default();
    let kinds: Vec<String> = streams
        .get("kinds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|kind| {
            format!(
                "{} {} open ({} opened), {} B sent, {} B received",
                kind.get("kind").and_then(Value::as_str).unwrap_or("?"),
                number(kind, "open"),
                number(kind, "opened"),
                number(kind, "bytes_sent"),
                number(kind, "bytes_received"),
            )
        })
        .collect();
    vec![format!(
        "Streams: {}; {} B unacknowledged of {} B",
        kinds.join("; "),
        number(streams, "buffered"),
        number(streams, "budget"),
    )]
}

/// A link report's lines below its title: routes, this side's latest
/// decision, the peer's (on the side that accepted the link, the
/// dialer's, which leads it), switches, throttle evidence, traffic, and
/// the latest events.
#[must_use]
pub fn link_lines(report: &Value) -> Vec<String> {
    let mut lines = route_lines(report);
    if lines.is_empty() {
        lines.push("no routes".to_owned());
    }
    for (field, label) in [
        ("decision", "Latest decision"),
        ("peer_decision", "Peer's latest decision"),
    ] {
        if let Some(decision) = report.get(field).filter(|decision| !decision.is_null()) {
            lines.extend(decision_lines(label, decision));
        }
    }
    if let Some(switches) = report.get("switches").and_then(Value::as_object)
        && !switches.is_empty()
    {
        let counts: Vec<String> = switches
            .iter()
            .map(|(reason, count)| format!("{reason} {}", count.as_u64().unwrap_or_default()))
            .collect();
        lines.push(format!("Switches: {}", counts.join(", ")));
    }
    lines.extend(throttle_lines(report));
    if let Some(traffic) = report.get("traffic") {
        let count = |name: &str| {
            traffic
                .get(name)
                .and_then(Value::as_u64)
                .unwrap_or_default()
        };
        lines.push(format!(
            "Traffic: {} stream(s) open, {} opened, {} accepted; {} B sent, {} B received",
            count("streams_open"),
            count("streams_opened"),
            count("streams_accepted"),
            count("bytes_sent"),
            count("bytes_received"),
        ));
    }
    lines.extend(stream_lines(report));
    if let Some(closed) = report.get("closed").filter(|closed| !closed.is_null()) {
        lines.push(format!("Closed: {closed}"));
    }
    let history = report
        .get("history")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    if !history.is_empty() {
        lines.push("Latest events:".to_owned());
        for record in &history[history.len().saturating_sub(LATEST_EVENTS)..] {
            let event = record.get("event").unwrap_or(&Value::Null);
            lines.push(format!(
                "  {:>8}ms {}",
                record.get("uptime").and_then(millis).unwrap_or_default(),
                event.get("type").and_then(Value::as_str).unwrap_or("?")
            ));
        }
    }
    // Decisions and throttle evidence may come from the peer.
    lines.iter().map(|line| printable(line)).collect()
}

/// A link report as text, under `title` (see [`link_lines`]).
pub fn print_link(title: &str, report: &Value) {
    println!("{title}:");
    for line in link_lines(report) {
        println!("  {line}");
    }
}

/// A connector report as text, under `title`: each backend (home) with its
/// relays and counters, and the connector's switches.
pub fn print_connector(title: &str, report: &Value) {
    println!("{title}:");
    let counters = report.pointer("/counters/backends");
    for backend in report
        .get("backends")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let name = backend.get("name").and_then(Value::as_str).unwrap_or("?");
        let relays: Vec<String> = backend
            .get("relays")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|relay| {
                format!(
                    "{}{}{}",
                    relay.get("url").and_then(Value::as_str).unwrap_or("?"),
                    if relay.get("home").and_then(Value::as_bool) == Some(true) {
                        " (home)"
                    } else {
                        ""
                    },
                    if relay.get("connected").and_then(Value::as_bool) == Some(true) {
                        ""
                    } else {
                        " (not connected)"
                    }
                )
            })
            .collect();
        let count = |field: &str| {
            counters
                .and_then(|counters| counters.get(name))
                .and_then(|counters| counters.get(field))
                .and_then(Value::as_u64)
                .unwrap_or_default()
        };
        let name = printable(name);
        println!(
            "  {name}: relays {}; dials {} ({} connected, {} failed), inbound {}, throttled {}, went direct {}",
            if relays.is_empty() {
                "none".to_owned()
            } else {
                printable(&relays.join(", "))
            },
            count("dials"),
            count("dials_connected"),
            count("dials_failed"),
            count("inbound"),
            count("throttled"),
            count("went_direct"),
        );
    }
    if let Some(switches) = report
        .pointer("/counters/switches")
        .and_then(Value::as_object)
        && !switches.is_empty()
    {
        let counts: Vec<String> = switches
            .iter()
            .map(|(reason, count)| format!("{reason} {}", count.as_u64().unwrap_or_default()))
            .collect();
        println!("  Switches: {}", counts.join(", "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn link_lines_count_each_kinds_streams_and_bytes() {
        let report = json!({
            "routes": [],
            "resumable": {
                "buffered": 4096,
                "budget": 8_388_608,
                "kinds": [
                    {"kind": "session", "open": 3, "opened": 3, "bytes_sent": 120, "bytes_received": 4500},
                    {"kind": "forward", "open": 1, "opened": 7, "bytes_sent": 900, "bytes_received": 31},
                ],
            },
        });
        let lines = link_lines(&report);
        assert!(
            lines.contains(&"Streams: session 3 open (3 opened), 120 B sent, 4500 B received; forward 1 open (7 opened), 900 B sent, 31 B received; 4096 B unacknowledged of 8388608 B".to_owned()),
            "{lines:?}"
        );
        // A report without streams (a peer's, or an older one) shows none.
        assert!(
            !link_lines(&json!({"routes": []}))
                .iter()
                .any(|line| line.starts_with("Streams:"))
        );
    }

    /// A report's streams as `switchy_connect` serializes them (every
    /// field), pinned as bmux showed them before `switchy_connect`
    /// rendered them.
    #[test]
    fn link_lines_show_serialized_streams_as_they_did() {
        let report = json!({
            "routes": [],
            "resumable": {
                "buffered": 70_000,
                "budget": 8_388_608,
                "kinds": [
                    {"id": 0, "kind": "session", "open": 2, "opened": 9, "bytes_sent": 1_048_576,
                        "bytes_received": 65_536, "buffered": 69_000, "held_back": 1},
                    {"id": 1, "kind": "forward", "open": 0, "opened": 0, "bytes_sent": 0,
                        "bytes_received": 0, "buffered": 1_000, "held_back": 0},
                ],
            },
        });
        assert_eq!(
            link_lines(&report),
            [
                "no routes",
                "Streams: session 2 open (9 opened), 1048576 B sent, 65536 B received; forward 0 open (0 opened), 0 B sent, 0 B received; 70000 B unacknowledged of 8388608 B",
            ]
        );
    }

    /// Names, relays and criteria the peer chose reach the terminal with
    /// their control characters (escape sequences) replaced.
    #[test]
    fn link_lines_replace_control_characters_from_the_peer() {
        let report = json!({
            "routes": [],
            "peer_decision": {"current": 1, "chosen": 2,
                "outcome": {"outcome": "switch", "reason": "throttled"},
                "candidates": [
                    {"route": 2, "backend": "evil\u{1b}]0;owned\u{7}",
                        "kind": {"Relayed": {"relay": "https://r\u{1b}[2J.example/"}},
                        "rtt": null, "throughput": null, "throttled": false, "total": 1.0,
                        "breakdown": [{"criterion": "x\u{9b}31m", "weight": 1.0, "score": 1.0}]},
                ]},
        });
        let lines = link_lines(&report);
        assert!(
            lines.iter().all(|line| !line.chars().any(char::is_control)),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"  #2 evil\u{fffd}]0;owned\u{fffd}: relay https://r\u{fffd}[2J.example/, score 1.00 (x\u{fffd}31m 1.00x1)".to_owned()),
            "{lines:?}"
        );
    }

    #[test]
    fn route_lines_name_each_route_and_its_state() {
        let report = json!({
            "routes": [
                {"route": {"id": 1, "backend": "n0", "current": false, "draining": true,
                    "throttled": true, "throughput": 120_000,
                    "route": {"kind": {"Relayed": {"relay": "https://n0.example/"}},
                        "remote": "https://n0.example/", "rtt": {"secs": 0, "nanos": 41_000_000}}}},
                {"route": {"id": 2, "backend": "bmux", "current": true, "draining": false,
                    "throttled": false, "throughput": null,
                    "route": {"kind": "Direct", "remote": "192.0.2.7:7443", "rtt": null}}},
            ],
        });
        assert_eq!(
            route_lines(&report),
            [
                "#1 n0: relay https://n0.example/, rtt 41ms, 120 kB/s [draining] [throttled]",
                "#2 bmux: direct (192.0.2.7:7443) [current]",
            ]
        );
    }

    #[test]
    fn decisions_show_the_outcome_the_switch_and_each_score() {
        let decision = json!({
            "current": 1, "best": 2, "chosen": 2,
            "outcome": {"outcome": "switch", "reason": "throttled"},
            "candidates": [
                {"route": 2, "backend": "bmux", "kind": {"Relayed": {"relay": "https://b.example/"}},
                    "rtt": {"secs": 0, "nanos": 30_000_000}, "throughput": null, "throttled": false,
                    "total": 5.5,
                    "breakdown": [{"criterion": "avoid_throttled", "weight": 4.0, "score": 1.0}]},
                {"route": 1, "backend": "n0", "kind": "Direct", "rtt": null,
                    "throughput": 20_000, "throttled": true, "total": 1.25,
                    "breakdown": [{"criterion": "avoid_throttled", "weight": 4.0, "score": 0.0}]},
            ],
        });
        assert_eq!(
            decision_lines("Latest decision", &decision),
            [
                "Latest decision: switch (throttled) from #1 to #2",
                "  #2 bmux: relay https://b.example/, rtt 30ms, score 5.50 (avoid_throttled 1.00x4)",
                "  #1 n0: direct, 20 kB/s [throttled], score 1.25 (avoid_throttled 0.00x4)",
            ]
        );
        let kept = json!({"current": 2, "chosen": 2, "outcome": {"outcome": "keep"},
            "candidates": []});
        assert_eq!(
            decision_lines("Latest decision", &kept),
            ["Latest decision: keep #2"]
        );
        let settling = json!({"current": 2, "chosen": 2,
            "outcome": {"outcome": "settling", "remaining": {"secs": 1, "nanos": 500_000_000}},
            "candidates": []});
        assert_eq!(
            outcome_text(&settling),
            "keep #2: the best must keep winning 1500ms more"
        );
    }

    /// The side that accepted a link shows the dialer's decision beside its
    /// own, and each throttled route's evidence.
    #[test]
    fn link_lines_show_the_peers_decision_and_throttle_evidence() {
        let report = json!({
            "routes": [
                {"route": {"id": 1, "backend": "custom", "current": false, "draining": true,
                    "throttled": true, "throughput": 16_000,
                    "route": {"kind": {"Relayed": {"relay": "http://127.0.0.1:1/"}},
                        "remote": "http://127.0.0.1:1/", "rtt": null}},
                 "throttle": {"source": "local", "rates": [16_000, 16_100, 15_900],
                    "rtt": {"secs": 0, "nanos": 400_000_000}, "min_rtt": {"secs": 0, "nanos": 2_000_000},
                    "hold": {"secs": 5, "nanos": 0}, "strikes": 1}},
                {"route": {"id": 2, "backend": "standby", "current": true, "draining": false,
                    "throttled": false, "throughput": null,
                    "route": {"kind": {"Relayed": {"relay": "http://127.0.0.1:2/"}},
                        "remote": "http://127.0.0.1:2/", "rtt": null}},
                 "throttle": null},
            ],
            "decision": null,
            "peer_decision": {"current": 1, "best": 2, "chosen": 2,
                "outcome": {"outcome": "switch", "reason": "throttled"}, "candidates": []},
            "switches": {"peer": 1},
        });
        let lines = link_lines(&report);
        assert_eq!(
            lines,
            [
                "#1 custom: relay http://127.0.0.1:1/, 16 kB/s [draining] [throttled]",
                "#2 standby: relay http://127.0.0.1:2/ [current]",
                "Peer's latest decision: switch (throttled) from #1 to #2",
                "Switches: peer 1",
                "Throttled #1 custom (caught by this side): rates 16000/16100/15900 B/s, rtt 400ms over a minimum 2ms, held 5s, 1 strike(s)",
            ]
        );
    }
}
