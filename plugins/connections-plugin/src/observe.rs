//! What the transport recorded about an endpoint or a connection (relays
//! connecting or refusing, every dial and incoming connection with its
//! outcome, paths opening and being selected) and what it knows beyond
//! that, in the hosting service's typed form and as people and scripts read
//! it: `remote doctor` shows this device's side, `remote status` the host's.
use bmux_connections_plugin_api::hosting_types::{Observation, ObservedDetail, ObservedEvent};
use bmux_plugin_sdk::rt::quic;
use serde_json::{Value, json};
use std::time::Duration;

/// `observation` in the hosting service's form.
#[must_use]
pub fn typed(observation: &quic::Observation) -> Observation {
    Observation {
        events: observation
            .events
            .iter()
            .map(|event| ObservedEvent {
                seq: event.seq,
                uptime_ms: u64::try_from(event.uptime.as_millis()).unwrap_or(u64::MAX),
                kind: event.kind.clone(),
                fields_json: Value::Object(event.fields.clone()).to_string(),
            })
            .collect(),
        details: observation
            .details
            .iter()
            .map(|(name, value)| ObservedDetail {
                name: name.clone(),
                value: value.to_string(),
                json: serde_json::to_string(value).unwrap_or_default(),
            })
            .collect(),
    }
}

/// Nothing recorded.
#[must_use]
pub const fn empty() -> Observation {
    Observation {
        events: Vec::new(),
        details: Vec::new(),
    }
}

/// `observation` for `--json`: events with their fields as objects, details
/// by name, both lossless.
#[must_use]
pub fn to_json(observation: &Observation) -> Value {
    json!({
        "events": observation.events.iter().map(|event| json!({
            "seq": event.seq,
            "uptime_ms": event.uptime_ms,
            "kind": event.kind,
            "fields": parse(&event.fields_json),
        })).collect::<Vec<_>>(),
        "details": observation
            .details
            .iter()
            .map(|detail| (detail.name.clone(), parse(&detail.json)))
            .collect::<serde_json::Map<_, _>>(),
    })
}

