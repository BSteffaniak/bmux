//! Terminal cells made on the GPU, and only those that changed read back.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use bmux_color::ansi::XTERM_16;
use bmux_gpu::wgpu;
use bmux_gpu::{GpuContext, ReadbackError, ReadbackRing};
use bmux_tui::geometry::Size;
use bmux_tui::style::Color;
use bmux_tui_components::raster3d::{
    CellEncoding, CellFrame, CellOptions, Dither, Palette, RasterCell, RenderError,
};
use wgpu::{BufferBindingType, BufferUsages};

use crate::pipelines::{buffer, compute_bindings, compute_pipeline, texture, written};
use crate::renderer::one_line;
use crate::words::packed;

// The flags of `cells.wgsl`.
const ALL: u32 = 1;
const ORDERED: u32 = 2;
const DOTS: u32 = 4;
const HOLD: u32 = 8;
const FRESH: u32 = 16;

const SETTINGS_WORDS: usize = 36;

/// Bytes of the output before its cells.
const HEADER: u64 = 16;

/// Bytes of a cell where every one is given, and where those that changed are.
const CELL: u64 = 16;
const CHANGE: u64 = 20;

/// Bytes of what a cell holds: eight pixels.
const HELD: u64 = 32;

/// Outputs in flight above which the next is of every cell, so that those before it need not
/// be read.
const MOST_IN_FLIGHT: usize = 16;

/// Outputs kept for reuse.
const MOST_SPARE: usize = 4;

/// The dither `options` come to, as `CellEncoder` has it.
pub fn dither(options: &CellOptions) -> Dither {
    match options.paint.palette {
        Palette::TrueColor => Dither::None,
        Palette::Xterm256 { dither: true } if options.dither == Dither::None => Dither::Ordered,
        Palette::Xterm256 { .. } | Palette::Ansi16 => options.dither,
    }
}

/// How the shader numbers the palettes, which is also what a cell's colours mean.
pub const fn palette(palette: Palette) -> u32 {
    match palette {
        Palette::TrueColor => 0,
        Palette::Xterm256 { .. } => 1,
        Palette::Ansi16 => 2,
    }
}

/// Whether the GPU makes cells as `options` say.
///
/// # Errors
///
/// Why it does not.
pub fn supported(options: &CellOptions) -> Result<(), RenderError> {
    if dither(options) == Dither::ErrorDiffusion {
        return Err(RenderError::Unsupported(
            "error diffusion takes the pixels one after another, which only the CPU does"
                .to_owned(),
        ));
    }
    Ok(())
}

/// What a view was drawn into, for its cells: textures of one texel per sample.
#[derive(Debug, Clone, Copy)]
pub struct DrawnSamples<'t> {
    /// The colours (`Rgba8Unorm`), finished.
    pub colors: &'t wgpu::TextureView,
    /// The tags (`R32Uint`).
    pub tags: &'t wgpu::TextureView,
    /// The view in cells.
    pub cells: Size,
    /// Samples per pixel, across and down.
    pub samples: [u16; 2],
}

/// Makes cells of drawn views on one context: what
/// [`CellEncoder`](bmux_tui_components::raster3d::CellEncoder) makes of the same samples, bit
/// for bit.
#[derive(Debug)]
pub struct GpuCells {
    context: GpuContext,
    encode_layout: wgpu::BindGroupLayout,
    average_layout: wgpu::BindGroupLayout,
    encode: wgpu::ComputePipeline,
    average: wgpu::ComputePipeline,
}

