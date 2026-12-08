//! Links as people read them: `switchy_connect`'s link and connector
//! reports (in their serde JSON form, the same on both sides of the hosting
//! service) as text. `remote doctor` shows this device's link to a host and
//! its homes' endpoints, `remote status` every live link to this host and
//! the hosting endpoints. `--json` prints the reports as they are.
use serde_json::Value;
use std::fmt::Write as _;

/// How many of a link's latest events the text shows.
const LATEST_EVENTS: usize = 12;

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
            line
        })
        .collect()
}

/// The latest route decision: what it concluded, and every candidate's
/// score with its parts.
fn decision_lines(decision: &Value) -> Vec<String> {
    let outcome = decision.get("outcome").unwrap_or(&Value::Null);
    let concluded = match outcome.get("outcome").and_then(Value::as_str) {
        Some("switch") => format!(
            "switch ({})",
            outcome.get("reason").and_then(Value::as_str).unwrap_or("?")
        ),
        Some("not_better_enough") => format!(
            "keep: the best is only {:.0}% better",
            outcome
                .get("improvement")
                .and_then(Value::as_f64)
                .unwrap_or_default()
                * 100.0
        ),
        Some("settling") => format!(
            "settling: the best must keep winning {}ms more",
            outcome
                .get("remaining")
                .and_then(millis)
                .unwrap_or_default()
        ),
        Some(other) => other.to_owned(),
        None => "?".to_owned(),
    };
    let mut lines = vec![format!("Latest decision: {concluded}")];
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
        lines.push(format!(
            "  #{} {} score {:.2} ({})",
            candidate
                .get("route")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            candidate
                .get("backend")
                .and_then(Value::as_str)
                .unwrap_or("?"),
            candidate
                .get("total")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            parts.join(", ")
        ));
    }
    lines
}

/// A link report as text, under `title`.
pub fn print_link(title: &str, report: &Value) {
    println!("{title}:");
    let routes = route_lines(report);
    if routes.is_empty() {
        println!("  no routes");
    }
    for line in routes {
        println!("  {line}");
    }
    if let Some(decision) = report
        .get("decision")
        .filter(|decision| !decision.is_null())
    {
        for line in decision_lines(decision) {
            println!("  {line}");
        }
    }
    if let Some(switches) = report.get("switches").and_then(Value::as_object)
        && !switches.is_empty()
    {
        let counts: Vec<String> = switches
            .iter()
            .map(|(reason, count)| format!("{reason} {}", count.as_u64().unwrap_or_default()))
            .collect();
        println!("  Switches: {}", counts.join(", "));
    }
    for route in report
        .get("routes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(throttle) = route.get("throttle").filter(|throttle| !throttle.is_null()) {
            println!(
                "  Throttled #{} ({}): rates {} B/s, rtt {}ms over a minimum {}ms, {} strike(s)",
                route
                    .pointer("/route/id")
                    .and_then(Value::as_u64)
                    .unwrap_or_default(),
                throttle
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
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
                    .get("strikes")
                    .and_then(Value::as_u64)
                    .unwrap_or_default(),
            );
        }
    }
    if let Some(traffic) = report.get("traffic") {
        let count = |name: &str| {
            traffic
                .get(name)
                .and_then(Value::as_u64)
                .unwrap_or_default()
        };
        println!(
            "  Traffic: {} stream(s) open, {} opened, {} accepted; {} B sent, {} B received",
            count("streams_open"),
            count("streams_opened"),
            count("streams_accepted"),
            count("bytes_sent"),
            count("bytes_received"),
        );
    }
    if let Some(closed) = report.get("closed").filter(|closed| !closed.is_null()) {
        println!("  Closed: {closed}");
    }
    let history = report
        .get("history")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    if !history.is_empty() {
        println!("  Latest events:");
        for record in &history[history.len().saturating_sub(LATEST_EVENTS)..] {
            let event = record.get("event").unwrap_or(&Value::Null);
            println!(
                "    {:>8}ms {}",
                record.get("uptime").and_then(millis).unwrap_or_default(),
                event.get("type").and_then(Value::as_str).unwrap_or("?")
            );
        }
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
        println!(
            "  {name}: relays {}; dials {} ({} connected, {} failed), inbound {}, throttled {}, went direct {}",
            if relays.is_empty() {
                "none".to_owned()
            } else {
                relays.join(", ")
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
    fn decisions_show_the_outcome_and_each_score() {
        let decision = json!({
            "outcome": {"outcome": "switch", "reason": "throttled"},
            "candidates": [{"route": 2, "backend": "bmux", "total": 5.5,
                "breakdown": [{"criterion": "avoid_throttled", "weight": 4.0, "score": 1.0}]}],
        });
        assert_eq!(
            decision_lines(&decision),
            [
                "Latest decision: switch (throttled)",
                "  #2 bmux score 5.50 (avoid_throttled 1.00x4)",
            ]
        );
    }
}
