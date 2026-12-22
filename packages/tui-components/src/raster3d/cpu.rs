//! The backend that draws on the CPU: the reference every other is compared with.

use std::collections::{BTreeMap, VecDeque};
use std::num::NonZeroUsize;
use std::sync::Arc;

use bmux_cpu_dispatch::{Limit, tier_name, with_limit};
use bmux_tui::image::ImagePayload;

use super::backend::{BackendInfo, RenderBackend, RenderError, Ticket, Wait};
use super::encode::{CellPixels, Coloring, Diffusion, Grid, finish, samples_supported};
use super::frame::{ColorHold, FrameBuffer};
use super::output::{CellFrame, Dither, RenderSpec, Rendered};
use super::raster::RasterStats;
use super::scene::SceneList;
use super::tiles::{Job, Outputs, Tiles};

/// Uncollected frames kept before the oldest is dropped.
const MAX_WAITING: usize = 8;

/// Buffers of one kind kept for reuse: more than a presenter that holds the last two frames
/// while the next is drawn needs.
const MAX_SPARE: usize = 4;

/// The most threads used unless told otherwise: more gain little and take the machine from
/// everything else on it.
const MAX_THREADS: usize = 8;

/// Draws scenes on the CPU, always the same bits: what tests, digests and snapshots are made
/// with, and what is there where nothing else is.
///
/// It draws the frames waiting when one of them is collected, together, so
/// [`collect`](RenderBackend::collect) never answers "not yet", and views of one moment are best
/// all submitted before the first is collected.
///
/// Large frames are drawn on several threads and small ones on the caller's alone, with the
/// fastest kernels the CPU has. Neither ever changes a bit of the result, so
/// [`Self::threads`] and [`Self::simd`] are for leaving the machine to others and for
/// measuring.
#[derive(Debug, Default)]
pub struct CpuBackend {
    tiles: Tiles,
    /// The most threads to draw on; unset, as many as the machine has up to a limit.
    threads: Option<NonZeroUsize>,
    simd: Option<Limit>,
    submitted: u64,
    waiting: VecDeque<Waiting>,
    /// The frames being drawn, and where they wait; empty between draws.
    drawing: Vec<(usize, Buffers)>,
    /// What the last frame of each stream that holds colours showed.
    holds: BTreeMap<u32, ColorHold>,
    frames: Spares<FrameBuffer>,
    cells: Spares<CellFrame>,
    images: Spares<[u8]>,
    /// The cells' pixels of frames whose errors are diffused, and the errors.
    pixels: Vec<Vec<CellPixels>>,
    diffusion: Diffusion,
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

    /// Draw on at most `threads` threads, the caller's among them (`1`: on it alone). Unset, as
    /// many as the machine has, up to eight.
    #[must_use]
    pub const fn threads(mut self, threads: NonZeroUsize) -> Self {
        self.threads = Some(threads);
        self
    }

    /// Use at most `limit` of the CPU's vector instructions. Unset, what the process uses.
    #[must_use]
    pub const fn simd(mut self, limit: Limit) -> Self {
        self.simd = Some(limit);
        self
    }

    /// Split frames of any size among this backend's threads.
    #[cfg(test)]
    pub(super) const fn splitting_small_frames(mut self) -> Self {
        self.tiles.per_thread = 1;
        self
    }

    /// The most threads a frame is drawn on.
    fn most_threads(&self) -> usize {
        if cfg!(target_arch = "wasm32") {
            return 1;
        }
        self.threads.map_or_else(
            || {
                // simulation-safe: how many threads draw a frame never shows in it.
                std::thread::available_parallelism()
                    .map_or(1, NonZeroUsize::get)
                    .min(MAX_THREADS)
            },
            NonZeroUsize::get,
        )
    }

