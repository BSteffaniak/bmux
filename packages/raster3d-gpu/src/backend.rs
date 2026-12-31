//! The renderer behind `raster3d`'s backend trait: frames come back to the CPU.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use bmux_gpu::wgpu;
use bmux_gpu::{GpuContext, Readback, ReadbackError, ReadbackRing};
use bmux_tui::geometry::Size;
use bmux_tui::image::{ImagePayload, ImagePixelFormat};
use bmux_tui_components::raster3d::{
    BackendInfo, CellOptions, FrameBuffer, RasterStats, RenderBackend, RenderError, RenderSpec,
    Rendered, SceneList, Ticket, Wait,
};

use crate::cells::{CellStream, CellTicket, DrawnSamples, GpuCells, supported};
use crate::projection::DepthScale;
use crate::renderer::{GpuRaster3d, one_line};
use crate::targets::{Layer, SceneTargets, Wanted};

/// Uncollected frames kept before the oldest is dropped.
const MAX_WAITING: usize = 8;

/// Buffers to read back through that are kept for reuse.
const MAX_SPARE: usize = 8;

/// How long a frame may take before the GPU counts as hung.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Draws scenes on the GPU and reads them back.
///
/// It draws all a [`RenderSpec`] may ask for but
/// [`Dither::ErrorDiffusion`](bmux_tui_components::raster3d::Dither::ErrorDiffusion). Its frames
/// are the CPU's within the tolerances of [`compare`](crate::compare), not bit for bit; what it
/// makes of a frame's samples, cells and averages, is what the CPU makes of the same samples.
///
/// Submitting starts the GPU at once: several views of one moment are best all submitted before
/// the first is collected. Frames may be collected later than the next ones are submitted
/// (up to eight wait), so that the CPU and the GPU work at the same time. A frame's cells
/// always come with their own tags.
#[derive(Debug)]
pub struct GpuBackend {
    renderer: GpuRaster3d,
    views: BTreeMap<u32, View>,
    cells: GpuCells,
    waiting: VecDeque<Job>,
    spare: Vec<Ring>,
    submitted: u64,
    timeout: Duration,
}

type Ring = ReadbackRing<1>;

/// What a stream of frames is drawn into.
#[derive(Debug)]
struct View {
    targets: SceneTargets,
    cells: CellStream,
    /// The image, where a pixel has several samples.
    averaged: Option<Layer>,
}

impl View {
    fn new(context: &GpuContext, samples: [u16; 2]) -> Self {
        Self {
            targets: SceneTargets::with_samples(context, samples),
            cells: CellStream::new(context),
            averaged: None,
        }
    }
}

/// A texture on its way back.
#[derive(Debug)]
struct Part {
    ring: Ring,
    ticket: bmux_gpu::Ticket,
}

#[derive(Debug)]
struct Job {
    ticket: Ticket,
    /// In pixels, and how many samples each has.
    size: Size,
    samples: [u16; 2],
    stream: u32,
    stats: RasterStats,
    depth_scale: DepthScale,
    /// Colours, depths and tags.
    frame: Option<[Part; 3]>,
    image: Option<(Part, ImagePixelFormat)>,
    cells: Option<CellTicket>,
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
            views: BTreeMap::new(),
            cells: GpuCells::new(context)?,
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

    /// As [`GpuRaster3d::is_ready_for`].
    #[must_use]
    pub fn is_ready_for(&self, scene: &SceneList) -> bool {
        self.renderer.is_ready_for(scene)
    }