/// The cells of one view from frame to frame: what the GPU last made of it, and what of that
/// has been read.
///
/// Frames read back may be a list of the cells that changed since the frame before. So frames
/// are put together in the order they were made, whatever order they are asked for in, and a
/// frame nobody wants is still read if a later one builds on it.
#[derive(Debug)]
pub struct CellStream {
    context: GpuContext,
    /// The last cells made, and what of them is kept for `CellOptions::hold`.
    cells: Option<wgpu::Buffer>,
    held: Option<wgpu::Buffer>,
    /// `held` of a preview, which must not change the stream's.
    preview: Option<wgpu::Buffer>,
    made: Option<Made>,
    /// The size, the pixels per cell and the threshold `held` is for.
    held_for: Option<(Size, [u16; 2], u8)>,
    /// How many cells changed in the frame read last.
    changed: Option<u32>,
    /// Frames made and not read, the oldest first.
    flying: VecDeque<Flying>,
    /// The frame read last, which those flying build on.
    grid: Option<Arc<CellFrame>>,
    /// Frames read on the way to a later one.
    read: BTreeMap<u64, Arc<CellFrame>>,
    spare: Vec<Output>,
    serial: u64,
    bytes: u64,
}

/// What cells are: only of the same can one frame's be compared with another's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Made {
    size: Size,
    encoding: CellEncoding,
    palette: u32,
}

/// Where a frame's cells are written, and how they are read back.
#[derive(Debug)]
struct Output {
    buffer: wgpu::Buffer,
    ring: ReadbackRing<1>,
}

#[derive(Debug)]
struct Flying {
    serial: u64,
    wanted: bool,
    made: Made,
    /// Whether it has every cell.
    all: bool,
    /// Whether how many cells changed says something of the next frame.
    counted: bool,
    /// How many changed cells are on their way.
    room: u32,
    output: Output,
    ticket: bmux_gpu::Ticket,
}

/// A frame of a [`CellStream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CellTicket(u64);

fn area(size: Size) -> u32 {
    u32::from(size.width) * u32::from(size.height)
}

fn failed(why: &str) -> RenderError {
    RenderError::Failed(why.to_owned())
}

fn settings(drawn: &DrawnSamples<'_>, options: &CellOptions, flags: u32) -> [u32; SETTINGS_WORDS] {
    let density = options.encoding.density().map(u32::from);
    let count = density[0] * density[1];
    // A multiple of every `a * (count - a)`, and what is dropped to stay within 32 bits.
    let (multiple, shift) = match count {
        4 => (12, 0),
        6 => (360, 0),
        8 => (1680, 2),
        _ => (0, 0),
    };
    let mut words = [0; SETTINGS_WORDS];
    words[..12].copy_from_slice(&[
        u32::from(drawn.cells.width),
        u32::from(drawn.cells.height),
        density[0],
        density[1],
        u32::from(drawn.samples[0]),
        u32::from(drawn.samples[1]),
        flags,
        palette(options.paint.palette),
        u32::from(options.paint.quantize),
        u32::from(options.hold),
        shift,
        0,
    ]);
    for (pixels, weight) in (1..count).zip(&mut words[13..20]) {
        *weight = multiple / (pixels * (count - pixels));
    }
    for (word, color) in words[20..].iter_mut().zip(options.ansi.unwrap_or(XTERM_16)) {
        *word = packed([color.r, color.g, color.b, 0]);
    }
    words
}

