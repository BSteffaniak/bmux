//! How long the GPU works on each pass of each effect, and which effects take too long.

use std::collections::HashMap;

use bmux_gpu::{GpuContext, PassTimes};

use crate::EffectKey;

/// Passes beyond these in one frame go untimed.
const MAX_PASSES: u32 = 128;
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
    /// Average milliseconds of each pass; 0 for one that never ran, or was not timed yet.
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
    /// Milliseconds of all passes of the frame taken in last, if all are known.
    pub newest: Option<f32>,
    /// Those of the last frame of which they are known.
    pub last: Option<f32>,
}

impl Costs {
    /// Takes in one frame's times, as far as they are known.
    fn add(&mut self, timed: &[(EffectKey, usize)], ms: &[Option<f32>]) {
        self.newest = ms.iter().copied().sum();
        self.last = self.newest.or(self.last);
        let mut sums: Vec<(EffectKey, Option<f32>)> = Vec::new();
        for ((key, pass), ms) in timed.iter().zip(ms) {
            let sum = match sums.iter_mut().find(|(one, _)| one == key) {
                Some((_, sum)) => sum,
                None => &mut sums.push_mut((*key, Some(0.0))).1,
            };
            *sum = sum.zip(*ms).map(|(sum, ms)| sum + ms);
            let Some(ms) = ms else {
                continue;
            };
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
        }
        for (key, sum) in sums {
            // What is not known neither breaks a row of slow frames nor adds to it.
            if let (Some(cost), Some(budget), Some(sum)) =
                (self.effects.get_mut(&key), self.budget, sum)
            {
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
    times: PassTimes<Timed>,
    /// The passes of the frame being recorded.
    passes: Timed,
}

impl Timing {
    /// `None` where the GPU cannot time its work.
    pub fn new(context: &GpuContext) -> Option<Self> {
        Some(Self {
            times: PassTimes::new(context, "shader times", MAX_PASSES)?,
            passes: Vec::new(),
        })
    }

    /// Starts a frame.
    pub fn begin(&mut self, costs: &mut Costs) {
        self.passes.clear();
        self.times.forget_recorded();
        self.collect(costs);
    }

    /// Takes in the times that have arrived.
    pub fn collect(&mut self, costs: &mut Costs) {
        self.times.poll();
        let period = self.times.period() * 1.0e-6;
        while let Some((timed, spans)) = self.times.take(|_| true) {
            let ms = spans.into_iter().map(|span| {
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                // Frames are far shorter than 2^53 ticks.
                span.map(|span| (span.ticks() as f64 * period) as f32)
            });
            costs.add(&timed, &ms.collect::<Vec<_>>());
        }
    }

    /// Whether times are still to come.
    pub fn waits(&self) -> bool {
        self.times.waits()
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
        let queries = self.times.queries()?;
        self.passes.push((key, pass));
        Some(wgpu::RenderPassTimestampWrites {
            query_set: queries,
            beginning_of_pass_write_index: Some(start),
            end_of_pass_write_index: Some(start + 1),
        })
    }

    /// Records bringing the frame's times back, after its last pass.
    pub fn finish(&mut self, encoder: &mut wgpu::CommandEncoder) {
        if let Ok(count) = u32::try_from(self.passes.len()) {
            let passes = std::mem::take(&mut self.passes);
            self.times.finish(encoder, count, passes);
        }
    }

    pub fn submitted(&mut self, submission: &wgpu::SubmissionIndex) {
        self.times.submitted(submission);
    }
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
            costs.add(&timed, &ms.map(Some));
            assert_eq!(costs.exceeded().count(), 0);
        }
        // One that is not known is no quick one.
        costs.add(&timed, &[Some(1.0), None]);
        assert_eq!((costs.newest, costs.exceeded().count()), (None, 0));
        assert!(costs.last.is_some(), "of the frame before");
        costs.add(&timed, &[Some(3.0), Some(3.0)]);
        assert_eq!((costs.newest, costs.last), (Some(6.0), Some(6.0)));
        assert_eq!(costs.exceeded().collect::<Vec<_>>(), [key]);
        let passes = costs.of(key).unwrap();
        assert!(passes[0] > 2.0 && passes[0] < 3.0, "{passes:?}");
        assert!(passes[1].abs() < f32::EPSILON, "the pass that never ran");
        costs.retain(|_| false);
        assert_eq!(costs.exceeded().count(), 0);
    }
}
