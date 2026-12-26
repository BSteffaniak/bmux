//! Keystroke latency from latency traces (`bmux_perf_telemetry::trace`).
//!
//! The marks of one keystroke come from several processes: the window or test that
//! admitted the key (`latency.key.*`, carrying the key's `seq`), the server
//! (`latency.server.*`), the pane runtime (`latency.pane.*`, carrying the pane id), the
//! attach client (`latency.attach.*`) and the native window (`latency.bterm.*`). Every
//! mark has `t_ns` on one machine-wide clock. A keystroke's stages are joined in order:
//! each stage is the first mark of its kind, at or after the previous stage, that matches
//! what the keystroke is known by (its `seq` for key marks, the pane its input was
//! written to for pane and attach-frame marks). The exceptions are marks made after the next
//! stage may have begun elsewhere (`overtaken`): the server can receive a key before the
//! client marks its write as returned, start it before it is marked as received, and read a
//! program's echo before the write of the key is marked. The stage after one of these follows
//! the stage before it. Keys are expected one at a time (each
//! waits for its echo), as the echo benchmarks send them; overlapping keystrokes can be
//! credited with one another's frames.
//!
//! Whoever sends the keys may mark when it sent each (`latency.key.sent`). A key waits in the
//! system's queue while the window's thread is busy, which no mark of the window's shows, so
//! keystrokes are then timed from there, and `key_to_input_us` is that wait.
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
    /// The same server request as the previous `InputRequest` stage (`request_id`, which
    /// other connections use too, so its input route as well).
    SameRequest,
    /// Any mark of the phase (process-wide; frames are not per pane there).
    Any,
}

/// The input route the key is written through.
const INPUT_OPERATIONS: [&str; 2] = ["pane-direct-input", "attach-input"];

fn is_input(event: &Value) -> bool {
    str_field(event, "operation").is_some_and(|operation| INPUT_OPERATIONS.contains(&operation))
}

