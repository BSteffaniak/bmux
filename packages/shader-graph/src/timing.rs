//! How long the GPU works on each pass of each effect, and which effects take too long.

use std::collections::{HashMap, VecDeque};

use bmux_gpu::{GpuContext, ReadbackRing, Ticket};

use crate::EffectKey;

/// Passes beyond these in one frame go untimed.
const MAX_PASSES: u32 = 128;
const TICK: u64 = size_of::<u64>() as u64;
/// Frames whose times may be under way.
const FRAMES: usize = 3;
/// Weight of a new time in the average that is shown.
const FRESH: f32 = 0.1;

/// How much GPU time an effect may take.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Budget {
    /// Milliseconds a frame.
    pub ms: f32,
    /// Frames in a row that may take longer.
    pub frames: u32,
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Cost {
    /// Average milliseconds of each pass; 0 for one that never ran.
    passes: Vec<f32>,
    /// Frames in a row over the budget.
    over: u32,
}

type Timed = Vec<(EffectKey, usize)>;

/// What effects cost, apart from how it is measured.
#[derive(Default)]
pub struct Costs {
    effects: HashMap<EffectKey, Cost>,
    pub budget: Option<Budget>,
    /// Milliseconds of all passes of the frame taken in last.
    pub last: f32,
    /// Whether that is known.
    pub measured: bool,
}

impl Costs {
    /// Takes in one frame's times.
    fn add(&mut self, timed: &[(EffectKey, usize)], ms: &[f32]) {
        self.last = ms.iter().sum();
        self.measured = true;
        let mut sums: Vec<(EffectKey, f32)> = Vec::new();
        for ((key, pass), ms) in timed.iter().zip(ms) {
            let cost = self.effects.entry(*key).or_default();
            if cost.passes.len() <= *pass {
                cost.passes.resize(pass + 1, 0.0);
            }
            let average = &mut cost.passes[*pass];
            *average = if *average > 0.0 {
                (ms - *average).mul_add(FRESH, *average)
            } else {
                *ms
            };
            match sums.iter_mut().find(|(one, _)| one == key) {
                Some((_, sum)) => *sum += ms,
                None => sums.push((*key, *ms)),
            }
        }
        for (key, sum) in sums {
            if let (Some(cost), Some(budget)) = (self.effects.get_mut(&key), self.budget) {
                cost.over = if sum > budget.ms { cost.over + 1 } else { 0 };
            }
        }
    }

    /// Average milliseconds of each pass of an effect, once known.
    pub fn of(&self, key: EffectKey) -> Option<&[f32]> {
        self.effects.get(&key).map(|cost| cost.passes.as_slice())
    }

    /// The effects that were over the budget for too many frames in a row.
    pub fn exceeded(&self) -> impl Iterator<Item = EffectKey> + '_ {
        self.budget.into_iter().flat_map(|budget| {
            self.effects
                .iter()
                .filter(move |(_, cost)| cost.over >= budget.frames.max(1))
                .map(|(key, _)| *key)
        })
    }

    pub fn retain(&mut self, keep: impl Fn(&EffectKey) -> bool) {
        self.effects.retain(|key, _| keep(key));
    }
}

/// Timestamps around passes, read a few frames later without waiting.
pub struct Timing {
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    ring: ReadbackRing<FRAMES>,
    /// The passes of the frame being recorded.
    passes: Timed,
    /// Its copy, until it is submitted.
    recorded: Option<(Ticket, Timed)>,
    under_way: VecDeque<(Ticket, Timed)>,
    /// Milliseconds per tick.
    period: f32,
}