impl GpuCells {
    /// The shaders on `context`. This compiles them, which may take a while.
    ///
    /// # Errors
    ///
    /// [`RenderError::Unsupported`] when the device cannot run them.
    pub fn new(context: &GpuContext) -> Result<Self, RenderError> {
        let device = context.device();
        let invalid = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let uniform = buffer(BufferBindingType::Uniform);
        let storage = buffer(BufferBindingType::Storage { read_only: false });
        let colors = texture(wgpu::TextureSampleType::Float { filterable: false });
        let tags = texture(wgpu::TextureSampleType::Uint);
        let encode_layout = compute_bindings(
            device,
            "raster3d cells",
            &[
                (0, uniform),
                (1, colors),
                (2, tags),
                (3, storage),
                (4, storage),
                (5, storage),
            ],
        );
        let average_layout = compute_bindings(
            device,
            "raster3d average",
            &[(0, uniform), (1, colors), (6, written())],
        );
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("raster3d cells"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/cells.wgsl").into()),
        });
        let pipeline =
            |entry, layout| compute_pipeline(device, "raster3d cells", &shader, entry, layout, &[]);
        let made = Self {
            context: context.clone(),
            encode: pipeline("encode", &encode_layout),
            average: pipeline("average", &average_layout),
            encode_layout,
            average_layout,
        };
        if let Some(error) = switchy_async::owned::block_on(invalid.pop()) {
            return Err(RenderError::Unsupported(one_line(&error)));
        }
        Ok(made)
    }

    fn uniform(&self, words: &[u32]) -> wgpu::Buffer {
        use wgpu::util::DeviceExt as _;

        self.context
            .device()
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("raster3d cell settings"),
                contents: bytemuck::cast_slice(words),
                usage: BufferUsages::UNIFORM,
            })
    }

    fn pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::ComputePipeline,
        layout: &wgpu::BindGroupLayout,
        entries: &[(u32, wgpu::BindingResource<'_>)],
        size: Size,
    ) {
        let entries: Vec<_> = entries
            .iter()
            .map(|(binding, resource)| wgpu::BindGroupEntry {
                binding: *binding,
                resource: resource.clone(),
            })
            .collect();
        let bound = self
            .context
            .device()
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("raster3d cells"),
                layout,
                entries: &entries,
            });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("raster3d cells"),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bound, &[]);
        pass.dispatch_workgroups(
            u32::from(size.width).div_ceil(8),
            u32::from(size.height).div_ceil(8),
            1,
        );
    }

    /// Record making `drawn`'s cells as the next frame of `stream`, and reading back those that
    /// changed ([`CellOptions::diff_readback`]) or all of them.
    ///
    /// A `preview` leaves what the stream holds for [`CellOptions::hold`] as it is.
    ///
    /// Submit it and tell [`CellStream::submitted`], or [`CellStream::forget`] if it is not
    /// submitted.
    ///
    /// # Errors
    ///
    /// * [`RenderError::Unsupported`] for [`Dither::ErrorDiffusion`], or more cells than the
    ///   device's buffers hold
    pub fn encode(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        stream: &mut CellStream,
        drawn: &DrawnSamples<'_>,
        options: &CellOptions,
        preview: bool,
    ) -> Result<CellTicket, RenderError> {
        supported(options)?;
        if stream.context.id() != self.context.id() {
            return Err(failed("cells of another GPU context"));
        }
        let count = area(drawn.cells);
        let limit = self.context.device().limits();
        if count == 0
            || u64::from(count) * HELD > limit.max_storage_buffer_binding_size
            || u64::from(count) * HELD > limit.max_buffer_size
        {
            return Err(RenderError::Unsupported(format!("{count} cells on a GPU")));
        }
        let kept = preview.then(|| {
            let own = stream.preview.take();
            (std::mem::replace(&mut stream.held, own), stream.held_for)
        });
        let plan = stream.plan(drawn.cells, options);
        if let Some((Some(from), _)) = &kept
            && let Some(to) = &stream.held
            && plan.flags & (HOLD | FRESH) == HOLD
        {
            encoder.copy_buffer_to_buffer(from, 0, to, 0, Some(u64::from(count) * HELD));
        }
        let mut output = stream.output(count);
        encoder.clear_buffer(&output.buffer, 0, Some(HEADER));
        let uniform = self.uniform(&settings(drawn, options, plan.flags));
        let (Some(cells), Some(held)) = (&stream.cells, &stream.held) else {
            return Err(failed("no buffer for the cells"));
        };
        self.pass(
            encoder,
            &self.encode,
            &self.encode_layout,
            &[
                (0, uniform.as_entire_binding()),
                (1, wgpu::BindingResource::TextureView(drawn.colors)),
                (2, wgpu::BindingResource::TextureView(drawn.tags)),
                (3, cells.as_entire_binding()),
                (4, output.buffer.as_entire_binding()),
                (5, held.as_entire_binding()),
            ],
            drawn.cells,
        );
        if let Some((held, held_for)) = kept {
            stream.preview = std::mem::replace(&mut stream.held, held);
            stream.held_for = held_for;
        }
        let size = HEADER
            + if plan.all {
                u64::from(count) * CELL
            } else {
                u64::from(plan.room) * CHANGE
            };
        let Some(ticket) = output.ring.copy_buffer(encoder, &output.buffer, 0, size) else {
            stream.forget();
            return Err(failed("no readback buffer"));
        };
        stream.bytes += size;
        stream.serial += 1;
        stream.flying.push_back(Flying {
            serial: stream.serial,
            wanted: true,
            made: plan.made,
            all: plan.all,
            counted: plan.counted,
            room: plan.room,
            output,
            ticket,
        });
        Ok(CellTicket(stream.serial))
    }

    /// Record averaging the samples of `from`, `samples` to a pixel, into `to` (`Rgba8Unorm`), a
    /// texel per pixel of a view of `pixels`: as the CPU rounds.
    pub fn average(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        from: &wgpu::TextureView,
        samples: [u16; 2],
        to: &wgpu::TextureView,
        pixels: Size,
    ) {
        let mut words = [0; SETTINGS_WORDS];
        words[..6].copy_from_slice(&[
            u32::from(pixels.width),
            u32::from(pixels.height),
            1,
            1,
            u32::from(samples[0]),
            u32::from(samples[1]),
        ]);
        let uniform = self.uniform(&words);
        self.pass(
            encoder,
            &self.average,
            &self.average_layout,
            &[
                (0, uniform.as_entire_binding()),
                (1, wgpu::BindingResource::TextureView(from)),
                (6, wgpu::BindingResource::TextureView(to)),
            ],
            pixels,
        );
    }
}

