//! How long the GPU works on the passes of frames.

use crate::{GpuContext, ReadbackRing, Ticket};
use bmux_render_policy::GraphicsApi;
use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const TICK: u64 = std::mem::size_of::<u64>() as u64;
/// Frames whose times may be under way at once; those beyond go untimed.
const FRAMES: usize = 6;

/// When a pass began and ended, on the GPU's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    /// The tick it began at.
    pub from: u64,
    /// The tick it ended at, never before [`Self::from`].
    pub to: u64,
}

impl Span {
    /// `None` when the timestamps do not say how long it took: one was not written (0), failed
    /// (all ones on Metal), or the clock ran backwards, as some drivers' do at times.
    fn new([from, to]: [u64; 2]) -> Option<Self> {
        (from != 0 && to != u64::MAX && from <= to).then_some(Self { from, to })
    }

    /// Ticks it took.
    #[must_use]
    pub const fn ticks(self) -> u64 {
        self.to - self.from
    }
}

/// What the timestamps of one frame are written to, and come back through. A frame has it alone
/// until its times are read, so they cannot be another's.
struct Lane {
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    ring: ReadbackRing<1>,
}

enum Stage {
    /// The encoder is not submitted. With the ticket of the copy, if it holds one.
    Recorded(Option<Ticket>),
    /// The GPU draws it, and says so here once it is done.
    Drawing(Arc<AtomicBool>),
    /// Its timestamps are being copied.
    Returning(Ticket),
}

struct Frame<T> {
    lane: Lane,
    about: T,
    spans: u32,
    stage: Stage,
}

/// Timestamps around the passes of frames, read some frames later and without waiting.
///
/// Query `2 * n` is written where span `n` begins and `2 * n + 1` where it ends. For each frame:
/// [`Self::queries`] for its passes, [`Self::finish`] after the last, and [`Self::submitted`].
/// [`Self::take`] then gives the times once they are there, with what the caller said the frame
/// was about.
///
/// On most APIs a frame's own encoder copies its timestamps. Metal does not order that copy after
/// the passes that write them (Dawn and `WebKit` work around the same): it finds nothing, or what
/// an earlier frame left. There they are copied once the frame is known to be done, by a
/// submission of their own, and are known about a frame later.
pub struct PassTimes<T> {
    context: GpuContext,
    label: &'static str,
    /// The most spans of a frame.
    spans: u32,
    /// Whether timestamps are copied only once their frame is done.
    after: bool,
    /// For the frame being recorded.
    current: Option<Lane>,
    spare: Vec<Lane>,
    /// Oldest first.
    frames: VecDeque<Frame<T>>,
}

impl<T> fmt::Debug for PassTimes<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PassTimes")
            .field("label", &self.label)
            .field("under_way", &self.frames.len())
            .finish_non_exhaustive()
    }
}

impl<T> PassTimes<T> {
    /// Times up to `spans` passes of each frame. `None` where the GPU cannot time its work.
    #[must_use]
    pub fn new(context: &GpuContext, label: &'static str, spans: u32) -> Option<Self> {
        context.granted().timestamps.then(|| Self {
            context: context.clone(),
            label,
            spans,
            after: context.info().api == GraphicsApi::Metal,
            current: None,
            spare: Vec::new(),
            frames: VecDeque::new(),
        })
    }

    /// Nanoseconds per tick.
    #[must_use]
    pub fn period(&self) -> f64 {
        f64::from(self.context.queue().get_timestamp_period())
    }

    /// The queries of the frame being recorded. `None` while the times of too many are under way:
    /// this one's will not be known.
    pub fn queries(&mut self) -> Option<&wgpu::QuerySet> {
        if self.current.is_none() && self.frames.len() < FRAMES {
            let lane = self.spare.pop().unwrap_or_else(|| self.lane());
            self.current = Some(lane);
        }
        self.current.as_ref().map(|lane| &lane.queries)
    }

