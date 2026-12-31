//! How long the GPU works on a frame's passes. Only for telemetry: nothing here exists
//! without it.
use crate::gpu::FRAMES_IN_FLIGHT;
use crate::renderer::FrameTelemetry;
use bmux_gpu::{GpuContext, PassTimes, Span};

/// What a pair of timestamps encloses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pass {
    /// Moving rows of the retained composition.
    Moves,
    /// The cells of a native picture.
    Cells,
    /// A native picture's smaller copies.
    Mips,
    /// The retained composition.
    Scene,
    /// The composition onto the window.
    Composite,
}

/// The most passes of a frame that are timed; further ones go untimed.
const MAX_PASSES: u32 = 64;

/// Times of a frame's passes. They are read when no wait is needed: two frames later, when the
/// frame's work has been waited for anyway to use its instance buffer again, or as soon after
/// that as they are there.
pub(crate) struct GpuTiming {
    /// With the number of each frame and its passes.
    times: PassTimes<(u64, Vec<Pass>)>,
    /// The passes timed so far in the frame being encoded.
    passes: Vec<Pass>,
    /// Frames submitted.
    frame: u64,
    /// Whether work outside passes (copies) can be timed.
    copies: bool,
}

impl GpuTiming {
    /// `None` where the GPU cannot time its work.
    pub(crate) fn new(context: &GpuContext) -> Option<Self> {
        Some(Self {
            times: PassTimes::new(context, "GPU times", MAX_PASSES)?,
            passes: Vec::new(),
            frame: 0,
            copies: context.granted().encoder_timestamps,
        })
    }

    /// Forget passes of a frame that was never submitted.
    pub(crate) fn begin(&mut self) {
        self.passes.clear();
        self.times.forget_recorded();
    }

    /// The queries, and the first of the two of one more pass, while there is room.
    fn start(&mut self, pass: Pass) -> Option<(&wgpu::QuerySet, u32)> {
        let index = self.passes.len() as u32;
        let queries = self.times.queries().filter(|_| index < MAX_PASSES)?;
        self.passes.push(pass);
        Some((queries, index * 2))
    }

    /// Times one render pass.
    pub(crate) fn pass(&mut self, pass: Pass) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        let (query_set, start) = self.start(pass)?;
        Some(wgpu::RenderPassTimestampWrites {
            query_set,
            beginning_of_pass_write_index: Some(start),
            end_of_pass_write_index: Some(start + 1),
        })
    }

    /// Times `count` render passes as one: the writes for the one at each position.
    pub(crate) fn passes<'a>(
        &'a mut self,
        pass: Pass,
        count: usize,
    ) -> impl Fn(usize) -> Option<wgpu::RenderPassTimestampWrites<'a>> + use<'a> {
        let start = if count == 0 { None } else { self.start(pass) };
        move |position| {
            let (query_set, start) = start.filter(|_| position == 0 || position + 1 == count)?;
            Some(wgpu::RenderPassTimestampWrites {
                query_set,
                beginning_of_pass_write_index: (position == 0).then_some(start),
                end_of_pass_write_index: (position + 1 == count).then_some(start + 1),
            })
        }
    }

    /// Times what `work` encodes outside render passes, where the GPU can.
    pub(crate) fn copies(
        this: &mut Option<Self>,
        encoder: &mut wgpu::CommandEncoder,
        pass: Pass,
        work: impl FnOnce(&mut wgpu::CommandEncoder),
    ) {
        let start = this
            .as_mut()
            .filter(|timing| timing.copies)
            .and_then(|timing| timing.start(pass));
        if let Some((queries, start)) = start {
            encoder.write_timestamp(queries, start);
        }
        work(encoder);
        if let Some((queries, start)) = start {
            encoder.write_timestamp(queries, start + 1);
        }
    }

    /// Have the frame leave its times, after its last pass.
    pub(crate) fn finish(&mut self, encoder: &mut wgpu::CommandEncoder) {
        let passes = std::mem::take(&mut self.passes);
        self.times
            .finish(encoder, passes.len() as u32, (self.frame, passes));
    }

    /// The frame was submitted.
    pub(crate) fn submitted(&mut self, submission: &wgpu::SubmissionIndex) {
        self.times.submitted(submission);
        self.frame += 1;
    }

    /// Add to `telemetry` the times of the oldest frame that had none reported and is at least
    /// two before the one to be encoded, if they are there.
    pub(crate) fn read(&mut self, telemetry: &mut FrameTelemetry) {
        self.times.poll();
        let now = self.frame;
        let known = self
            .times
            .take(|(frame, _)| frame + FRAMES_IN_FLIGHT as u64 <= now);
        if let Some(((_, passes), spans)) = known {
            add_times(&passes, &spans, self.times.period(), telemetry);
        }
    }
}

/// Add the time of each pass to its field. A frame of which one is not known stays unknown.
fn add_times(passes: &[Pass], spans: &[Option<Span>], period: f64, telemetry: &mut FrameTelemetry) {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )] // Frames are far shorter than 2^53 ticks.
    let ns = |ticks: u64| (ticks as f64 * period) as u64;
    let Some(spans) = spans.iter().copied().collect::<Option<Vec<Span>>>() else {
        return;
    };
    let (mut first, mut last) = (u64::MAX, 0);
    for (pass, span) in passes.iter().zip(spans) {
        first = first.min(span.from);
        last = last.max(span.to);
        let field = match pass {
            Pass::Moves => &mut telemetry.gpu_moves_ns,
            Pass::Cells => &mut telemetry.gpu_cells_ns,
            Pass::Mips => &mut telemetry.gpu_mips_ns,
            Pass::Scene => &mut telemetry.gpu_scene_ns,
            Pass::Composite => &mut telemetry.gpu_composite_ns,
        };
        *field += ns(span.ticks());
    }
    telemetry.gpu_frame_ns = ns(last.saturating_sub(first));
    telemetry.gpu_timed = 1;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_summed_by_pass_and_span_the_frame() {
        let mut telemetry = FrameTelemetry::default();
        let passes = [Pass::Cells, Pass::Mips, Pass::Cells, Pass::Scene];
        let mut spans = [[100, 110], [110, 113], [120, 125], [130, 140]]
            .map(|[from, to]| Some(Span { from, to }));
        add_times(&passes, &spans, 10.0, &mut telemetry);
        assert_eq!(
            telemetry,
            FrameTelemetry {
                gpu_timed: 1,
                gpu_cells_ns: 150,
                gpu_mips_ns: 30,
                gpu_scene_ns: 100,
                gpu_frame_ns: 400,
                ..FrameTelemetry::default()
            }
        );
        spans[3] = None;
        let mut telemetry = FrameTelemetry::default();
        add_times(&passes, &spans, 10.0, &mut telemetry);
        assert_eq!(telemetry, FrameTelemetry::default(), "not known, not 0");
    }
}