/// How the next frame is made.
struct Plan {
    made: Made,
    flags: u32,
    all: bool,
    counted: bool,
    room: u32,
}

impl CellStream {
    /// A stream without a frame.
    #[must_use]
    pub fn new(context: &GpuContext) -> Self {
        Self {
            context: context.clone(),
            cells: None,
            held: None,
            preview: None,
            made: None,
            held_for: None,
            changed: None,
            flying: VecDeque::new(),
            grid: None,
            read: BTreeMap::new(),
            spare: Vec::new(),
            serial: 0,
            bytes: 0,
        }
    }

    /// Bytes read back so far.
    #[must_use]
    pub const fn bytes_read(&self) -> u64 {
        self.bytes
    }

    fn storage(&self, label: &str, size: u64) -> wgpu::Buffer {
        self.context
            .device()
            .create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage: BufferUsages::STORAGE | BufferUsages::COPY_SRC | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
    }

    /// Decide how the next frame is made and read, and have what it is made in.
    fn plan(&mut self, size: Size, options: &CellOptions) -> Plan {
        let count = area(size);
        let made = Made {
            size,
            encoding: options.encoding,
            palette: palette(options.paint.palette),
        };
        let comparable = self.made.replace(made) == Some(made);
        // Cells of another meaning may have the same bits, but then all of them are sent.
        let fits = |buffer: &Option<wgpu::Buffer>, size| {
            buffer.as_ref().is_some_and(|buffer| buffer.size() >= size)
        };
        let bytes = u64::from(count) * CELL;
        if !fits(&self.cells, bytes) {
            self.cells = Some(self.storage("raster3d cells", bytes));
        }
        let mut flags = 0;
        if dither(options) == Dither::Ordered {
            flags |= ORDERED;
        }
        if options.encoding == CellEncoding::Braille {
            flags |= DOTS;
        }
        if options.hold > 0 {
            flags |= HOLD;
            let wanted = (size, options.encoding.density(), options.hold);
            if self.held_for.replace(wanted) != Some(wanted) {
                flags |= FRESH;
            }
        } else {
            self.held_for = None;
        }
        let bytes = if options.hold > 0 {
            u64::from(count) * HELD
        } else {
            HELD
        };
        if !fits(&self.held, bytes) {
            self.held = Some(self.storage("raster3d held pixels", bytes));
        }
        // Room for a quarter more than changed last, and a sixteenth of the view.
        let expected = self.changed.unwrap_or(count);
        let room = (expected.saturating_add(expected / 4) + count / 16 + 1).min(count);
        let all = !options.diff_readback
            || !comparable
            || self.flying.len() >= MOST_IN_FLIGHT
            // What nobody waits for would have to be read for this one.
            || (self.flying.is_empty() && self.grid.is_none())
            || u64::from(room) * CHANGE >= u64::from(count) * CELL;
        if all {
            flags |= ALL;
        }
        Plan {
            made,
            flags,
            all,
            counted: comparable,
            room,
        }
    }