    fn lane(&self) -> Lane {
        let device = self.context.device();
        Lane {
            queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some(self.label),
                ty: wgpu::QueryType::Timestamp,
                count: self.spans * 2,
            }),
            resolved: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(self.label),
                size: u64::from(self.spans) * 2 * TICK,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            }),
            ring: ReadbackRing::new(&self.context, self.label),
        }
    }

    /// After the last pass of a frame, which wrote the queries of its first `spans` spans.
    pub fn finish(&mut self, encoder: &mut wgpu::CommandEncoder, spans: u32, about: T) {
        if spans == 0 {
            return;
        }
        let Some(mut lane) = self.current.take() else {
            return;
        };
        let copy = if self.after {
            None
        } else {
            lane.copy(encoder, spans)
        };
        self.frames.push_back(Frame {
            lane,
            about,
            spans,
            stage: Stage::Recorded(copy),
        });
    }

    /// What was recorded since the last call was submitted, just now.
    pub fn submitted(&mut self, submission: &wgpu::SubmissionIndex) {
        let mut done = None;
        for frame in &mut self.frames {
            let Stage::Recorded(copy) = &mut frame.stage else {
                continue;
            };
            frame.stage = if let Some(ticket) = copy.take() {
                frame.lane.ring.submitted(&ticket, submission.clone());
                Stage::Returning(ticket)
            } else {
                let done = done.get_or_insert_with(|| {
                    let done = Arc::new(AtomicBool::new(false));
                    let said = Arc::clone(&done);
                    self.context
                        .queue()
                        .on_submitted_work_done(move || said.store(true, Ordering::Release));
                    done
                });
                Stage::Drawing(Arc::clone(done))
            };
        }
    }

    /// Forgets what was recorded and never submitted.
    pub fn forget_recorded(&mut self) {
        let (recorded, kept) = std::mem::take(&mut self.frames)
            .into_iter()
            .partition(|frame| matches!(frame.stage, Stage::Recorded(_)));
        self.frames = kept;
        // Not used again: their encoders may hold them yet.
        drop::<VecDeque<_>>(recorded);
    }

    /// Whether times are still to come.
    #[must_use]
    pub fn waits(&self) -> bool {
        !self.frames.is_empty()
    }

    /// Looks how far the GPU is, and has the timestamps copied of the frames it is done with.
    /// Does not wait.
    pub fn poll(&mut self) {
        if self.frames.is_empty() {
            return;
        }
        let _ = self.context.device().poll(wgpu::PollType::Poll);
        if self.context.is_lost() {
            self.frames.clear();
            return;
        }
        let mut encoder = None;
        let mut copied = Vec::new();
        for frame in &mut self.frames {
            let Stage::Drawing(done) = &frame.stage else {
                continue;
            };
            if !done.load(Ordering::Acquire) {
                break;
            }
            let encoder = encoder.get_or_insert_with(|| {
                self.context
                    .device()
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some(self.label),
                    })
            });
            // Its ring carries this frame alone, so there is room.
            if let Some(ticket) = frame.lane.copy(encoder, frame.spans) {
                copied.push((frame, ticket));
            }
        }
        if let Some(encoder) = encoder {
            let submission = self.context.queue().submit([encoder.finish()]);
            for (frame, ticket) in copied {
                frame.lane.ring.submitted(&ticket, submission.clone());
                frame.stage = Stage::Returning(ticket);
            }
        }
    }

    /// The times of the oldest frame, if they are there and `wanted` says so of what it is about;
    /// each frame's once. A span is `None` when it is not known how long it took.
    ///
    /// What is there is what [`Self::poll`] saw.
    pub fn take(&mut self, wanted: impl FnOnce(&T) -> bool) -> Option<(T, Vec<Option<Span>>)> {
        let there = self.frames.front().is_some_and(|frame| {
            matches!(&frame.stage, Stage::Returning(ticket) if frame.lane.ring.arrived(ticket))
                && wanted(&frame.about)
        });
        let mut frame = self.frames.pop_front_if(|_| there)?;
        let Stage::Returning(ticket) = frame.stage else {
            return None;
        };
        let spans = frame.lane.ring.take(ticket, |read| {
            let (ticks, _) = read.bytes[..read.row_bytes].as_chunks();
            let ticks: Vec<u64> = ticks.iter().copied().map(u64::from_ne_bytes).collect();
            let (spans, _) = ticks.as_chunks();
            spans.iter().copied().map(Span::new).collect()
        });
        let unknown = || vec![None; frame.spans as usize];
        let spans = if let Ok(Ok(spans)) = spans {
            self.spare.push(frame.lane);
            spans
        } else {
            unknown()
        };
        Some((frame.about, spans))
    }
}

impl Lane {
    /// Records copying the timestamps of `spans` spans.
    fn copy(&mut self, encoder: &mut wgpu::CommandEncoder, spans: u32) -> Option<Ticket> {
        encoder.resolve_query_set(&self.queries, 0..spans * 2, &self.resolved, 0);
        let bytes = u64::from(spans) * 2 * TICK;
        self.ring.copy_buffer(encoder, &self.resolved, 0, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::Span;

    #[test]
    fn a_span_is_known_only_from_two_timestamps_in_order() {
        assert_eq!(Span::new([5, 9]).map(Span::ticks), Some(4));
        assert_eq!(Span::new([5, 5]).map(Span::ticks), Some(0));
        for ticks in [[0, 9], [5, 0], [9, 5], [5, u64::MAX], [u64::MAX, u64::MAX]] {
            assert_eq!(Span::new(ticks), None, "{ticks:?}");
        }
    }
}
