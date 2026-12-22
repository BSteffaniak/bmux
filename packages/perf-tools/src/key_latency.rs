//! Keystroke latency from latency traces (`bmux_perf_telemetry::trace`).
//!
//! The marks of one keystroke come from several processes: the window or test that
//! admitted the key (`latency.key.*`, carrying the key's `seq`), the server
//! (`latency.server.*`), the pane runtime (`latency.pane.*`, carrying the pane id), the
//! attach client (`latency.attach.*`) and the native window (`latency.bterm.*`). Every
//! mark has `t_ns` on one machine-wide clock. A keystroke's stages are joined in order:
//! each stage is the first mark of its kind, at or after the previous stage, that matches
//! what the keystroke is known by (its `seq` for key marks, the pane its input was
//! written to for pane and attach-frame marks). Keys are expected one at a time (each
//! waits for its echo), as the echo benchmarks send them; overlapping keystrokes can be
//! credited with one another's frames.
//!
//! [`derive`] turns the marks into one `key_latency` phase event per keystroke with
//! `key_to_<stage>_us` fields, which `perf/bterm-key-latency.toml` reports on.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// One stage of a keystroke's path, in order.
struct Stage {
    /// Field suffix: `key_to_<name>_us`.
    name: &'static str,
    phase: &'static str,
    matching: Matching,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Matching {
    /// Carries the keystroke's `seq`.
    Seq,
    /// Carries the `pane_id` the keystroke was written to.
    Pane,
    /// The server request the input arrived as (`operation` names the input route).
    InputRequest,
    /// The same server request as the previous `InputRequest` stage (`request_id`).
    SameRequest,
    /// Any mark of the phase (process-wide; frames are not per pane there).
    Any,
}

/// The input route the key is written through.
const INPUT_OPERATIONS: [&str; 2] = ["pane-direct-input", "attach-input"];

const STAGES: &[Stage] = &[
    Stage {
        name: "attach_dequeue",
        phase: "latency.key.attach_dequeue",
        matching: Matching::Seq,
    },
    Stage {
        name: "socket_write",
        phase: "latency.key.socket_write",
        matching: Matching::Seq,
    },
    Stage {
        name: "server_received",
        phase: "latency.server.request_received",
        matching: Matching::InputRequest,
    },
    Stage {
        name: "lane_admit",
        phase: "latency.server.request_started",
        matching: Matching::SameRequest,
    },
    Stage {
        name: "input_resolved",
        phase: "latency.pane.input_resolved",
        matching: Matching::Pane,
    },
    Stage {
        name: "pty_write",
        phase: "latency.pane.pty_written",
        matching: Matching::Pane,
    },
    Stage {
        name: "pty_read",
        phase: "latency.pane.pty_read",
        matching: Matching::Pane,
    },
    Stage {
        name: "frame_built",
        phase: "latency.pane.frame_built",
        matching: Matching::Pane,
    },
    Stage {
        name: "frame_written",
        phase: "latency.server.frame_written",
        matching: Matching::Any,
    },
    Stage {
        name: "frame_received",
        phase: "latency.attach.frame_received",
        matching: Matching::Pane,
    },
    Stage {
        name: "frame_applied",
        phase: "latency.attach.frame_applied",
        matching: Matching::Pane,
    },
    Stage {
        name: "frame",
        phase: "latency.attach.published",
        matching: Matching::Any,
    },
    Stage {
        name: "output_received",
        phase: "latency.bterm.output_received",
        matching: Matching::Any,
    },
    Stage {
        name: "surface_acquired",
        phase: "latency.bterm.surface_acquired",
        matching: Matching::Any,
    },
    Stage {
        name: "present",
        phase: "latency.bterm.presented",
        matching: Matching::Any,
    },
];

/// A mark: its time and its fields.
struct Mark<'a> {
    t_ns: u64,
    event: &'a Value,
}

fn str_field<'a>(event: &'a Value, key: &str) -> Option<&'a str> {
    event.get(key).and_then(Value::as_str)
}

fn u64_field(event: &Value, key: &str) -> Option<u64> {
    event.get(key).and_then(Value::as_u64)
}