    fn output(&mut self, count: u32) -> Output {
        let size = HEADER + u64::from(count) * CHANGE;
        while let Some(output) = self.spare.pop() {
            if output.buffer.size() >= size {
                return output;
            }
        }
        Output {
            buffer: self.storage("raster3d changed cells", size),
            ring: ReadbackRing::new(&self.context, "raster3d cells readback"),
        }
    }

    /// The encoder holding `ticket`'s frame was submitted.
    pub fn submitted(&mut self, ticket: CellTicket, submission: &wgpu::SubmissionIndex) {
        if let Some(flying) = self
            .flying
            .iter_mut()
            .find(|flying| flying.serial == ticket.0)
        {
            flying
                .output
                .ring
                .submitted(&flying.ticket, submission.clone());
        }
    }

    /// Forget every frame that is not read, and what the last one was: for one that was recorded
    /// but not submitted, or failed. The next frame is read whole.
    pub fn forget(&mut self) {
        // Their buffers go with them: they may be written yet.
        self.flying.clear();
        self.grid = None;
        self.made = None;
        self.held_for = None;
        self.changed = None;
    }

    /// Nobody will ask for `ticket`'s frame.
    pub fn give_up(&mut self, ticket: CellTicket) {
        self.read.remove(&ticket.0);
        for flying in &mut self.flying {
            if flying.serial == ticket.0 {
                flying.wanted = false;
            }
        }
        // What is before a frame with every cell is not needed for those after it.
        let wanted = self.flying.iter().position(|flying| flying.wanted);
        let end = wanted.map_or(self.flying.len(), |wanted| {
            let whole = self.flying.iter().take(wanted + 1).rposition(|f| f.all);
            whole.unwrap_or(0)
        });
        if end > 0 {
            self.flying.drain(..end);
            self.grid = None;
        }
    }

    /// Whether [`Self::collect`] has `ticket`'s frame without waiting for the GPU, as far as the
    /// device has said when it was last polled.
    #[must_use]
    pub fn arrived(&self, ticket: CellTicket) -> bool {
        self.flying
            .iter()
            .take_while(|flying| flying.serial <= ticket.0)
            .all(|flying| flying.output.ring.arrived(&flying.ticket))
    }

    /// The cells of `ticket`'s frame, waiting up to `timeout` for each that it builds on.
    ///
    /// # Errors
    ///
    /// * If the GPU does not answer, its device is lost, or the frame was collected, given up or
    ///   lost with one before it. The next frame is then read whole.
    pub fn collect(
        &mut self,
        ticket: CellTicket,
        timeout: Duration,
    ) -> Result<Arc<CellFrame>, ReadbackError> {
        if let Some(frame) = self.read.remove(&ticket.0) {
            return Ok(frame);
        }
        let asked = |flying: &Flying| flying.serial == ticket.0 && flying.wanted;
        if !self.flying.iter().any(asked) {
            return Err(ReadbackError::Unknown);
        }
        while let Some(flying) = self.flying.pop_front() {
            let (serial, wanted) = (flying.serial, flying.wanted);
            let frame = match self.apply(flying, timeout) {
                Ok(frame) => frame,
                Err(error) => {
                    self.forget();
                    return Err(error);
                }
            };
            if serial == ticket.0 {
                return Ok(frame);
            }
            if wanted {
                self.read.insert(serial, frame);
            }
        }
        Err(ReadbackError::Unknown)
    }

