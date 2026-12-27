//! Whether two recordings show the same.

use super::format_time;
use super::timeline::{PaneOutput, pane_outputs};
use bmux_recording_protocol::RecordingEventEnvelope;

type EventEnvelope = RecordingEventEnvelope<bmux_ipc::Event, bmux_ipc::ErrorCode>;

/// Bytes shown before and from a difference on.
const EXCERPT: (usize, usize) = (16, 32);

/// Where two recordings first differ.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Difference {
    /// Counting from one, in the order of the panes' first output.
    pub(crate) pane: usize,
    /// Bytes of the pane's output that are the same before it.
    pub(crate) offset: usize,
    /// Recorded time in each recording; `None` where the output had ended.
    pub(crate) time_ns: Option<u64>,
    pub(crate) other_time_ns: Option<u64>,
    pub(crate) output: String,
    pub(crate) other_output: String,
}

impl std::fmt::Display for Difference {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let side = |time: Option<u64>, output: &str| {
            time.map_or_else(
                || format!("no more output after \"{output}\""),
                |time| format!("\"{output}\" at {}", format_time(time)),
            )
        };
        write!(
            formatter,
            "pane {} differs after {} equal bytes: {}, other recording {}",
            self.pane,
            self.offset,
            side(self.time_ns, &self.output),
            side(self.other_time_ns, &self.other_output),
        )
    }
}

pub(crate) struct Comparison {
    pub(crate) output_len: usize,
    pub(crate) other_output_len: usize,
    pub(crate) difference: Option<Difference>,
}

/// One pane's output as a whole: how it was split into events and when each was
/// recorded differs from run to run.
#[derive(Default)]
struct Joined {
    bytes: Vec<u8>,
    /// Where each event's bytes begin, and its time.
    marks: Vec<(usize, u64)>,
}

impl Joined {
    fn new(pane: &PaneOutput<'_>, origin: u64) -> Self {
        let mut joined = Self::default();
        for (ns, data) in &pane.output {
            joined.marks.push((joined.bytes.len(), ns - origin));
            joined.bytes.extend_from_slice(data);
        }
        joined
    }

    fn time_at(&self, offset: usize) -> Option<u64> {
        if offset >= self.bytes.len() {
            return None;
        }
        let after = self.marks.partition_point(|(start, _)| *start <= offset);
        after.checked_sub(1).map(|mark| self.marks[mark].1)
    }

    fn excerpt(&self, offset: usize) -> String {
        let start = offset.saturating_sub(EXCERPT.0);
        let end = (offset + EXCERPT.1).min(self.bytes.len());
        String::from_utf8_lossy(&self.bytes[start..end])
            .escape_debug()
            .to_string()
    }
}

fn joined_panes(events: &[EventEnvelope]) -> Vec<Joined> {
    let origin = events.iter().map(|event| event.mono_ns).min().unwrap_or(0);
    pane_outputs(events)
        .iter()
        .map(|pane| Joined::new(pane, origin))
        .collect()
}

/// Compare what the panes of two recordings wrote, paired in the order of their
/// first output. Times, ids, sequence numbers and how output was split into
/// events are not compared: they differ between any two recordings.
pub(crate) fn compare_output(events: &[EventEnvelope], other: &[EventEnvelope]) -> Comparison {
    let panes = joined_panes(events);
    let others = joined_panes(other);
    let none = Joined::default();
    let difference = (0..panes.len().max(others.len()))
        .filter_map(|index| {
            let pane = panes.get(index).unwrap_or(&none);
            let other = others.get(index).unwrap_or(&none);
            let offset = pane
                .bytes
                .iter()
                .zip(&other.bytes)
                .position(|(left, right)| left != right)
                .unwrap_or_else(|| pane.bytes.len().min(other.bytes.len()));
            (offset < pane.bytes.len().max(other.bytes.len())).then(|| Difference {
                pane: index + 1,
                offset,
                time_ns: pane.time_at(offset),
                other_time_ns: other.time_at(offset),
                output: pane.excerpt(offset),
                other_output: other.excerpt(offset),
            })
        })
        .min_by_key(|difference| {
            difference
                .time_ns
                .into_iter()
                .chain(difference.other_time_ns)
                .min()
        });
    let length = |panes: &[Joined]| panes.iter().map(|pane| pane.bytes.len()).sum();
    Comparison {
        output_len: length(&panes),
        other_output_len: length(&others),
        difference,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_recording_protocol::{RecordingEventKind, RecordingPayload};
    use switchy_uuid::Uuid;

    /// A recording of its own: other ids, times, sequence numbers and wall clock.
    fn recording(start: u64, output: &[(usize, u64, &str)]) -> Vec<EventEnvelope> {
        let panes = [Uuid::new_v4(), Uuid::new_v4()];
        let session = Some(Uuid::new_v4());
        output
            .iter()
            .enumerate()
            .map(|(seq, (pane, ms, data))| EventEnvelope {
                seq: start + seq as u64,
                mono_ns: start + ms * 1_000_000,
                wall_epoch_ms: start + ms,
                session_id: session,
                pane_id: Some(panes[*pane]),
                client_id: None,
                kind: RecordingEventKind::PaneOutputRaw,
                payload: RecordingPayload::Bytes {
                    data: data.as_bytes().to_vec(),
                },
            })
            .collect()
    }

    #[test]
    fn separate_recordings_of_the_same_output_match() {
        let one = recording(5, &[(0, 0, "hello "), (1, 3, "side"), (0, 9, "world")]);
        let two = recording(900, &[(0, 0, "hel"), (0, 4, "lo world"), (1, 5, "side")]);
        let compared = compare_output(&one, &two);
        assert_eq!(compared.difference, None);
        assert_eq!((compared.output_len, compared.other_output_len), (15, 15));
    }

    #[test]
    fn the_earliest_difference_is_named_with_its_times() {
        let one = recording(5, &[(0, 0, "same"), (1, 10, "b1"), (0, 2500, "late")]);
        let two = recording(7, &[(0, 0, "same"), (1, 12, "b2"), (0, 2600, "LATE")]);
        let difference = compare_output(&one, &two).difference.unwrap();
        assert_eq!((difference.pane, difference.offset), (2, 1));
        assert_eq!(difference.time_ns, Some(10_000_000));
        assert_eq!(difference.other_time_ns, Some(12_000_000));
        assert_eq!(
            difference.to_string(),
            "pane 2 differs after 1 equal bytes: \"b1\" at 0:00.010, \
             other recording \"b2\" at 0:00.012"
        );
    }

    #[test]
    fn output_that_ends_early_and_a_missing_pane_are_differences() {
        let one = recording(0, &[(0, 0, "ab"), (0, 40, "cd")]);
        let two = recording(0, &[(0, 0, "ab")]);
        let difference = compare_output(&one, &two).difference.unwrap();
        assert_eq!(
            (difference.time_ns, difference.other_time_ns),
            (Some(40_000_000), None)
        );
        let three = recording(0, &[(0, 0, "ab"), (1, 1, "x")]);
        let difference = compare_output(&two, &three).difference.unwrap();
        assert_eq!((difference.pane, difference.time_ns), (2, None));
    }
}
