//! The backend that draws on the CPU: the reference every other is compared with.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use bmux_tui::geometry::Size;
use bmux_tui::image::{ImagePayload, ImagePixelFormat};

use super::backend::{BackendInfo, RenderBackend, RenderError, Ticket, Wait};
use super::frame::{ColorHold, FrameBuffer, unpack};
use super::output::{CellEncoding, CellFrame, CellOptions, RasterCell, RenderSpec, Rendered};
use super::raster::Rasterizer;
use super::scene::{Draw, SceneList};

/// Uncollected frames kept before the oldest is dropped.
const MAX_WAITING: usize = 8;

/// Buffers of one kind kept for reuse: more than a presenter that holds the last two frames
/// while the next is drawn needs.
const MAX_SPARE: usize = 4;

/// Draws scenes on the CPU, always the same bits: what tests, digests and snapshots are made
/// with, and what is there where nothing else is.
///
/// It draws the frames waiting when one of them is collected, so
/// [`collect`](RenderBackend::collect) never answers "not yet".
#[derive(Debug, Default)]
pub struct CpuBackend {
    raster: Rasterizer,
    submitted: u64,
    waiting: VecDeque<Waiting>,
    /// What the last frame of each stream that holds colours showed.
    holds: BTreeMap<u32, ColorHold>,
    /// Drawn into when the caller did not ask for the pixels.
    scratch: FrameBuffer,
    /// Rows on their way out.
    rows: Vec<u32>,
    frames: Spares<FrameBuffer>,
    cells: Spares<CellFrame>,
    images: Spares<[u8]>,
}

/// A frame submitted and not collected.
#[derive(Debug)]
struct Waiting {
    ticket: Ticket,
    state: State,
}

#[derive(Debug)]
enum State {
    Submitted(Arc<SceneList>, RenderSpec),
    Drawn(Rendered),
}

impl CpuBackend {
    /// A backend with no buffers yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Draw `scene` and make what `spec` asks for.
    fn draw(&mut self, scene: &SceneList, spec: &RenderSpec) -> Rendered {
        let mut kept = spec
            .frame
            .then(|| self.frames.take(|_| true).unwrap_or_default());
        let frame = kept
            .as_mut()
            .and_then(Arc::get_mut)
            .unwrap_or(&mut self.scratch);
        rasterize(&mut self.raster, scene, frame);
        let mut rendered = Rendered::new(self.raster.stats());
        if let Some(options) = spec.cells {
            let mut cells = self.cells.take(|_| true).unwrap_or_default();
            if let Some(cells) = Arc::get_mut(&mut cells) {
                let hold = (options.hold > 0).then(|| {
                    let hold = self.holds.entry(spec.stream).or_default();
                    if hold.threshold() != options.hold {
                        *hold = ColorHold::new(options.hold);
                    }
                    hold.resize(scene.cells());
                    hold
                });
                to_cells(scene, frame, options, hold, &mut self.rows, cells);
            }
            self.cells.keep(&cells);
            rendered = rendered.with_cells(cells);
            if options.hold == 0 {
                self.holds.remove(&spec.stream);
            }
        }
        if let Some(format) = spec.image {
            let size = scene.pixels();
            let length =
                usize::from(size.width) * usize::from(size.height) * format.bytes_per_pixel();
            let mut bytes = self
                .images
                .take(|bytes| bytes.len() == length)
                .unwrap_or_else(|| std::iter::repeat_n(0, length).collect());
            if let Some(bytes) = Arc::get_mut(&mut bytes) {
                to_image(scene, frame, format, &mut self.rows, bytes);
            }
            self.images.keep(&bytes);
            rendered = rendered.with_image(ImagePayload::Pixels {
                bytes,
                width: u32::from(size.width),
                height: u32::from(size.height),
                format,
            });
        }
        if let Some(frame) = kept {
            self.frames.keep(&frame);
            rendered = rendered.with_frame(frame);
        }
        rendered
    }
}

impl RenderBackend for CpuBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo::new("CPU", "1 thread", false)
    }

    fn supports(&self, _spec: &RenderSpec) -> Result<(), RenderError> {
        Ok(())
    }

    fn submit(&mut self, scene: &Arc<SceneList>, spec: &RenderSpec) -> Result<Ticket, RenderError> {
        self.supports(spec)?;
        if let Some(options) = &spec.cells {
            let [columns, rows] = options.encoding.density();
            let (cells, pixels) = (scene.cells(), scene.pixels());
            let wanted = Size::new(
                cells.width.saturating_mul(columns),
                cells.height.saturating_mul(rows),
            );
            if pixels != wanted {
                return Err(RenderError::Unsupported(format!(
                    "{:?} cells need a view of {} x {} pixels, not {} x {}",
                    options.encoding, wanted.width, wanted.height, pixels.width, pixels.height
                )));
            }
        }
        if self.waiting.len() >= MAX_WAITING {
            self.waiting.pop_front();
        }
        self.submitted += 1;
        let ticket = Ticket::new(self.submitted);
        self.waiting.push_back(Waiting {
            ticket,
            state: State::Submitted(Arc::clone(scene), *spec),
        });
        Ok(ticket)
    }

    fn collect(&mut self, ticket: Ticket, _wait: Wait) -> Result<Option<Rendered>, RenderError> {
        let position = self
            .waiting
            .iter()
            .position(|waiting| waiting.ticket == ticket)
            .ok_or(RenderError::UnknownTicket)?;
        for index in 0..self.waiting.len() {
            let drawn = match &self.waiting[index].state {
                State::Submitted(scene, spec) => {
                    let (scene, spec) = (Arc::clone(scene), *spec);
                    self.draw(&scene, &spec)
                }
                State::Drawn(_) => continue,
            };
            self.waiting[index].state = State::Drawn(drawn);
        }
        match self.waiting.remove(position).map(|waiting| waiting.state) {
            Some(State::Drawn(rendered)) => Ok(Some(rendered)),
            _ => Err(RenderError::UnknownTicket),
        }
    }
}