    /// Read `flying` over the frame before it.
    fn apply(
        &mut self,
        flying: Flying,
        timeout: Duration,
    ) -> Result<Arc<CellFrame>, ReadbackError> {
        let Flying {
            made,
            all,
            counted,
            room,
            mut output,
            ticket,
            ..
        } = flying;
        let mut grid = match self.grid.take() {
            // Someone may still show it.
            Some(mut grid) if all => {
                if Arc::get_mut(&mut grid).is_none() {
                    grid = Arc::default();
                }
                grid
            }
            Some(grid) => grid,
            None if all => Arc::default(),
            None => return Err(ReadbackError::Unknown),
        };
        let cells = Arc::make_mut(&mut grid).reset(made.size, made.encoding);
        let count = output.ring.wait(ticket, timeout, |read| {
            let (header, body) = words(read.bytes).split_at(4);
            if all {
                for (cell, words) in cells.iter_mut().zip(body.as_chunks().0) {
                    *cell = decoded(words, made.palette);
                }
            } else {
                change(cells, body, header[0], made.palette);
            }
            u32::from_le_bytes(header[0])
        })?;
        if !all && count > room {
            // More changed than there was room for: the rest is still there.
            let (from, size) = (
                HEADER + u64::from(room) * CHANGE,
                u64::from(count - room) * CHANGE,
            );
            let mut encoder = self
                .context
                .device()
                .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            let ticket = output
                .ring
                .copy_buffer(&mut encoder, &output.buffer, from, size)
                .ok_or(ReadbackError::Unknown)?;
            let submission = self.context.queue().submit([encoder.finish()]);
            output.ring.submitted(&ticket, submission);
            self.bytes += size;
            output.ring.wait(ticket, timeout, |read| {
                let rest = (count - room).to_le_bytes();
                change(cells, words(read.bytes), rest, made.palette);
            })?;
        }
        self.changed = counted.then_some(count);
        if self.spare.len() < MOST_SPARE {
            self.spare.push(output);
        }
        self.grid = Some(Arc::clone(&grid));
        Ok(grid)
    }
}

const fn words(bytes: &[u8]) -> &[[u8; 4]] {
    bytes.as_chunks().0
}

/// Put the first `count` of `changes` in their places.
fn change(cells: &mut [RasterCell], changes: &[[u8; 4]], count: [u8; 4], palette: u32) {
    let count = usize::try_from(u32::from_le_bytes(count)).unwrap_or(usize::MAX);
    for [number, cell @ ..] in changes.as_chunks::<5>().0.iter().take(count) {
        let number = usize::try_from(u32::from_le_bytes(*number)).unwrap_or(usize::MAX);
        if let Some(place) = cells.get_mut(number) {
            *place = decoded(cell, palette);
        }
    }
}

/// The cell the shader wrote as `words`.
#[inline]
fn decoded(words: &[[u8; 4]; 4], palette: u32) -> RasterCell {
    let color = |[first, green, blue, _]: [u8; 4]| match palette {
        0 => Color::Rgb(first, green, blue),
        1 => Color::Indexed(first),
        _ => Color::ANSI_16[usize::from(first & 15)],
    };
    let [foreground, background, upper, lower] = *words;
    RasterCell {
        pattern: foreground[3],
        foreground: color(foreground),
        background: color(background),
        tags: [upper, lower].map(u32::from_le_bytes),
    }
}