/// Whether the stage after `stage` may be marked before it: it is marked once a write returned
/// or a request was taken in, while another thread goes on with it.
fn overtaken(stage: &Stage) -> bool {
    ["socket_write", "server_received", "pty_write"].contains(&stage.name)
}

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
///
/// Times count from `latency.key.sent` where there are such marks, one for every key; a key
/// sent with `setup` is left out.
///
/// # Errors
/// The keys sent are not the keys that arrived, so which is which is unknown.
pub fn derive(events: &[Value], scenario: &str) -> Result<Vec<Value>, String> {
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
        return Ok(Vec::new());
    };
    let sent = by_phase.get("latency.key.sent");
    if let Some(sent) = sent
        && (sent.len() != keys.len()
            || sent
                .iter()
                .zip(keys)
                .any(|(sent, key)| sent.t_ns > key.t_ns))
    {
        return Err(format!(
            "{} keys sent, {} arrived: they cannot be matched",
            sent.len(),
            keys.len()
        ));
    }
    let mut out = Vec::new();
    for (index, key) in keys.iter().enumerate() {
        let Some(seq) = u64_field(key.event, "seq") else {
            continue;
        };
        let arrived = u64_field(key.event, "t0_ns").unwrap_or(key.t_ns);
        // Keys arrive in the order they were sent.
        let sent = sent.map(|sent| &sent[index]);
        if sent.is_some_and(|sent| sent.event.get("setup") == Some(&json!(true))) {
            continue;
        }
        let t0 = sent.map_or(arrived, |sent| sent.t_ns);
        let mut fields = Map::new();
        fields.insert("phase".into(), json!("key_latency"));
        fields.insert("scenario".into(), json!(scenario));
        fields.insert("seq".into(), json!(seq));
        if sent.is_some() {
            fields.insert("key_to_input_us".into(), json!(micros(t0, arrived)));
        }
        let mut after = arrived;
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
                Matching::InputRequest => is_input(mark.event),
                Matching::SameRequest => {
                    (mark.event.get("operation").is_none() || is_input(mark.event))
                        && request.is_none_or(|request| {
                            u64_field(mark.event, "request_id") == Some(request)
                        })
                }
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
            if !overtaken(stage) {
                after = at;
            }
        }
        if !fields.contains_key("key_to_frame_us")
            && let Some(at) = accepted.get(&seq)
        {
            fields.insert("key_to_frame_us".into(), json!(micros(t0, *at)));
        }
        out.push(Value::Object(fields));
    }
    Ok(out)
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
            // Read before the input reached the pane: not its echo.
            mark("latency.pane.pty_read", 3_400, &pane),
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
        let derived = derive(&events, "plain").unwrap();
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
    fn an_echo_read_before_its_write_returned_is_the_keys_own() {
        let pane = json!({"pane_id": "p1"});
        let events = vec![
            mark("latency.key.input", 100, &json!({"seq": 1})),
            mark("latency.pane.input_resolved", 200, &pane),
            mark("latency.pane.pty_read", 290, &pane),
            mark("latency.pane.pty_written", 300, &pane),
            mark("latency.pane.pty_read", 9_000, &pane),
        ];
        let derived = derive(&events, "plain").unwrap();
        assert_eq!(derived[0]["key_to_pty_write_us"], 0.2);
        assert_eq!(derived[0]["key_to_pty_read_us"], 0.19);
    }

    #[test]
    fn a_request_marked_out_of_order_is_the_keys_own() {
        let request = |stage: &str, t, id: u64, operation: &str| {
            mark(
                &format!("latency.server.request_{stage}"),
                t,
                &json!({"request_id": id, "operation": operation}),
            )
        };
        let events = vec![
            mark("latency.key.input", 100, &json!({"seq": 1})),
            mark("latency.key.attach_dequeue", 200, &json!({"seq": 1})),
            // Another connection's request of the same number.
            request("started", 250, 7, "status"),
            // Started, then received, then written, as the threads came to mark it.
            request("started", 290, 7, "pane-direct-input"),
            request("received", 300, 7, "pane-direct-input"),
            mark("latency.key.socket_write", 400, &json!({"seq": 1})),
            // The next key's, and another connection's.
            request("received", 9_000, 8, "pane-direct-input"),
            request("started", 9_100, 8, "pane-direct-input"),
            request("started", 9_200, 7, "status"),
        ];
        let derived = derive(&events, "plain").unwrap();
        assert_eq!(derived[0]["key_to_socket_write_us"], 0.3);
        assert_eq!(derived[0]["key_to_server_received_us"], 0.2);
        assert_eq!(derived[0]["key_to_lane_admit_us"], 0.19);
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
        let derived = derive(&events, "plain").unwrap();
        assert_eq!(derived.len(), 2);
        assert_eq!(derived[0]["key_to_pty_write_us"], 0.05);
        assert_eq!(derived[1]["key_to_pty_write_us"], 0.1);
    }

    #[test]
    fn no_keys_no_events() {
        let events = [json!({"phase": "latency.pane.pty_read", "t_ns": 1})];
        assert_eq!(derive(&events, "x"), Ok(Vec::new()));
    }

    #[test]
    fn a_sent_key_is_timed_from_its_sending() {
        let input = |seq: u64, t: u64| mark("latency.key.input", t, &json!({"seq": seq}));
        let dequeue = |seq: u64, t| mark("latency.key.attach_dequeue", t, &json!({"seq": seq}));
        let present = |t| mark("latency.bterm.presented", t, &json!({}));
        let mut events = vec![
            mark("latency.key.sent", 1_000, &json!({"setup": true})),
            input(1, 2_000),
            // Two wait together for the window's thread.
            mark("latency.key.sent", 10_000, &json!({})),
            mark("latency.key.sent", 20_000, &json!({})),
            // A frame shown meanwhile answers neither.
            present(25_000),
            input(2, 30_000),
            dequeue(2, 31_000),
            input(3, 32_000),
            dequeue(3, 33_000),
            present(40_000),
        ];
        let derived = derive(&events, "x").unwrap();
        assert_eq!(derived.len(), 2, "the setup key is left out");
        for (key, seq, input, dequeue, shown) in [
            (&derived[0], 2, 20.0, 21.0, 30.0),
            (&derived[1], 3, 12.0, 13.0, 20.0),
        ] {
            assert_eq!(key["seq"], seq);
            assert_eq!(key["key_to_input_us"], input);
            assert_eq!(key["key_to_attach_dequeue_us"], dequeue);
            assert_eq!(key["key_to_present_us"], shown);
        }
        // One lost: no telling which.
        events.remove(5);
        assert!(derive(&events, "x").is_err());
    }
}
