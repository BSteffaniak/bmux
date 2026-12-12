//! Links as people read them: `switchy_connect`'s link and connector
//! reports (in their serde JSON form, the same on both sides of the hosting
//! service) as text. `remote doctor` shows this device's link to a host and
//! its homes' endpoints, `remote status` every live link to this host and
//! the hosting endpoints. `--json` prints the reports as they are.
//!
//! Routes, decisions, throttle evidence and connector reports read as
//! `switchy_connect` writes them (their `Display` forms); the parts of a
//! report the text does not show (event histories) are left out before it
//! is read, so events this build does not know never hide the rest.
use bmux_remote_transport::transport::links::ResumableReport;
use serde_json::Value;
use switchy_connect::observe::{ConnectorReport, RouteDecision, RouteReport};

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

/// `value` with `field` emptied, when it is an object that has it.
fn without(mut value: Value, field: &str) -> Value {
    if let Some(entry) = value.get_mut(field) {
        *entry = Value::Array(Vec::new());
    }
    value
}

/// A link report's routes, each read on its own (without its path
/// history): a route that does not read is left out.
fn routes(report: &Value) -> Vec<RouteReport> {
    report
        .get("routes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|route| {
            serde_json::from_value::<RouteReport>(without(route.clone(), "path_history")).ok()
        })
        .collect()
}

/// One line per route of a link report: backend, kind, remote, RTT,
/// throughput and state.
#[must_use]
pub fn route_lines(report: &Value) -> Vec<String> {
    routes(report).iter().map(ToString::to_string).collect()
}

/// A route decision under `label`: what it concluded, and every
/// candidate (best first) with its kind, measurements and score by
/// criterion.
fn decision_lines(label: &str, decision: &Value) -> Vec<String> {
    serde_json::from_value::<RouteDecision>(decision.clone())
        .map(|decision| {
            format!("{label}: {decision:#}")
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Each throttled route's evidence: who caught it, the plateau's rates,
/// the round trip over its lowest, how long it stays throttled and how
/// often it was caught.
fn throttle_lines(report: &Value) -> Vec<String> {
    routes(report)
        .iter()
        .filter_map(|route| route.throttled().map(|line| line.to_string()))
        .collect()
}

/// This side's streams on the link by kind (the report's `resumable`,
/// `switchy_connect`'s resumable streams, as it shows them): how many are
/// open and were opened, and the bytes each kind's applications wrote and
/// read; then the bytes they hold unacknowledged together, of the link's
/// budget.
fn stream_lines(report: &Value) -> Vec<String> {
    report
        .get("resumable")
        .filter(|streams| !streams.is_null())
        .and_then(|streams| serde_json::from_value::<ResumableReport>(streams.clone()).ok())
        .map(|streams| vec![format!("Streams: {streams}")])
        .unwrap_or_default()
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

/// A connector report's lines below its title: each backend (home) with
/// its relays and counters, and the connector's switches.
#[must_use]
pub fn connector_lines(report: &Value) -> Vec<String> {
    // The text shows neither its links nor any history.
    let mut report = without(without(report.clone(), "links"), "history");
    if let Some(backends) = report.get_mut("backends").and_then(Value::as_array_mut) {
        for backend in backends {
            *backend = without(backend.take(), "history");
        }
    }
    serde_json::from_value::<ConnectorReport>(report)
        .map(|report| report.to_string().lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// A connector report as text, under `title` (see [`connector_lines`]).
pub fn print_connector(title: &str, report: &Value) {
    println!("{title}:");
    for line in connector_lines(report) {
        println!("  {line}");
    }
}

#[cfg(test)]
#[path = "observe_links_tests.rs"]
mod pinned;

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
}
