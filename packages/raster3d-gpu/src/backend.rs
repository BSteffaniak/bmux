//! The renderer behind `raster3d`'s backend trait: frames come back to the CPU.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use bmux_gpu::wgpu;
use bmux_gpu::{GpuContext, Readback, ReadbackError, ReadbackRing};
use bmux_tui::geometry::Size;
use bmux_tui::image::{ImagePayload, ImagePixelFormat};
use bmux_tui_components::raster3d::{
    BackendInfo, FrameBuffer, RasterStats, RenderBackend, RenderError, RenderSpec, Rendered,
    SceneList, Ticket, Wait,
};

use crate::projection::DepthScale;
use crate::renderer::{GpuRaster3d, one_line};
use crate::targets::{SceneTargets, Wanted};

/// Uncollected frames kept before the oldest is dropped.
const MAX_WAITING: usize = 8;

/// Buffers to read back through that are kept for reuse.
const MAX_SPARE: usize = 8;

/// How long a frame may take before the GPU counts as hung.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Draws scenes on the GPU and reads them back.
///
/// It draws [`RenderSpec::frame`] and [`RenderSpec::image`]; cells are still made on the CPU,
/// so it refuses [`RenderSpec::cells`]. Its frames are the CPU's within the tolerances of
/// [`compare`](crate::compare), not bit for bit. Submitting starts the GPU at once: several
/// views of one moment are best all submitted before the first is collected.
#[derive(Debug)]
pub struct GpuBackend {
    renderer: GpuRaster3d,
    targets: BTreeMap<u32, SceneTargets>,
    waiting: VecDeque<Job>,
    spare: Vec<Ring>,
    submitted: u64,
    timeout: Duration,
}

type Ring = ReadbackRing<1>;

/// A texture on its way back.
#[derive(Debug)]
struct Part {
    ring: Ring,
    ticket: bmux_gpu::Ticket,
}

#[derive(Debug)]
struct Job {
    ticket: Ticket,
    size: Size,
    stats: RasterStats,
    depth_scale: DepthScale,
    /// Colours, depths and tags.
    frame: Option<[Part; 3]>,
    image: Option<(Part, ImagePixelFormat)>,
}

impl GpuBackend {
    /// A backend on `context`. This compiles the shaders, which may take a while.
    ///
    /// # Errors
    ///
    /// As [`GpuRaster3d::new`].
    pub fn new(context: &GpuContext) -> Result<Self, RenderError> {
        Ok(Self {
            renderer: GpuRaster3d::new(context)?,
            targets: BTreeMap::new(),
            waiting: VecDeque::new(),
            spare: Vec::new(),
            submitted: 0,
            timeout: TIMEOUT,
        })
    }

    /// Count the GPU as hung when a frame takes longer than `timeout` (5 seconds unless told).
    #[must_use]
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The renderer: its context, its assets, its timings.
    pub const fn renderer(&mut self) -> &mut GpuRaster3d {
        &mut self.renderer
    }

    /// Frames submitted, not collected and not dropped.
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Drop the frame of `ticket`, if it waits.
    pub(crate) fn give_up(&mut self, ticket: Ticket) {
        let at = self.waiting.iter().position(|job| job.ticket == ticket);
        if let Some(job) = at.and_then(|at| self.waiting.remove(at)) {
            self.drop_job(job);
        }
    }

    fn ring(&mut self) -> Ring {
        // The one used last: big buffers stay few.
        self.spare
            .pop()
            .unwrap_or_else(|| Ring::new(self.renderer.context(), "raster3d readback"))
    }

    fn part(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        texture: Option<&wgpu::Texture>,
    ) -> Result<Part, RenderError> {
        let mut ring = self.ring();
        texture
            .and_then(|texture| ring.copy_texture(encoder, texture))
            .map(|ticket| Part { ring, ticket })
            .ok_or_else(|| RenderError::Failed("no readback buffer".to_owned()))
    }