/// Draw everything of `scene` but its finish into `frame`.
fn rasterize(raster: &mut Rasterizer, scene: &SceneList, frame: &mut FrameBuffer) {
    let environment = scene.environment();
    let Some(view) = scene.view() else {
        frame.resize_pixels(scene.pixels());
        frame.clear(environment.sky);
        raster.reset_stats();
        return;
    };
    raster.begin(frame, view, environment);
    for draw in scene.draws() {
        match draw {
            Draw::Mesh(draw) => {
                let (mesh, instance) = (&draw.mesh, &draw.instance);
                raster.draw_dithered(frame, view, environment, mesh, instance, draw.coverage);
            }
            Draw::Quad(draw) => raster.draw_textured(
                frame,
                view,
                environment,
                &draw.quad,
                &draw.texture,
                &draw.material,
                draw.tag,
            ),
            Draw::Sprite(sprite) => raster.draw_sprite(frame, view, environment, sprite),
            Draw::Streak(streak) => raster.draw_streak(frame, view, environment, streak),
        }
    }
    raster.light(frame, view, environment, scene.lights());
    raster.finish(frame, environment);
}

/// Add the finished colours of row `y` of `frame` to `out`.
fn finish_row(scene: &SceneList, frame: &FrameBuffer, y: u16, out: &mut Vec<u32>) {
    let (colors, depth) = frame.row(y);
    let start = out.len();
    out.extend_from_slice(colors);
    scene
        .finish()
        .apply(frame.pixels(), y, 0, &mut out[start..], depth);
}

/// `frame` finished and encoded into `cells`, through `hold`. `rows` is scratch.
fn to_cells(
    scene: &SceneList,
    frame: &FrameBuffer,
    options: CellOptions,
    mut hold: Option<&mut ColorHold>,
    rows: &mut Vec<u32>,
    cells: &mut CellFrame,
) {
    let size = scene.cells();
    let width = usize::from(size.width).max(1);
    let out = cells.reset(size, options.encoding);
    match options.encoding {
        CellEncoding::HalfBlocks => {}
    }
    for (y, out) in (0_u16..).zip(out.chunks_exact_mut(width)) {
        let (upper_y, lower_y) = (y * 2, y * 2 + 1);
        rows.clear();
        finish_row(scene, frame, upper_y, rows);
        finish_row(scene, frame, lower_y, rows);
        let (upper, lower) = rows.split_at(width);
        let tags = frame.row_tags(upper_y).iter().zip(frame.row_tags(lower_y));
        for (((x, cell), (&upper, &lower)), (&upper_tag, &lower_tag)) in
            (0_u16..).zip(out).zip(upper.iter().zip(lower)).zip(tags)
        {
            let mut colors = [unpack(upper), unpack(lower)];
            if let Some(hold) = hold.as_deref_mut() {
                colors = hold.hold(x, y, colors);
            }
            let foreground = options.paint.color(colors[0], x, upper_y);
            let background = options.paint.color(colors[1], x, lower_y);
            *cell = RasterCell {
                pattern: u8::from(foreground != background),
                foreground,
                background,
                tags: [upper_tag, lower_tag],
            };
        }
    }
}

/// `frame` finished into `bytes` in `format`. `row` is scratch.
fn to_image(
    scene: &SceneList,
    frame: &FrameBuffer,
    format: ImagePixelFormat,
    row: &mut Vec<u32>,
    bytes: &mut [u8],
) {
    let stride = (usize::from(frame.pixels().width) * format.bytes_per_pixel()).max(1);
    for (y, out) in (0_u16..).zip(bytes.chunks_exact_mut(stride)) {
        row.clear();
        finish_row(scene, frame, y, row);
        if format.bytes_per_pixel() == 4 {
            for (out, color) in out.as_chunks_mut::<4>().0.iter_mut().zip(&*row) {
                *out = color.to_le_bytes();
            }
        } else {
            for (out, color) in out.as_chunks_mut::<3>().0.iter_mut().zip(&*row) {
                let [red, green, blue, _] = color.to_le_bytes();
                *out = [red, green, blue];
            }
        }
    }
}

/// Buffers given to callers, taken back once nothing else holds them.
#[derive(Debug)]
struct Spares<T: ?Sized>(VecDeque<Arc<T>>);

impl<T: ?Sized> Default for Spares<T> {
    fn default() -> Self {
        Self(VecDeque::new())
    }
}

impl<T: ?Sized> Spares<T> {
    /// A buffer nobody holds that `fits`. Free ones that do not fit are let go.
    fn take(&mut self, fits: impl Fn(&T) -> bool) -> Option<Arc<T>> {
        self.0
            .retain_mut(|spare| Arc::get_mut(spare).is_none_or(|spare| fits(spare)));
        let free = self
            .0
            .iter_mut()
            .position(|spare| Arc::get_mut(spare).is_some())?;
        self.0.remove(free)
    }

    /// Remember `buffer`, about to be given out.
    fn keep(&mut self, buffer: &Arc<T>) {
        if self.0.len() >= MAX_SPARE {
            self.0.pop_front();
        }
        self.0.push_back(Arc::clone(buffer));
    }
}