    /// Bytes of cells read back so far, for all streams.
    #[must_use]
    pub fn cell_bytes_read(&self) -> u64 {
        self.views
            .values()
            .map(|view| view.cells.bytes_read())
            .sum()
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
        // The one used last: big buffers stay few. Those of frames given up wait for the GPU.
        match self.spare.iter_mut().rposition(Ring::has_room) {
            Some(at) => self.spare.remove(at),
            None => Ring::new(self.renderer.context(), "raster3d readback"),
        }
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
        view: &mut View,
    ) -> Result<Job, RenderError> {
        let wanted = Wanted {
            scene: spec.frame,
            shown: spec.image.is_some() || spec.cells.is_some(),
        };
        let View {
            targets,
            cells,
            averaged,
        } = view;
        let drawn = self.renderer.render_into(encoder, scene, targets, wanted)?;
        let texture = |layer: Option<&Layer>| layer.map(|layer| layer.texture.clone());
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
                let picture = if spec.samples == [1, 1] {
                    targets.shown()
                } else {
                    self.average(encoder, targets, scene.pixels(), averaged)
                };
                self.part(encoder, texture(picture).as_ref())
                    .map(|part| (part, format))
            })
            .transpose()?;
        let cells = match (&spec.cells, targets.shown(), targets.tags()) {
            (Some(options), Some(colors), Some(tags)) => {
                let samples = DrawnSamples {
                    colors: &colors.view,
                    tags: &tags.view,
                    cells: scene.cells(),
                    samples: spec.samples,
                };
                Some(
                    self.cells
                        .encode(encoder, cells, &samples, options, spec.preview)?,
                )
            }
            _ => None,
        };
        self.submitted += 1;
        Ok(Job {
            ticket: Ticket::new(self.submitted),
            size: scene.pixels(),
            samples: spec.samples,
            stream: spec.stream,
            stats: drawn.stats,
            depth_scale: targets.depth_scale(),
            frame,
            image,
            cells,
        })
    }

    /// Record averaging the finished samples of `targets` into `averaged`, made to fit.
    fn average<'a>(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        targets: &SceneTargets,
        pixels: Size,
        averaged: &'a mut Option<Layer>,
    ) -> Option<&'a Layer> {
        let size = [pixels.width, pixels.height].map(u32::from);
        let layer = averaged
            .take()
            .filter(|layer| [layer.texture.width(), layer.texture.height()] == size)
            .unwrap_or_else(|| {
                Layer::new(
                    self.renderer.context().device(),
                    "raster3d averaged",
                    size,
                    wgpu::TextureFormat::Rgba8Unorm,
                    wgpu::TextureUsages::STORAGE_BINDING,
                )
            });
        let layer = averaged.insert(layer);
        let from = &targets.shown()?.view;
        self.cells
            .average(encoder, from, targets.samples(), &layer.view, pixels);
        Some(layer)
    }

    fn release(&mut self, ring: Ring) {
        if self.spare.len() < MAX_SPARE {
            self.spare.push(ring);
        }
    }

    fn drop_job(&mut self, job: Job) {
        if let Some((ticket, view)) = job.cells.zip(self.views.get_mut(&job.stream)) {
            view.cells.give_up(ticket);
        }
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
        let cells = job.cells.zip(self.views.get(&job.stream));
        Ok(
            cells.is_none_or(|(ticket, view)| view.cells.arrived(ticket))
                && parts
                    .chain(job.image.iter().map(|(part, _)| part))
                    .all(|part| part.ring.arrived(&part.ticket)),
        )
    }

    fn lost(&self) -> RenderError {
        let reason = self.renderer.context().lost_reason();
        RenderError::DeviceLost(reason.unwrap_or_else(|| "the device was lost".to_owned()))
    }

    fn finish(&mut self, job: Job) -> Result<Rendered, RenderError> {
        let mut rendered = Rendered::new(job.stats);
        // First, as the frames after it build on it.
        if let Some(ticket) = job.cells {
            let timeout = self.timeout;
            let cells = self
                .views
                .get_mut(&job.stream)
                .map_or(Err(ReadbackError::Unknown), |view| {
                    view.cells.collect(ticket, timeout)
                });
            rendered = rendered.with_cells(cells.map_err(|error| self.failure(&error))?);
        }
        if let Some([colors, depths, tags]) = job.frame {
            let mut frame = FrameBuffer::new();
            let samples = Size::new(
                job.size.width.saturating_mul(job.samples[0]),
                job.size.height.saturating_mul(job.samples[1]),
            );
            let (frame_colors, frame_depths, frame_tags) = frame.buffers_mut(samples);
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

/// Whether `scene` has the pixels that cells of `options` are made of.
fn fits(scene: &SceneList, options: &CellOptions) -> Result<(), RenderError> {
    let [columns, rows] = options.encoding.density();
    let (cells, pixels) = (scene.cells(), scene.pixels());
    let wanted = [
        cells.width.checked_mul(columns),
        cells.height.checked_mul(rows),
    ];
    if wanted == [Some(pixels.width), Some(pixels.height)] {
        return Ok(());
    }
    Err(RenderError::Unsupported(format!(
        "{} cells need a view of {columns} x {rows} pixels per cell, not {} x {} pixels for {} x \
         {} cells",
        options.encoding.name(),
        pixels.width,
        pixels.height,
        cells.width,
        cells.height
    )))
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
                ImagePixelFormat::Rgba8 | ImagePixelFormat::Rgba8Opaque => to.copy_from_slice(from),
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

/// Why the GPU cannot show `scene`, if so.
pub fn undrawable(scene: &SceneList) -> Option<&'static str> {
    let mut effects = scene.finish().effects.iter();
    effects
        .any(|effect| effect.twin().is_none())
        .then_some("it has an effect without a GPU version")
}

impl RenderBackend for GpuBackend {
    fn info(&self) -> BackendInfo {
        let context = self.renderer.context();
        BackendInfo::new("gpu", context.info().to_string(), true)
    }

    fn supports(&self, spec: &RenderSpec) -> Result<(), RenderError> {
        if !spec
            .samples
            .iter()
            .all(|samples| matches!(samples, 1 | 2 | 4))
        {
            let [across, down] = spec.samples;
            return Err(RenderError::Unsupported(format!(
                "{across} x {down} samples per pixel: expected 1, 2 or 4 each way"
            )));
        }
        spec.cells.as_ref().map_or(Ok(()), supported)
    }

    fn submit(&mut self, scene: &Arc<SceneList>, spec: &RenderSpec) -> Result<Ticket, RenderError> {
        self.supports(spec)?;
        if let Some(options) = &spec.cells {
            fits(scene, options)?;
        }
        if (spec.cells.is_some() || spec.image.is_some())
            && let Some(why) = undrawable(scene)
        {
            return Err(RenderError::Unsupported(why.to_owned()));
        }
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
        let mut view = self
            .views
            .remove(&spec.stream)
            .unwrap_or_else(|| View::new(&context, spec.samples));
        if view.targets.samples() != spec.samples {
            view.targets = SceneTargets::with_samples(&context, spec.samples);
        }
        let recorded = self.record(&mut encoder, scene, spec, &mut view);
        self.views.insert(spec.stream, view);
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
        let view = self.views.get_mut(&spec.stream);
        if let Some((ticket, view)) = job.cells.zip(view) {
            view.cells.submitted(ticket, &submission);
        }
        let invalid = switchy_async::owned::block_on(invalid.pop());
        let memory = switchy_async::owned::block_on(memory.pop());
        let error = invalid.or(memory);
        if let Some(error) = error {
            self.drop_job(job);
            // What it left in the buffers is not known.
            if let Some(view) = self.views.get_mut(&spec.stream) {
                view.cells.forget();
            }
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