    fn record(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        scene: &SceneList,
        spec: &RenderSpec,
        targets: &mut SceneTargets,
    ) -> Result<Job, RenderError> {
        let wanted = Wanted {
            scene: spec.frame,
            shown: spec.image.is_some(),
        };
        let drawn = self.renderer.render_into(encoder, scene, targets, wanted)?;
        let texture = |layer: Option<&crate::Layer>| layer.map(|layer| layer.texture.clone());
        let frame = if spec.frame {
            let [colors, depths, tags] = [targets.scene(), targets.depth(), targets.tags()]
                .map(|layer| self.part(encoder, texture(layer).as_ref()));
            Some([colors?, depths?, tags?])
        } else {
            None
        };
        let image = spec
            .image
            .map(|format| {
                self.part(encoder, texture(targets.shown()).as_ref())
                    .map(|part| (part, format))
            })
            .transpose()?;
        self.submitted += 1;
        Ok(Job {
            ticket: Ticket::new(self.submitted),
            size: scene.pixels(),
            stats: drawn.stats,
            depth_scale: targets.depth_scale(),
            frame,
            image,
        })
    }

    fn release(&mut self, ring: Ring) {
        if self.spare.len() < MAX_SPARE {
            self.spare.push(ring);
        }
    }

    fn drop_job(&mut self, job: Job) {
        let parts = job.frame.into_iter().flatten();
        for Part { mut ring, ticket } in parts.chain(job.image.map(|(part, _)| part)) {
            ring.discard(ticket);
            self.release(ring);
        }
    }

    fn failure(&self, error: &ReadbackError) -> RenderError {
        match error {
            ReadbackError::Timeout(_) => RenderError::DeviceLost(error.to_string()),
            _ if self.renderer.context().is_lost() => RenderError::DeviceLost(error.to_string()),
            _ => RenderError::Failed(error.to_string()),
        }
    }

    /// Wait for `part` and give its bytes to `read`.
    fn read<R>(
        &mut self,
        Part { mut ring, ticket }: Part,
        read: impl FnOnce(Readback<'_>) -> R,
    ) -> Result<R, RenderError> {
        let read = ring.wait(ticket, self.timeout, read);
        self.release(ring);
        read.map_err(|error| self.failure(&error))
    }

    /// Whether all of `job` has arrived.
    fn arrived(&self, job: &Job) -> Result<bool, RenderError> {
        let polled = self.renderer.context().device().poll(wgpu::PollType::Poll);
        if self.renderer.context().is_lost() {
            return Err(self.lost());
        }
        if let Err(error) = polled {
            return Err(RenderError::Failed(error.to_string()));
        }
        let parts = job.frame.iter().flatten();
        Ok(parts
            .chain(job.image.iter().map(|(part, _)| part))
            .all(|part| part.ring.arrived(&part.ticket)))
    }

    fn lost(&self) -> RenderError {
        let reason = self.renderer.context().lost_reason();
        RenderError::DeviceLost(reason.unwrap_or_else(|| "the device was lost".to_owned()))
    }

    fn finish(&mut self, job: Job) -> Result<Rendered, RenderError> {
        let mut rendered = Rendered::new(job.stats);
        if let Some([colors, depths, tags]) = job.frame {
            let mut frame = FrameBuffer::new();
            let (frame_colors, frame_depths, frame_tags) = frame.buffers_mut(job.size);
            self.read(colors, |read| fill(frame_colors, &read, |word| word))?;
            let scale = job.depth_scale;
            self.read(depths, |read| {
                fill(frame_depths, &read, |word| {
                    scale.inverse(f32::from_bits(word))
                });
            })?;
            self.read(tags, |read| fill(frame_tags, &read, |word| word))?;
            rendered = rendered.with_frame(Arc::new(frame));
        }
        if let Some((part, format)) = job.image {
            let bytes = self.read(part, |read| image_bytes(&read, format))?;
            rendered = rendered.with_image(ImagePayload::Pixels {
                bytes,
                width: u32::from(job.size.width),
                height: u32::from(job.size.height),
                format,
            });
        }
        Ok(rendered)
    }
}

/// Copy the words of `read`, row by row, into `to`.
fn fill<T>(to: &mut [T], read: &Readback<'_>, value: impl Fn(u32) -> T) {
    for (to, from) in to.chunks_mut((read.row_bytes / 4).max(1)).zip(read.rows()) {
        for (to, word) in to.iter_mut().zip(from.as_chunks().0) {
            *to = value(u32::from_le_bytes(*word));
        }
    }
}

/// Four-byte pixels as an image's bytes, in one allocation.
fn image_bytes(read: &Readback<'_>, format: ImagePixelFormat) -> Arc<[u8]> {
    let rows = read.rows().count();
    let from = read.row_bytes;
    let to = from / 4 * format.bytes_per_pixel();
    let mut bytes: Arc<[u8]> = std::iter::repeat_n(0, rows * to).collect();
    // Just made, so nothing else holds it.
    if let Some(bytes) = Arc::get_mut(&mut bytes) {
        for (to, from) in bytes.chunks_exact_mut(to.max(1)).zip(read.rows()) {
            match format {
                ImagePixelFormat::Rgba8 => to.copy_from_slice(from),
                ImagePixelFormat::Rgb8 => {
                    for (to, [r, g, b, _]) in
                        to.as_chunks_mut().0.iter_mut().zip(from.as_chunks().0)
                    {
                        *to = [*r, *g, *b];
                    }
                }
            }
        }
    }
    bytes
}

impl RenderBackend for GpuBackend {
    fn info(&self) -> BackendInfo {
        let context = self.renderer.context();
        BackendInfo::new("gpu", context.info().to_string(), true)
    }