    /// The buffers to draw `scene` into for `spec`.
    fn buffers(&mut self, scene: Arc<SceneList>, spec: RenderSpec) -> Buffers {
        let size = scene.pixels();
        let hold = spec
            .cells
            .and_then(|options| {
                // Colours held for an earlier frame are of no use once one holds none.
                let hold = self.holds.remove(&spec.stream);
                (options.hold > 0).then(|| {
                    hold.filter(|hold| hold.threshold() == options.hold)
                        .unwrap_or_else(|| ColorHold::new(options.hold))
                })
            })
            .map(|mut hold| {
                let pixels = spec.cells.map_or(2, |options| {
                    let [columns, rows] = options.encoding.density();
                    usize::from(columns * rows)
                });
                hold.resize_for(scene.cells(), pixels);
                hold
            });
        let diffused = spec
            .cells
            .is_some_and(|options| options.inks().1 == Dither::ErrorDiffusion);
        let pixels = diffused.then(|| {
            let cells = scene.cells();
            let mut pixels = self.pixels.pop().unwrap_or_default();
            pixels.resize(
                usize::from(cells.width) * usize::from(cells.height),
                CellPixels::default(),
            );
            pixels
        });
        Buffers {
            frame: spec
                .frame
                .then(|| self.frames.take(|_| true).unwrap_or_default()),
            cells: spec
                .cells
                .map(|_| self.cells.take(|_| true).unwrap_or_default()),
            image: spec.image.map(|format| {
                let length =
                    usize::from(size.width) * usize::from(size.height) * format.bytes_per_pixel();
                self.images
                    .take(|bytes| bytes.len() == length)
                    .unwrap_or_else(|| std::iter::repeat_n(0, length).collect())
            }),
            hold,
            pixels,
            scene,
            spec,
        }
    }

    /// Diffuse the errors of `buffers`' cells, whose pixels are drawn, and encode them.
    fn diffuse(&mut self, buffers: &mut Buffers) {
        let Some(mut pixels) = buffers.pixels.take() else {
            return;
        };
        let cells = buffers.scene.cells();
        if let (Some(options), Some(frame)) = (&buffers.spec.cells, &mut buffers.cells)
            && let Some(frame) = Arc::get_mut(frame)
        {
            let grid = Grid::new(options.encoding, buffers.spec.samples);
            finish(
                &mut pixels,
                &mut self.diffusion,
                options.encoding,
                grid,
                usize::from(cells.width),
                &Coloring::new(options),
                frame.cells_mut(),
            );
        }
        self.pixels.push(pixels);
    }

    /// What was drawn into `buffers`, which are kept for reuse.
    fn rendered(&mut self, buffers: Buffers, stats: RasterStats) -> Rendered {
        let Buffers {
            scene,
            spec,
            frame,
            cells,
            hold,
            image,
            pixels: _,
        } = buffers;
        let mut rendered = Rendered::new(stats);
        if let Some(hold) = hold {
            self.holds.insert(spec.stream, hold);
        }
        if let Some(cells) = cells {
            self.cells.keep(&cells);
            rendered = rendered.with_cells(cells);
        }
        if let Some((bytes, format)) = image.zip(spec.image) {
            self.images.keep(&bytes);
            let size = scene.pixels();
            rendered = rendered.with_image(ImagePayload::Pixels {
                bytes,
                width: u32::from(size.width),
                height: u32::from(size.height),
                format,
            });
        }
        if let Some(frame) = frame {
            self.frames.keep(&frame);
            rendered = rendered.with_frame(frame);
        }
        rendered
    }