#[allow(clippy::cast_precision_loss)] // Nanosecond spans of a benchmark fit an f64 exactly enough.
fn micros(from: u64, to: u64) -> f64 {
    to.saturating_sub(from) as f64 / 1000.0
}

/// One `key_latency` event per traced keystroke in `events`, in key order.
///
/// `scenario` is copied into each event. A keystroke's `key_to_frame_us` is its exact
/// acceptance (`latency.key.accepted`, written by an echo benchmark when the echo was in
/// an accepted frame) when there is one, else its first published frame after its echo
/// was applied. Stages with no mark are left out of the event.
#[must_use]
pub fn derive(events: &[Value], scenario: &str) -> Vec<Value> {
    let mut by_phase: BTreeMap<&str, Vec<Mark<'_>>> = BTreeMap::new();
    for event in events {
        let (Some(phase), Some(t_ns)) = (str_field(event, "phase"), u64_field(event, "t_ns"))
        else {
            continue;
        };
        if phase.starts_with("latency.") {
            by_phase
                .entry(phase)
                .or_default()
                .push(Mark { t_ns, event });
        }
    }
    for marks in by_phase.values_mut() {
        marks.sort_by_key(|mark| mark.t_ns);
    }
    let accepted: BTreeMap<u64, u64> = by_phase
        .get("latency.key.accepted")
        .into_iter()
        .flatten()
        .filter_map(|mark| Some((u64_field(mark.event, "seq")?, mark.t_ns)))
        .collect();
    let Some(keys) = by_phase.get("latency.key.input") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in keys {
        let Some(seq) = u64_field(key.event, "seq") else {
            continue;
        };
        let t0 = u64_field(key.event, "t0_ns").unwrap_or(key.t_ns);
        let mut fields = Map::new();
        fields.insert("phase".into(), json!("key_latency"));
        fields.insert("scenario".into(), json!(scenario));
        fields.insert("seq".into(), json!(seq));
        let mut after = t0;
        let mut pane: Option<&str> = None;
        let mut request: Option<u64> = None;
        for stage in STAGES {
            let Some(marks) = by_phase.get(stage.phase) else {
                continue;
            };
            let start = marks.partition_point(|mark| mark.t_ns < after);
            let found = marks[start..].iter().find(|mark| match stage.matching {
                Matching::Seq => u64_field(mark.event, "seq") == Some(seq),
                Matching::Pane => {
                    pane.is_none_or(|pane| str_field(mark.event, "pane_id") == Some(pane))
                }
                Matching::InputRequest => str_field(mark.event, "operation")
                    .is_some_and(|operation| INPUT_OPERATIONS.contains(&operation)),
                Matching::SameRequest => request
                    .is_none_or(|request| u64_field(mark.event, "request_id") == Some(request)),
                Matching::Any => true,
            });
            let Some(found) = found else {
                continue;
            };
            if stage.matching == Matching::Seq
                && let Some(found_pane) = str_field(found.event, "pane_id")
            {
                pane = Some(found_pane);
            }
            if stage.matching == Matching::InputRequest {
                request = u64_field(found.event, "request_id");
            }
            let at = if stage.name == "frame" {
                accepted.get(&seq).copied().unwrap_or(found.t_ns)
            } else {
                found.t_ns
            };
            fields.insert(format!("key_to_{}_us", stage.name), json!(micros(t0, at)));
            after = at;
        }
        if !fields.contains_key("key_to_frame_us")
            && let Some(at) = accepted.get(&seq)
        {
            fields.insert("key_to_frame_us".into(), json!(micros(t0, *at)));
        }
        out.push(Value::Object(fields));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(phase: &str, t_ns: u64, extra: &Value) -> Value {
        let mut value = json!({"phase": phase, "t_ns": t_ns});
        if let (Some(map), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
            map.extend(extra.clone());
        }
        value
    }

    #[test]
    fn joins_a_keystroke_across_processes_by_seq_pane_and_order() {
        let pane = json!({"pane_id": "p1"});
        let other = json!({"pane_id": "p2"});
        let events = vec![
            mark(
                "latency.key.input",
                1_000,
                &json!({"seq": 1, "t0_ns": 1_000}),
            ),
            mark("latency.key.attach_dequeue", 1_500, &json!({"seq": 1})),
            mark(
                "latency.key.socket_write",
                2_000,
                &json!({"seq": 1, "pane_id": "p1"}),
            ),
            mark(
                "latency.server.request_received",
                3_000,
                &json!({"operation": "pane-direct-input", "request_id": 7}),
            ),
            mark(
                "latency.server.request_started",
                3_100,
                &json!({"request_id": 6}),
            ),
            mark(
                "latency.server.request_started",
                3_200,
                &json!({"request_id": 7}),
            ),
            mark("latency.pane.input_resolved", 3_500, &pane),
            // Another pane's activity never counts for this key.
            mark("latency.pane.pty_written", 3_600, &other),
            mark("latency.pane.pty_written", 4_000, &pane),
            mark("latency.pane.pty_read", 3_900, &pane),
            mark("latency.pane.pty_read", 5_000, &pane),
            mark("latency.pane.frame_built", 6_000, &pane),
            mark(
                "latency.server.frame_written",
                6_500,
                &json!({"lane": "bulk"}),
            ),
            mark("latency.attach.frame_received", 7_000, &pane),
            mark("latency.attach.frame_applied", 7_500, &pane),
            mark("latency.attach.published", 8_000, &json!({})),
            mark("latency.key.accepted", 8_100, &json!({"seq": 1})),
            mark("latency.bterm.output_received", 9_000, &json!({})),
            mark("latency.bterm.presented", 10_000, &json!({})),
        ];
        let derived = derive(&events, "plain");
        assert_eq!(derived.len(), 1);
        let key = &derived[0];
        assert_eq!(key["scenario"], "plain");
        assert_eq!(key["key_to_attach_dequeue_us"], 0.5);
        assert_eq!(key["key_to_socket_write_us"], 1.0);
        assert_eq!(key["key_to_server_received_us"], 2.0);
        assert_eq!(key["key_to_lane_admit_us"], 2.2);
        assert_eq!(key["key_to_input_resolved_us"], 2.5);
        assert_eq!(key["key_to_pty_write_us"], 3.0);
        assert_eq!(key["key_to_pty_read_us"], 4.0);
        assert_eq!(key["key_to_frame_built_us"], 5.0);
        assert_eq!(key["key_to_frame_written_us"], 5.5);
        assert_eq!(key["key_to_frame_received_us"], 6.0);
        assert_eq!(key["key_to_frame_applied_us"], 6.5);
        // The exact acceptance wins over the first publish.
        assert_eq!(key["key_to_frame_us"], 7.1);
        assert_eq!(key["key_to_output_received_us"], 8.0);
        assert_eq!(key["key_to_present_us"], 9.0);
        assert!(key.get("key_to_surface_acquired_us").is_none());
    }

    #[test]
    fn each_key_gets_its_own_stages() {
        let pane = json!({"pane_id": "p1"});
        let events = vec![
            mark("latency.key.input", 100, &json!({"seq": 1, "t0_ns": 100})),
            mark(
                "latency.key.socket_write",
                110,
                &json!({"seq": 1, "pane_id": "p1"}),
            ),
            mark("latency.pane.pty_written", 150, &pane),
            mark(
                "latency.key.input",
                1_000,
                &json!({"seq": 2, "t0_ns": 1_000}),
            ),
            mark(
                "latency.key.socket_write",
                1_020,
                &json!({"seq": 2, "pane_id": "p1"}),
            ),
            mark("latency.pane.pty_written", 1_100, &pane),
        ];
        let derived = derive(&events, "plain");
        assert_eq!(derived.len(), 2);
        assert_eq!(derived[0]["key_to_pty_write_us"], 0.05);
        assert_eq!(derived[1]["key_to_pty_write_us"], 0.1);
    }

    #[test]
    fn no_keys_no_events() {
        assert!(derive(&[json!({"phase": "latency.pane.pty_read", "t_ns": 1})], "x").is_empty());
    }
}