fn parse(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

/// Print `observation` under `title` (indented by `indent`), when it holds
/// anything: its latest `latest` events (all when `None`) and its details.
pub fn print(title: &str, indent: &str, observation: &Observation, latest: Option<usize>) {
    if observation.events.is_empty() && observation.details.is_empty() {
        return;
    }
    switchy_process::println!("{indent}{title}:");
    if !observation.events.is_empty() {
        let skipped = latest.map_or(0, |latest| observation.events.len().saturating_sub(latest));
        if skipped > 0 {
            switchy_process::println!(
                "{indent}  latest events (time since it started; {skipped} earlier in --json):"
            );
        } else {
            switchy_process::println!("{indent}  events (time since it started):");
        }
        for event in &observation.events[skipped..] {
            switchy_process::println!("{indent}    {}", event_line(event));
        }
    }
    if !observation.details.is_empty() {
        switchy_process::println!("{indent}  details:");
        for detail in &observation.details {
            switchy_process::println!("{indent}    {}: {}", detail.name, detail.value);
        }
    }
}

/// One event: when, its number, what, and its particulars.
#[must_use]
pub fn event_line(event: &ObservedEvent) -> String {
    let mut line = format!(
        "+{:.3}s #{} {}",
        Duration::from_millis(event.uptime_ms).as_secs_f64(),
        event.seq,
        event.kind
    );
    if let Value::Object(fields) = parse(&event.fields_json) {
        for (name, value) in &fields {
            line.push(' ');
            line.push_str(name);
            line.push('=');
            line.push_str(&field_text(name, value));
        }
    }
    line
}

/// A field as people read it: durations as durations, a protocol as text,
/// a route as its kind, address and RTT (its counters are in `--json`), a
/// detail as its value.
fn field_text(name: &str, value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "none".to_owned(),
        Value::Object(map) if map.contains_key("kind") && map.contains_key("remote") => {
            route_text(map)
        }
        Value::Object(map) if map.len() == 1 => {
            let (tag, inner) = map.iter().next().expect("one entry");
            match tag.as_str() {
                "bytes" => format!("{} B", field_text("", inner)),
                "rate" => format!("{} B/s", field_text("", inner)),
                "text" | "flag" | "count" | "number" | "duration" | "addr" | "list" | "map" => {
                    field_text(name, inner)
                }
                _ => format!("{{{tag}: {}}}", field_text(tag, inner)),
            }
        }
        Value::Object(map) => match (
            map.len(),
            map.get("secs").and_then(Value::as_u64),
            map.get("nanos")
                .and_then(Value::as_u64)
                .and_then(|nanos| u32::try_from(nanos).ok()),
        ) {
            (2, Some(secs), Some(nanos)) => format!("{:?}", Duration::new(secs, nanos)),
            _ => format!(
                "{{{}}}",
                map.iter()
                    .map(|(name, value)| format!("{name}: {}", field_text(name, value)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        },
        Value::Array(items) if name == "protocol" => {
            let bytes = items
                .iter()
                .filter_map(|item| item.as_u64().and_then(|byte| u8::try_from(byte).ok()))
                .collect::<Vec<_>>();
            String::from_utf8_lossy(&bytes).into_owned()
        }
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|item| field_text("", item))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => other.to_string(),
    }
}

/// A route: `Direct 10.0.0.2:1 rtt 3ms selected`.
fn route_text(route: &serde_json::Map<String, Value>) -> String {
    let field = |name: &str| {
        route
            .get(name)
            .map_or_else(String::new, |value| field_text(name, value))
    };
    let mut text = format!("{} {}", field("kind"), field("remote"));
    if route.get("rtt").is_some_and(|rtt| !rtt.is_null()) {
        text.push_str(" rtt ");
        text.push_str(&field("rtt"));
    }
    if route.get("selected") == Some(&Value::Bool(true)) {
        text.push_str(" selected");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_read_as_lines_with_durations_and_protocols_as_text() {
        let event = ObservedEvent {
            seq: 3,
            uptime_ms: 1_250,
            kind: "dial_succeeded".to_owned(),
            fields_json: json!({
                "attempt": 1,
                "elapsed": {"secs": 0, "nanos": 42_000_000},
                "protocol": [98, 109, 117, 120],
                "route": null,
                "hints": ["relay", {"ip": "10.0.0.2:1"}],
            })
            .to_string(),
        };
        assert_eq!(
            event_line(&event),
            "+1.250s #3 dial_succeeded attempt=1 elapsed=42ms hints=[relay, {ip: 10.0.0.2:1}] protocol=bmux route=none"
        );
    }

    #[test]
    fn routes_read_as_kind_address_and_rtt_and_details_as_values() {
        let event = ObservedEvent {
            seq: 1,
            uptime_ms: 0,
            kind: "path_selected".to_owned(),
            fields_json: json!({
                "to": {
                    "kind": "Direct",
                    "remote": "127.0.0.1:1",
                    "rtt": {"secs": 0, "nanos": 3_000_000},
                    "selected": true,
                    "details": {"current_mtu": {"bytes": 1326}},
                },
                "from": {"kind": "Relay", "remote": "https://relay.example/", "rtt": null, "selected": false},
                "mtu": {"bytes": 1326},
                "reason": {"text": "punched"},
            })
            .to_string(),
        };
        assert_eq!(
            event_line(&event),
            "+0.000s #1 path_selected from=Relay https://relay.example/ mtu=1326 B reason=punched to=Direct 127.0.0.1:1 rtt 3ms selected"
        );
    }

    #[test]
    fn the_typed_form_keeps_fields_and_details_lossless() {
        let observation = quic::Observation {
            events: vec![quic::ObservedEvent {
                seq: 0,
                at: std::time::SystemTime::UNIX_EPOCH,
                uptime: Duration::from_millis(7),
                kind: "relay_refused".to_owned(),
                fields: serde_json::Map::from_iter([(
                    "reason".to_owned(),
                    Value::from("over quota"),
                )]),
            }],
            details: [(
                "handshake".to_owned(),
                quic::Detail::Duration(Duration::from_millis(12)),
            )]
            .into(),
        };
        let json = to_json(&typed(&observation));
        assert_eq!(json["events"][0]["kind"], "relay_refused");
        assert_eq!(json["events"][0]["uptime_ms"], 7);
        assert_eq!(json["events"][0]["fields"]["reason"], "over quota");
        assert_eq!(
            json["details"]["handshake"],
            json!({"duration": {"secs": 0, "nanos": 12_000_000}})
        );
        assert_eq!(typed(&observation).details[0].value, "12ms");
    }
}