    /// Draw every frame submitted and not drawn, all at once but for frames whose cells follow
    /// others' of the same stream.
    fn draw_waiting(&mut self) {
        loop {
            let mut drawing = std::mem::take(&mut self.drawing);
            for index in 0..self.waiting.len() {
                let State::Submitted(scene, spec) = &self.waiting[index].state else {
                    continue;
                };
                let follows = |(_, before): &(usize, Buffers)| {
                    before.spec.cells.is_some() && before.spec.stream == spec.stream
                };
                if spec.cells.is_some() && drawing.iter().any(follows) {
                    break;
                }
                let (scene, spec) = (Arc::clone(scene), *spec);
                drawing.push((index, self.buffers(scene, spec)));
            }
            if drawing.is_empty() {
                self.drawing = drawing;
                return;
            }
            let scenes = drawing
                .iter()
                .map(|(_, buffers)| (&*buffers.scene, buffers.spec.samples));
            let threads = self.tiles.threads(scenes, self.most_threads());
            let jobs = drawing.iter_mut().map(|(_, buffers)| buffers.job());
            let tiles = &mut self.tiles;
            match self.simd {
                Some(limit) => with_limit(limit, || tiles.draw(jobs, threads)),
                None => tiles.draw(jobs, threads),
            }
            while let Some((index, mut buffers)) = drawing.pop() {
                match self.simd {
                    Some(limit) => with_limit(limit, || self.diffuse(&mut buffers)),
                    None => self.diffuse(&mut buffers),
                }
                let stats = self.tiles.stats[drawing.len()];
                self.waiting[index].state = State::Drawn(self.rendered(buffers, stats));
            }
            self.drawing = drawing;
        }
    }
}

/// A frame being drawn: buffers nothing else holds.
#[derive(Debug)]
struct Buffers {
    scene: Arc<SceneList>,
    spec: RenderSpec,
    frame: Option<Arc<FrameBuffer>>,
    cells: Option<Arc<CellFrame>>,
    hold: Option<ColorHold>,
    pixels: Option<Vec<CellPixels>>,
    image: Option<Arc<[u8]>>,
}

impl Buffers {
    fn job(&mut self) -> Job<'_> {
        Job {
            scene: &self.scene,
            samples: self.spec.samples,
            outputs: Outputs {
                frame: self.frame.as_mut().and_then(Arc::get_mut),
                cells: self
                    .cells
                    .as_mut()
                    .and_then(Arc::get_mut)
                    .zip(self.spec.cells),
                hold: self.hold.as_mut(),
                pixels: self.pixels.as_deref_mut(),
                image: self
                    .image
                    .as_mut()
                    .and_then(Arc::get_mut)
                    .zip(self.spec.image),
            },
        }
    }
}

impl RenderBackend for CpuBackend {
    fn info(&self) -> BackendInfo {
        let tier = self
            .simd
            .map_or_else(tier_name, |limit| with_limit(limit, tier_name));
        let threads = match self.most_threads() {
            1 => "1 thread".to_owned(),
            threads => format!("up to {threads} threads"),
        };
        BackendInfo::new("CPU", format!("{tier}, {threads}"), false)
    }

    fn supports(&self, spec: &RenderSpec) -> Result<(), RenderError> {
        samples_supported(spec.samples)
    }

    fn submit(&mut self, scene: &Arc<SceneList>, spec: &RenderSpec) -> Result<Ticket, RenderError> {
        self.supports(spec)?;
        if let Some(options) = &spec.cells {
            let [columns, rows] = options.encoding.density();
            let (cells, pixels) = (scene.cells(), scene.pixels());
            let wanted = [
                cells.width.checked_mul(columns),
                cells.height.checked_mul(rows),
            ];
            if wanted != [Some(pixels.width), Some(pixels.height)] {
                return Err(RenderError::Unsupported(format!(
                    "{:?} cells need a view of {columns} x {rows} pixels per cell, not {} x {} \
                     pixels for {} x {} cells",
                    options.encoding, pixels.width, pixels.height, cells.width, cells.height
                )));
            }
        }
        let [across, down] = spec.samples;
        let pixels = scene.pixels();
        let sides = [
            pixels.width.checked_mul(across),
            pixels.height.checked_mul(down),
        ];
        if sides.contains(&None) || sides[1] == Some(u16::MAX) {
            return Err(RenderError::Unsupported(format!(
                "{} x {} pixels of {across} x {down} samples",
                pixels.width, pixels.height
            )));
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
        self.draw_waiting();
        match self.waiting.remove(position).map(|waiting| waiting.state) {
            Some(State::Drawn(rendered)) => Ok(Some(rendered)),
            _ => Err(RenderError::UnknownTicket),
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