    fn supports(&self, spec: &RenderSpec) -> Result<(), RenderError> {
        if spec.cells.is_some() {
            return Err(RenderError::Unsupported(
                "cells are made on the CPU".to_owned(),
            ));
        }
        if spec.samples != [1, 1] {
            return Err(RenderError::Unsupported(
                "several samples per pixel are only drawn on the CPU".to_owned(),
            ));
        }
        Ok(())
    }

    fn submit(&mut self, scene: &Arc<SceneList>, spec: &RenderSpec) -> Result<Ticket, RenderError> {
        self.supports(spec)?;
        let context = self.renderer.context().clone();
        if context.is_lost() {
            return Err(self.lost());
        }
        let device = context.device();
        let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let invalid = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("raster3d"),
        });
        let mut targets = self
            .targets
            .remove(&spec.stream)
            .unwrap_or_else(|| SceneTargets::new(&context));
        let recorded = self.record(&mut encoder, scene, spec, &mut targets);
        self.targets.insert(spec.stream, targets);
        let mut job = match recorded {
            Ok(job) => job,
            Err(error) => {
                drop(encoder);
                drop(switchy_async::owned::block_on(invalid.pop()));
                drop(switchy_async::owned::block_on(memory.pop()));
                return Err(error);
            }
        };
        let submission = context.queue().submit([encoder.finish()]);
        self.renderer.submitted(&submission);
        let parts = job.frame.iter_mut().flatten();
        for part in parts.chain(job.image.iter_mut().map(|(part, _)| part)) {
            part.ring.submitted(&part.ticket, submission.clone());
        }
        let invalid = switchy_async::owned::block_on(invalid.pop());
        let memory = switchy_async::owned::block_on(memory.pop());
        let error = invalid.or(memory);
        if let Some(error) = error {
            self.drop_job(job);
            return Err(if context.is_lost() {
                self.lost()
            } else {
                RenderError::Failed(one_line(&error))
            });
        }
        if self.waiting.len() == MAX_WAITING
            && let Some(oldest) = self.waiting.pop_front()
        {
            self.drop_job(oldest);
        }
        let ticket = job.ticket;
        self.waiting.push_back(job);
        Ok(ticket)
    }

    fn collect(&mut self, ticket: Ticket, wait: Wait) -> Result<Option<Rendered>, RenderError> {
        let at = self.waiting.iter().position(|job| job.ticket == ticket);
        let Some(job) = at.and_then(|at| self.waiting.remove(at)) else {
            return Err(RenderError::UnknownTicket);
        };
        if wait == Wait::Poll {
            match self.arrived(&job) {
                Ok(true) => {}
                Ok(false) => {
                    self.waiting.insert(at.unwrap_or(0), job);
                    return Ok(None);
                }
                Err(error) => {
                    self.drop_job(job);
                    return Err(error);
                }
            }
        }
        self.finish(job).map(Some)
    }
}
