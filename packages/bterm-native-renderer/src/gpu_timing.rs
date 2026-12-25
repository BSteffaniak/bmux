//! How long the GPU works on a frame's passes. Only for telemetry: nothing here exists
//! without it.
use crate::gpu::FRAMES_IN_FLIGHT;
use crate::renderer::FrameTelemetry;
use bmux_gpu::GpuContext;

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
const TICK: u64 = std::mem::size_of::<u64>() as u64;
const MAX_BYTES: u64 = MAX_PASSES as u64 * 2 * TICK;

/// One query set, and a readback buffer per frame in flight. A frame's times are read when
/// its instance buffer is used again, by when its work has been waited for anyway: two frames
/// later, and without a wait of their own.
pub(crate) struct GpuTiming {
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    slots: [Slot; FRAMES_IN_FLIGHT],
    /// The passes timed so far in the frame being encoded.
    passes: Vec<Pass>,
    /// Nanoseconds per tick.
    period: f64,
    /// Whether work outside passes (copies) can be timed.
    copies: bool,
}

struct Slot {
    read: wgpu::Buffer,
    passes: Vec<Pass>,
}

impl GpuTiming {
    /// `None` where the GPU cannot time its work.
    pub(crate) fn new(context: &GpuContext) -> Option<Self> {
        let granted = context.granted();
        if !granted.timestamps {
            return None;
        }
        let device = context.device();
        let buffer = |usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("GPU times"),
                size: MAX_BYTES,
                usage,
                mapped_at_creation: false,
            })
        };
        Some(Self {
            queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("GPU times"),
                ty: wgpu::QueryType::Timestamp,
                count: MAX_PASSES * 2,
            }),
            resolved: buffer(wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC),
            slots: std::array::from_fn(|_| Slot {
                read: buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST),
                passes: Vec::new(),
            }),
            passes: Vec::new(),
            period: f64::from(context.queue().get_timestamp_period()),
            copies: granted.encoder_timestamps,
        })
    }

    /// Forget passes of a frame that was never submitted.
    pub(crate) fn begin(&mut self) {
        self.passes.clear();
    }

    /// The first of the two queries of one more pass, while there is room.
    fn start(&mut self, pass: Pass) -> Option<u32> {
        let index = self.passes.len() as u32;
        (index < MAX_PASSES).then(|| {
            self.passes.push(pass);
            index * 2
        })
    }

    /// Times one render pass.
    pub(crate) fn pass(&mut self, pass: Pass) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        let start = self.start(pass)?;
        Some(wgpu::RenderPassTimestampWrites {
            query_set: &self.queries,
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
        let queries = &self.queries;
        move |position| {
            let start = start.filter(|_| position == 0 || position + 1 == count)?;
            Some(wgpu::RenderPassTimestampWrites {
                query_set: queries,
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
            .and_then(|timing| Some((timing.start(pass)?, &timing.queries)));
        if let Some((start, queries)) = start {
            encoder.write_timestamp(queries, start);
        }
        work(encoder);
        if let Some((start, queries)) = start {
            encoder.write_timestamp(queries, start + 1);
        }
    }

    /// Have the frame leave its times for `slot`.
    pub(crate) fn finish(&mut self, encoder: &mut wgpu::CommandEncoder, slot: usize) {
        let queries = self.passes.len() as u32 * 2;
        let slot = &mut self.slots[slot];
        std::mem::swap(&mut slot.passes, &mut self.passes);
        self.passes.clear();
        if queries > 0 {
            encoder.resolve_query_set(&self.queries, 0..queries, &self.resolved, 0);
            let bytes = u64::from(queries) * TICK;
            encoder.copy_buffer_to_buffer(&self.resolved, 0, &slot.read, 0, bytes);
        }
    }

    /// Add to `telemetry` the times of the frame that last used `slot`, whose work the caller
    /// has waited for.
    pub(crate) fn read(
        &mut self,
        device: &wgpu::Device,
        slot: usize,
        telemetry: &mut FrameTelemetry,
    ) {
        let Slot { read, passes } = &mut self.slots[slot];
        if passes.is_empty() {
            return;
        }
        let bytes = passes.len() as u64 * 2 * TICK;
        read.map_async(wgpu::MapMode::Read, ..bytes, |_| {});
        // The copy is done, so this maps it at once. If not, the frame stays unknown.
        let _ = device.poll(wgpu::PollType::Poll);
        if let Ok(range) = read.get_mapped_range(..bytes) {
            add_times(
                passes,
                &bytemuck::pod_collect_to_vec(&range),
                self.period,
                telemetry,
            );
        }
        read.unmap();
        passes.clear();
    }
}

/// Add the time between each pair of `ticks` to its pass's field.
fn add_times(passes: &[Pass], ticks: &[u64], period: f64, telemetry: &mut FrameTelemetry) {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )] // Frames are far shorter than 2^53 ticks.
    let ns = |from: u64, to: u64| (to.saturating_sub(from) as f64 * period) as u64;
    let (mut first, mut last) = (u64::MAX, 0);
    for (pass, times) in passes.iter().zip(ticks.as_chunks().0) {
        let [from, to] = *times;
        first = first.min(from);
        last = last.max(to);
        let field = match pass {
            Pass::Moves => &mut telemetry.gpu_moves_ns,
            Pass::Cells => &mut telemetry.gpu_cells_ns,
            Pass::Mips => &mut telemetry.gpu_mips_ns,
            Pass::Scene => &mut telemetry.gpu_scene_ns,
            Pass::Composite => &mut telemetry.gpu_composite_ns,
        };
        *field += ns(from, to);
    }
    telemetry.gpu_frame_ns = ns(first, last);
    telemetry.gpu_timed = 1;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_summed_by_pass_and_span_the_frame() {
        let mut telemetry = FrameTelemetry::default();
        let passes = [Pass::Cells, Pass::Mips, Pass::Cells, Pass::Scene];
        // The last pass's clock ran backwards, as some drivers' do: no time, not a huge one.
        let ticks = [100, 110, 110, 113, 120, 125, 140, 130];
        add_times(&passes, &ticks, 10.0, &mut telemetry);
        assert_eq!(
            telemetry,
            FrameTelemetry {
                gpu_timed: 1,
                gpu_cells_ns: 150,
                gpu_mips_ns: 30,
                gpu_scene_ns: 0,
                gpu_frame_ns: 300,
                ..FrameTelemetry::default()
            }
        );
    }
}