impl Timing {
    /// `None` where the GPU cannot time its work.
    pub fn new(context: &GpuContext) -> Option<Self> {
        if !context.granted().timestamps {
            return None;
        }
        let device = context.device();
        Some(Self {
            queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("shader times"),
                ty: wgpu::QueryType::Timestamp,
                count: MAX_PASSES * 2,
            }),
            resolved: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("shader times"),
                size: u64::from(MAX_PASSES) * 2 * TICK,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            }),
            ring: ReadbackRing::new(context, "shader times"),
            passes: Vec::new(),
            recorded: None,
            under_way: VecDeque::new(),
            period: context.queue().get_timestamp_period() * 1.0e-6,
        })
    }

    /// Starts a frame.
    pub fn begin(&mut self, costs: &mut Costs) {
        self.passes.clear();
        if let Some((ticket, _)) = self.recorded.take() {
            self.ring.discard(ticket);
        }
        self.collect(costs);
    }

    /// Takes in the times that have arrived.
    pub fn collect(&mut self, costs: &mut Costs) {
        while let Some((ticket, timed)) = self.under_way.pop_front() {
            let period = self.period;
            let read = self.ring.take(ticket, |read| {
                let ticks: Vec<u64> = read
                    .rows()
                    .flat_map(|row| row.as_chunks().0)
                    .map(|bytes| u64::from_ne_bytes(*bytes))
                    .collect();
                ticks
                    .as_chunks()
                    .0
                    .iter()
                    .map(|[from, to]| milliseconds(*from, *to, period))
                    .collect::<Vec<_>>()
            });
            match read {
                Ok(Ok(ms)) => costs.add(&timed, &ms),
                Ok(Err(ticket)) => {
                    self.under_way.push_front((ticket, timed));
                    return;
                }
                // Lost with the device.
                Err(_) => {}
            }
        }
    }

    /// Whether times are still to come.
    pub fn waits(&self) -> bool {
        !self.under_way.is_empty()
    }

    /// Times the next render pass.
    pub fn pass(
        &mut self,
        key: EffectKey,
        pass: usize,
    ) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        let start = u32::try_from(self.passes.len()).ok()? * 2;
        if start >= MAX_PASSES * 2 {
            return None;
        }
        self.passes.push((key, pass));
        Some(wgpu::RenderPassTimestampWrites {
            query_set: &self.queries,
            beginning_of_pass_write_index: Some(start),
            end_of_pass_write_index: Some(start + 1),
        })
    }

    /// Records bringing the frame's times back, after its last pass.
    pub fn finish(&mut self, encoder: &mut wgpu::CommandEncoder) {
        let Ok(count) = u32::try_from(self.passes.len() * 2) else {
            return;
        };
        if count == 0 {
            return;
        }
        encoder.resolve_query_set(&self.queries, 0..count, &self.resolved, 0);
        let copy = self
            .ring
            .copy_buffer(encoder, &self.resolved, 0, u64::from(count) * TICK);
        // With every buffer under way, this frame's times are not known.
        self.recorded = copy.map(|ticket| (ticket, std::mem::take(&mut self.passes)));
    }

    pub fn submitted(&mut self, submission: &wgpu::SubmissionIndex) {
        if let Some((ticket, timed)) = self.recorded.take() {
            self.ring.submitted(&ticket, submission.clone());
            self.under_way.push_back((ticket, timed));
        }
    }
}

/// Some drivers' clocks run backwards at times: no time, not a huge one.
#[allow(clippy::cast_precision_loss)] // Frames are far shorter than 2^24 ticks matter for.
fn milliseconds(from: u64, to: u64, period: f32) -> f32 {
    to.saturating_sub(from) as f32 * period
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_effect_is_over_budget_only_after_enough_frames_in_a_row() {
        let key = EffectKey {
            pane: None,
            effect: 1,
        };
        let timed = [(key, 0), (key, 2)];
        let mut costs = Costs {
            budget: Some(Budget { ms: 4.0, frames: 3 }),
            ..Costs::default()
        };
        for ms in [[3.0, 3.0], [3.0, 3.0], [1.0, 1.0], [3.0, 3.0], [3.0, 3.0]] {
            costs.add(&timed, &ms);
            assert_eq!(costs.exceeded().count(), 0);
        }
        costs.add(&timed, &[3.0, 3.0]);
        assert_eq!(costs.exceeded().collect::<Vec<_>>(), [key]);
        let passes = costs.of(key).unwrap();
        assert!(passes[0] > 2.0 && passes[0] < 3.0, "{passes:?}");
        assert!(passes[1].abs() < f32::EPSILON, "the pass that never ran");
        costs.retain(|_| false);
        assert_eq!(costs.exceeded().count(), 0);
    }

    #[test]
    fn a_clock_that_runs_backwards_gives_no_time() {
        assert!(milliseconds(10, 5, 1.0).abs() < f32::EPSILON);
        assert!((milliseconds(5, 10, 0.5) - 2.5).abs() < f32::EPSILON);
    }
}
