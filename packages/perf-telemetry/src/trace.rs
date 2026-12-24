//! Latency traces: timestamped stage marks of one unit of work (a keystroke, say) as it
//! crosses threads and processes, on [`PhaseChannel::Latency`] (`BMUX_LATENCY_TRACE`).
//!
//! Every mark is a phase event `{"phase": "latency.<stage>", "t_ns": ..., ...}` whose
//! `t_ns` comes from [`clock_ns`], a clock that reads the same in every process of one
//! machine, so marks written by a window, an attach client and a server can be ordered
//! against each other. A trace that starts somewhere ([`KeyTrace`]) carries its `seq` to
//! the stages that know it; stages further on (a server reading a pane's program's output,
//! say) mark what they know (a pane id) and an analysis joins them by order and key.
//!
//! Marks are cheap when the channel is off: one cached flag check, no clock read, no
//! allocation. When it is on they are ordinary phase events: buffered with
//! `BMUX_PHASE_TIMING_MODE=buffered`, written to stderr otherwise.

use std::sync::OnceLock;
// simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
use std::sync::atomic::{AtomicU64, Ordering};
// simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::PhaseChannel;

/// The clock's reference: this process's monotonic clock at one instant, and the
/// system (wall) clock read at the same instant.
// simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
static ANCHOR: OnceLock<(Instant, u64)> = OnceLock::new();
// simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
static NEXT_KEY_SEQ: AtomicU64 = AtomicU64::new(1);

/// Whether latency marks are recorded (the `BMUX_LATENCY_TRACE` variable is set).
#[must_use]
pub fn enabled() -> bool {
    PhaseChannel::Latency.enabled()
}

/// Nanoseconds on a clock shared by every process of this machine.
///
/// Monotonic within a process (it advances with [`Instant`]) and comparable across
/// processes: each process anchors its monotonic clock to the system clock once, on first
/// use. Two processes' readings differ by how the system clock moved against the
/// monotonic one between their anchors: nothing, unless the system clock was stepped
/// (set, or a leap second) in between. Slewing (NTP's frequency correction) moves both
/// clocks alike on Linux. Not a wall-clock time to show anyone.
#[must_use]
pub fn clock_ns() -> u64 {
    let (instant, wall_ns) = *ANCHOR.get_or_init(|| {
        let instant = Instant::now();
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
            });
        (instant, wall)
    });
    wall_ns.saturating_add(u64::try_from(instant.elapsed().as_nanos()).unwrap_or(u64::MAX))
}

/// One keystroke being traced: its sequence number in this process and when it arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyTrace {
    pub seq: u64,
    pub t0_ns: u64,
}

impl KeyTrace {
    /// Mark `stage` of this keystroke now, with `fields` added (see [`mark`]).
    pub fn mark(self, stage: &str, fields: impl FnOnce(&mut Map<String, Value>)) {
        mark(stage, |map| {
            map.insert("seq".into(), self.seq.into());
            map.insert("t0_ns".into(), self.t0_ns.into());
            fields(map);
        });
    }
}

/// Start tracing a keystroke that just arrived, marking `latency.key.input`; `None`
/// (and nothing recorded) when tracing is off.
#[must_use]
pub fn begin_key(fields: impl FnOnce(&mut Map<String, Value>)) -> Option<KeyTrace> {
    if !enabled() {
        return None;
    }
    let trace = KeyTrace {
        seq: NEXT_KEY_SEQ.fetch_add(1, Ordering::Relaxed),
        t0_ns: clock_ns(),
    };
    write_mark("key.input", trace.t0_ns, |map| {
        map.insert("seq".into(), trace.seq.into());
        map.insert("t0_ns".into(), trace.t0_ns.into());
        fields(map);
    });
    Some(trace)
}

/// Mark `latency.<stage>` now. `fields` runs only when tracing is on.
pub fn mark(stage: &str, fields: impl FnOnce(&mut Map<String, Value>)) {
    if !enabled() {
        return;
    }
    write_mark(stage, clock_ns(), fields);
}

/// Mark `latency.<stage>` at `t_ns` (a [`clock_ns`] reading taken earlier).
pub fn mark_at(stage: &str, t_ns: u64, fields: impl FnOnce(&mut Map<String, Value>)) {
    if !enabled() {
        return;
    }
    write_mark(stage, t_ns, fields);
}

fn write_mark(stage: &str, t_ns: u64, fields: impl FnOnce(&mut Map<String, Value>)) {
    let mut map = Map::new();
    map.insert("phase".into(), Value::String(format!("latency.{stage}")));
    map.insert("t_ns".into(), t_ns.into());
    fields(&mut map);
    crate::emit_enabled(PhaseChannel::Latency, &Value::Object(map));
}

/// A slot holding at most one [`KeyTrace`] between two points of one flow, such as an
/// input queue's dequeue and the write that sends that input on. Lock-free; `const`
/// so it can be a `static`. Only the latest trace is kept.
#[derive(Debug, Default)]
pub struct KeyTraceSlot {
    seq: AtomicU64,
    t0_ns: AtomicU64,
}

impl KeyTraceSlot {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            t0_ns: AtomicU64::new(0),
        }
    }

    /// Hold `trace` (replacing what was held); `None` clears the slot.
    pub fn set(&self, trace: Option<KeyTrace>) {
        let (seq, t0_ns) = trace.map_or((0, 0), |trace| (trace.seq, trace.t0_ns));
        // Clear first so a concurrent `take` never pairs one trace's seq with another's t0.
        self.seq.store(0, Ordering::Release);
        self.t0_ns.store(t0_ns, Ordering::Release);
        self.seq.store(seq, Ordering::Release);
    }

    /// Take the held trace, leaving the slot empty.
    pub fn take(&self) -> Option<KeyTrace> {
        let seq = self.seq.swap(0, Ordering::AcqRel);
        (seq != 0).then(|| KeyTrace {
            seq,
            t0_ns: self.t0_ns.load(Ordering::Acquire),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_is_monotonic_and_near_the_system_clock() {
        let first = clock_ns();
        let second = clock_ns();
        assert!(second >= first);
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let wall = u64::try_from(wall).unwrap();
        // Same clock family: within a second of each other, whatever the load.
        assert!(wall.abs_diff(second) < 1_000_000_000);
    }

    #[test]
    fn slot_holds_the_latest_trace_once() {
        let slot = KeyTraceSlot::new();
        assert_eq!(slot.take(), None);
        slot.set(Some(KeyTrace { seq: 3, t0_ns: 10 }));
        slot.set(Some(KeyTrace { seq: 4, t0_ns: 20 }));
        assert_eq!(slot.take(), Some(KeyTrace { seq: 4, t0_ns: 20 }));
        assert_eq!(slot.take(), None);
        slot.set(Some(KeyTrace { seq: 5, t0_ns: 30 }));
        slot.set(None);
        assert_eq!(slot.take(), None);
    }

    #[test]
    fn marks_and_traces_are_inert_when_disabled() {
        if enabled() {
            return;
        }
        let mut built = false;
        mark("test.stage", |_| built = true);
        assert!(!built);
        assert_eq!(begin_key(|_| {}), None);
    }
}
