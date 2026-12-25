//! Drawing a recorded scene tile by tile: every prim that touches a tile, then its lights, fog
//! and finish, then its share of the outputs, while its pixels are in the cache.
//!
//! A tile draws its prims in the order the scene recorded them, and nothing a pixel becomes
//! depends on another pixel, so the result is that of drawing the whole frame step by step.

use std::iter;
use std::ops::{Deref, Range};
use std::slice::ChunksMut;

use bmux_cpu_dispatch::{Limit, with_limit};
use bmux_tui::geometry::Size;
use bmux_tui::image::ImagePixelFormat;
use switchy_thread::sync::atomic::{AtomicU64, Ordering};
use switchy_thread::sync::{Condvar, LockResult, Mutex, PoisonError, RwLock};
use switchy_thread::thread;

use super::effects::{LightTile, Lights, light_window};
use super::encode::{CellPixels, Coloring, Grid, encode_row, hold_row, resolve_row};
use super::fill::{self, Prim, Target};
use super::frame::{ColorHold, FrameBuffer, Palette, held, pack, unpack};
use super::output::{CellEncoding, CellFrame, CellOptions, Dither, RasterCell};
use super::placements::Standing;
use super::raster::{Geometry, RasterStats, scene_prims};
use super::scene::{Draw, SceneList};
use super::view::View;

/// A tile's size in pixels: multiples of the light's tiles, whole cells, and small enough that
/// its colours, depths and tags fit the first cache but for a little.
const WIDTH: usize = 64;
const HEIGHT: usize = 32;

/// Its height for cells of three pixel rows (or multiples).
const TALL: usize = 48;

/// The most pixels of a tile.
const MOST: usize = WIDTH * TALL;

/// The most rows of cells in a tile, and in one of its rows.
const MOST_CELLS: usize = WIDTH;

/// What to make of a scene.
pub(super) struct Outputs<'o> {
    pub frame: Option<&'o mut FrameBuffer>,
    pub cells: Option<(&'o mut CellFrame, CellOptions)>,
    /// What the cells showed last, to hold their colours.
    pub hold: Option<&'o mut ColorHold>,
    /// Where to leave the cells' pixels instead of encoding them, for cells that depend on
    /// others': one for each cell.
    pub pixels: Option<&'o mut [CellPixels]>,
    pub image: Option<(&'o mut [u8], ImagePixelFormat)>,
}

/// A scene to draw, and into what.
pub(super) struct Job<'j> {
    pub scene: &'j SceneList,
    /// Samples per pixel, across and down: powers of two.
    pub samples: [u16; 2],
    pub from: From<'j>,
    /// The draws whose meshes' places are known.
    pub standing: &'j Standing,
    pub outputs: Outputs<'j>,
}

/// What there is of a scene before a job, in frames of its samples made by jobs before.
#[derive(Clone, Copy)]
pub(super) enum From<'j> {
    /// Nothing: all of it is to be drawn.
    Nothing,
    /// Nothing, and only its parts are to be drawn, without lights and fog: what
    /// [`Self::Parts`] takes.
    PartsAlone,
    /// Its parts.
    Parts(&'j FrameBuffer),
    /// All of it, lights and fog too: only its outputs are left to make.
    Drawn(&'j FrameBuffer),
}

/// Work, in pixels, that is worth another thread. Two threads win from far less, but only a
/// fraction of a millisecond that a small view has no need of (`two_threads_against_one` in
/// `golden_tests` measures it).
const PER_THREAD: usize = 50_000;

/// What preparing a triangle costs, in pixels of drawing.
const PER_TRIANGLE: usize = 12;

/// What an effect costs per pixel, in pixels of drawing: a guess, they do as they like.
const PER_EFFECT: usize = 2;

/// Setup jobs per thread: enough that uneven ones even out.
const CHUNKS_PER_THREAD: usize = 3;

/// Draws scenes in tiles, keeping its scratch.
///
/// With several threads, each prepares runs of the scenes' draws until none are left, waits for
/// the others' to be ready, and draws rows of tiles until none are left. A tile draws the runs'
/// prims in their order, so which thread did what never shows.
#[derive(Debug)]
pub(super) struct Tiles {
    slots: Vec<Slot>,
    workers: Vec<Worker>,
    /// What to prepare, empty between draws.
    setups: Vec<Setup>,
    /// What each job of the last draw counted.
    pub(super) stats: Vec<RasterStats>,
    /// Work per thread: [`PER_THREAD`] but in tests, which split small frames too.
    pub(super) per_thread: usize,
}

impl Default for Tiles {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            workers: Vec::new(),
            setups: Vec::new(),
            stats: Vec::new(),
            per_thread: PER_THREAD,
        }
    }
}

/// One scene's scratch.
#[derive(Debug, Default)]
struct Slot {
    lights: Lights,
    chunks: Vec<RwLock<Chunk>>,
}

/// A run of a scene's draws, prepared.
#[derive(Debug, Default)]
struct Chunk {
    geometry: Geometry,
    bins: Bins,
}

impl Chunk {
    /// Prepare `scene`'s draws `range`.
    fn prepare(&mut self, frame: &Frame<'_>, range: Range<usize>) {
        let scene = frame.scene;
        self.geometry.clear();
        self.geometry.stats = RasterStats::default();
        if let Some(view) = &frame.view {
            for (first, draws) in scene.numbered(range) {
                let environment = scene.environment();
                scene_prims(
                    &mut self.geometry,
                    view,
                    environment,
                    draws,
                    first,
                    frame.standing,
                );
            }
        }
        self.bins.sort(&self.geometry.prims, frame.size, frame.tile);
    }
}

/// Which job's which chunk to prepare, of which draws.
type Setup = (usize, usize, Range<usize>);

/// What one draw costs to prepare, in triangles.
fn cost(draw: &Draw) -> usize {
    match draw {
        Draw::Mesh(draw) => draw.mesh.triangles().len() + 4,
        Draw::Quad(_) | Draw::Sprite(_) | Draw::Streak(_) => 2,
    }
}

/// Split `scene`'s draws numbered `range` into at most `count` runs of about the same cost.
fn runs(
    scene: &SceneList,
    range: Range<usize>,
    count: usize,
) -> impl Iterator<Item = Range<usize>> {
    let costs = |range| {
        let draws = scene.numbered(range).flat_map(|(_, draws)| draws);
        draws.map(cost)
    };
    let total: usize = costs(range.clone()).sum();
    let share = total.div_ceil(count.max(1)).max(1);
    let mut start = range.start;
    let mut costs = costs(range);
    iter::from_fn(move || {
        let from = start;
        let mut sum = 0;
        while sum < share {
            let Some(cost) = costs.next() else {
                break;
            };
            sum += cost;
            start += 1;
        }
        (from < start).then_some(from..start)
    })
}

impl Tiles {
    /// How many threads, at most `most`, it pays to draw `scenes` on.
    pub(super) fn threads<'s>(
        &self,
        scenes: impl Iterator<Item = (&'s SceneList, [u16; 2])>,
        most: usize,
    ) -> usize {
        let work: usize = scenes
            .map(|(scene, samples)| {
                let size = sampled(scene.pixels(), samples);
                let triangles: usize = scene.all_draws().map(cost).sum();
                let pixels = usize::from(size.width) * usize::from(size.height);
                let effects = scene.finish().effects.len() * PER_EFFECT;
                pixels * (1 + effects) + triangles * PER_TRIANGLE
            })
            .sum();
        most.min(work / self.per_thread).max(1)
    }

    /// Draw `jobs` on `threads` threads, this one among them, every pixel of each output
    /// written. What each job counted is then in `stats`.
    pub(super) fn draw<'j>(
        &mut self,
        jobs: impl ExactSizeIterator<Item = Job<'j>>,
        threads: usize,
    ) {
        let chunks = if threads > 1 {
            threads * CHUNKS_PER_THREAD
        } else {
            1
        };
        if self.slots.len() < jobs.len() {
            self.slots.resize_with(jobs.len(), Slot::default);
        }
        if self.workers.len() < threads {
            self.workers.resize_with(threads, Worker::default);
        }
        let mut setups = std::mem::take(&mut self.setups);
        let mut frames = jobs
            .zip(&mut self.slots)
            .enumerate()
            .map(|(number, (job, slot))| {
                let Job {
                    scene,
                    samples,
                    from,
                    standing,
                    outputs,
                } = job;
                let view = scene.view().and_then(|view| view.sampled(samples));
                let size = sampled(scene.pixels(), samples);
                let mut used = 0;
                let parts = scene.part_draws();
                let range = match from {
                    From::Nothing => 0..parts + scene.draws().len(),
                    From::Parts(_) => parts..parts + scene.draws().len(),
                    From::PartsAlone => 0..parts,
                    From::Drawn(_) => 0..0,
                };
                for range in runs(scene, range, chunks) {
                    setups.push((number, used, range));
                    used += 1;
                }
                if slot.chunks.len() < used {
                    slot.chunks.resize_with(used, RwLock::default);
                }
                let lit = view.as_ref().is_some_and(|view| {
                    slot.lights
                        .prepare(view, scene.environment(), scene.lights())
                });
                let grid = outputs
                    .cells
                    .as_ref()
                    .map(|(_, options)| Grid::new(options.encoding, samples));
                let tile = tile_height(grid);
                Frame {
                    scene,
                    view,
                    size,
                    samples,
                    from,
                    standing,
                    tile,
                    chunks: &slot.chunks[..used],
                    lights: lit.then_some(&slot.lights),
                    bands: Mutex::new(Bands::new(
                        size,
                        samples,
                        scene.cells(),
                        tile,
                        grid,
                        outputs,
                    )),
                    written: AtomicU64::new(0),
                }
            });
        // One frame, or a view's cells and its image, as most often, needs no allocation.
        let (one, two, more);
        let frames: &[Frame<'_>] = match frames.len() {
            1 => {
                one = frames.next();
                one.as_slice()
            }
            2 => {
                two = [(); 2].map(|()| frames.next().expect("two frames"));
                &two
            }
            _ => {
                more = frames.collect::<Vec<_>>();
                &more
            }
        };
        // Taken from the end.
        setups.reverse();
        let round = Round {
            frames,
            left: Mutex::new(setups.len()),
            setups: Mutex::new(setups),
            ready: Condvar::new(),
        };
        round.run(&mut self.workers[..threads]);
        self.setups = unpoisoned(round.setups.into_inner());
        self.stats.clear();
        self.stats.extend(frames.iter().map(Frame::stats));
    }
}

/// The work of one [`Tiles::draw`], shared by its threads.
struct Round<'r> {
    frames: &'r [Frame<'r>],
    setups: Mutex<Vec<Setup>>,
    /// Chunks not ready yet.
    left: Mutex<usize>,
    ready: Condvar,
}

/// Counts a chunk as ready when dropped, by a panic too: the others then go on, and the panic
/// surfaces when the threads are joined, rather than their waiting for ever.
struct Ready<'r, 'f>(&'r Round<'f>);

impl Drop for Ready<'_, '_> {
    fn drop(&mut self) {
        let mut left = unpoisoned(self.0.left.lock());
        *left -= 1;
        if *left == 0 {
            self.0.ready.notify_all();
        }
    }
}

/// What a lock holds whether or not a thread panicked with it: the panic is passed on anyway.
fn unpoisoned<T>(locked: LockResult<T>) -> T {
    locked.unwrap_or_else(PoisonError::into_inner)
}

impl Round<'_> {
    /// Do it on as many threads as there are `workers`, this one among them.
    fn run(&self, workers: &mut [Worker]) {
        if let [worker, others @ ..] = workers {
            if others.is_empty() {
                self.work(worker);
            } else {
                // A thread starts with the process's choice of kernels: give it this one's.
                let limit = Limit::UpTo(bmux_cpu_dispatch::active().best());
                thread::scope(|scope| {
                    for other in others {
                        scope.spawn(move || with_limit(limit, || self.work(other)));
                    }
                    self.work(worker);
                });
            }
        }
    }

    /// Do a thread's part.
    fn work(&self, worker: &mut Worker) {
        while let Some((frame, chunk, range)) = self.next_setup() {
            let _ready = Ready(self);
            let frame = &self.frames[frame];
            unpoisoned(frame.chunks[chunk].write()).prepare(frame, range);
        }
        let mut left = unpoisoned(self.left.lock());
        while *left > 0 {
            left = unpoisoned(self.ready.wait(left));
        }
        drop(left);
        // Every frame's chunks, one after the other.
        let chunks: Vec<_> = self
            .frames
            .iter()
            .flat_map(|frame| frame.chunks)
            .map(|chunk| unpoisoned(chunk.read()))
            .collect();
        let mut end = 0;
        for frame in self.frames {
            let start = end;
            end += frame.chunks.len();
            while let Some(band) = frame.next_band() {
                worker.draw(frame, &chunks[start..end], band);
            }
        }
    }

    /// The next chunk to prepare. (Lets the lock go before that is done.)
    fn next_setup(&self) -> Option<Setup> {
        unpoisoned(self.setups.lock()).pop()
    }
}

/// Which prims touch each tile, in order.
#[derive(Debug, Default)]
struct Bins {
    columns: usize,
    /// Where each tile's prims start in `prims`, and after the last tile where they end.
    starts: Vec<u32>,
    prims: Vec<u32>,
}

impl Bins {
    /// Sort `prims` of a view of `size` pixels into its tiles, each `tile` rows high.
    fn sort(&mut self, prims: &[Prim], size: Size, tile: usize) {
        self.columns = usize::from(size.width).div_ceil(WIDTH);
        let columns = self.columns;
        let count = columns * usize::from(size.height).div_ceil(tile);
        // Count each tile's prims, two places on; then where each starts, one place on; which
        // filling moves to where the next starts.
        self.starts.clear();
        self.starts.resize(count + 2, 0);
        for touched in prims.iter().flat_map(|prim| tiles(prim, columns, tile)) {
            self.starts[touched + 2] += 1;
        }
        let mut sum = 0;
        for start in &mut self.starts {
            sum += *start;
            *start = sum;
        }
        self.prims.clear();
        self.prims.resize(sum as usize, 0);
        for (number, prim) in (0..).zip(prims) {
            for touched in tiles(prim, columns, tile) {
                let next = &mut self.starts[touched + 1];
                self.prims[*next as usize] = number;
                *next += 1;
            }
        }
    }

    /// The prims of the tile in `column` and `row`.
    fn tile(&self, column: usize, row: usize) -> &[u32] {
        let tile = row * self.columns + column;
        match self.starts.get(tile..tile + 2) {
            Some(&[from, to]) => &self.prims[from as usize..to as usize],
            _ => &[],
        }
    }
}

/// `size` pixels in samples, `samples` to a pixel.
const fn sampled(size: Size, samples: [u16; 2]) -> Size {
    Size::new(
        size.width.saturating_mul(samples[0]),
        size.height.saturating_mul(samples[1]),
    )
}

/// How high the tiles are that hold whole cells of `grid`.
const fn tile_height(grid: Option<Grid>) -> usize {
    match grid {
        Some(grid) if !HEIGHT.is_multiple_of(grid.cell()[1]) => TALL,
        _ => HEIGHT,
    }
}

/// The tiles `prim`'s bounds touch, in a view `columns` tiles wide, each `tile` rows high.
fn tiles(prim: &Prim, columns: usize, tile: usize) -> impl Iterator<Item = usize> {
    let bounds = prim.bounds;
    let across = usize::from(bounds.x0) / WIDTH..usize::from(bounds.x1) / WIDTH + 1;
    let down = usize::from(bounds.y0) / tile..usize::from(bounds.y1) / tile + 1;
    down.flat_map(move |row| across.clone().map(move |column| row * columns + column))
}

/// A frame being drawn.
struct Frame<'f> {
    scene: &'f SceneList,
    /// Its view, in samples.
    view: Option<View>,
    /// Its size, in samples, and how many there are to a pixel.
    size: Size,
    samples: [u16; 2],
    /// What there is of it already.
    from: From<'f>,
    standing: &'f Standing,
    /// How high its tiles are.
    tile: usize,
    /// Its draws, prepared in runs.
    chunks: &'f [RwLock<Chunk>],
    /// The lights, if any may light it.
    lights: Option<&'f Lights>,
    /// Its rows of tiles nobody has begun to draw.
    bands: Mutex<Bands<'f>>,
    /// Pixels written.
    written: AtomicU64,
}

impl<'f> Frame<'f> {
    /// The next row of tiles to draw. (Lets the lock go before that is done.)
    fn next_band(&self) -> Option<Band<'f>> {
        unpoisoned(self.bands.lock()).next()
    }

    /// What drawing it counted.
    fn stats(&self) -> RasterStats {
        let mut stats = RasterStats::default();
        for chunk in self.chunks {
            stats.add(&unpoisoned(chunk.read()).geometry.stats);
        }
        stats.pixels_written += self.written.load(Ordering::Relaxed);
        stats
    }
}

/// One row of tiles' share of the outputs.
struct Band<'b> {
    /// Its row of tiles.
    row: usize,
    frame: Option<FrameBand<'b>>,
    cells: Option<(&'b mut [RasterCell], CellOutput)>,
    hold: Option<(&'b mut [u32], u8)>,
    pixels: Option<&'b mut [CellPixels]>,
    image: Option<(&'b mut [u8], ImagePixelFormat)>,
}

struct FrameBand<'b> {
    color: &'b mut [u32],
    depth: &'b mut [f64],
    tags: &'b mut [u32],
}

/// How a view's cells are made.
#[derive(Clone, Copy)]
struct CellOutput {
    options: CellOptions,
    grid: Grid,
    coloring: Coloring,
}

impl CellOutput {
    /// Whether the cells are half blocks of a drawn pixel each half, whose colours need no more
    /// than [`PaintOptions::color`](super::PaintOptions::color).
    fn is_direct(&self) -> bool {
        self.options.encoding == CellEncoding::HalfBlocks
            && self.grid.samples == [1, 1]
            && self.options.dither == Dither::None
            && self.options.paint.palette != Palette::Ansi16
    }
}

/// The bands of a view not drawn yet.
struct Bands<'b> {
    /// The next one's row of tiles, and how many there are.
    row: usize,
    rows: usize,
    frame: Option<[ChunksMut<'b, u32>; 2]>,
    depth: Option<ChunksMut<'b, f64>>,
    cells: Option<(ChunksMut<'b, RasterCell>, CellOutput)>,
    hold: Option<(ChunksMut<'b, u32>, u8)>,
    pixels: Option<ChunksMut<'b, CellPixels>>,
    image: Option<(ChunksMut<'b, u8>, ImagePixelFormat)>,
}

impl<'b> Bands<'b> {
    /// `outputs` of a view of `size` samples (`samples` to a pixel) and `cells` (each a `grid`),
    /// in bands of `tile` rows.
    fn new(
        size: Size,
        samples: [u16; 2],
        cells: Size,
        tile: usize,
        grid: Option<Grid>,
        outputs: Outputs<'b>,
    ) -> Self {
        let width = usize::from(size.width);
        // A view of nothing has no bands: these only keep the sizes of its chunks from being 0.
        let pixels = (width * tile).max(1);
        let columns = usize::from(cells.width);
        let per_band = grid.map_or(1, |grid| (columns * (tile / grid.cell()[1])).max(1));
        let per_cell = grid.map_or(1, |grid| grid.pixels());
        let (frame, depth) = outputs
            .frame
            .map(|frame| {
                let (color, depth, tags) = frame.buffers_mut(size);
                (
                    [color.chunks_mut(pixels), tags.chunks_mut(pixels)],
                    depth.chunks_mut(pixels),
                )
            })
            .unzip();
        Self {
            row: 0,
            rows: if width == 0 {
                0
            } else {
                usize::from(size.height).div_ceil(tile)
            },
            frame,
            depth,
            cells: outputs.cells.zip(grid).map(|((frame, options), grid)| {
                let all = frame.reset(cells, options.encoding);
                let coloring = Coloring::new(&options);
                let output = CellOutput {
                    options,
                    grid,
                    coloring,
                };
                (all.chunks_mut(per_band), output)
            }),
            hold: outputs.hold.map(|hold| {
                let threshold = hold.threshold();
                (hold.pixels_mut().chunks_mut(per_band * per_cell), threshold)
            }),
            pixels: outputs.pixels.map(|pixels| pixels.chunks_mut(per_band)),
            image: outputs.image.map(|(bytes, format)| {
                let samples = usize::from(samples[0]) * usize::from(samples[1]);
                let pixels = (pixels / samples).max(1);
                (bytes.chunks_mut(pixels * format.bytes_per_pixel()), format)
            }),
        }
    }
}

impl<'b> Iterator for Bands<'b> {
    type Item = Band<'b>;

    fn next(&mut self) -> Option<Band<'b>> {
        let row = self.row;
        if row >= self.rows {
            return None;
        }
        self.row += 1;
        let frame = self.frame.as_mut().zip(self.depth.as_mut());
        Some(Band {
            row,
            frame: frame.and_then(|([color, tags], depth)| {
                Some(FrameBand {
                    color: color.next()?,
                    depth: depth.next()?,
                    tags: tags.next()?,
                })
            }),
            cells: self
                .cells
                .as_mut()
                .and_then(|(bands, options)| Some((bands.next()?, *options))),
            hold: self
                .hold
                .as_mut()
                .and_then(|(bands, threshold)| Some((bands.next()?, *threshold))),
            pixels: self.pixels.as_mut().and_then(Iterator::next),
            image: self
                .image
                .as_mut()
                .and_then(|(bands, format)| Some((bands.next()?, *format))),
        })
    }
}

/// What draws tiles, one at a time: its pixels.
#[derive(Debug)]
struct Worker {
    color: Box<[u32; MOST]>,
    depth: Box<[f64; MOST]>,
    tags: Box<[u32; MOST]>,
    light: Box<LightTile>,
}

/// A tile's depths, never on the stack.
fn depths() -> Box<[f64; MOST]> {
    let depths = vec![0.0; MOST].into_boxed_slice();
    depths.try_into().expect("as many as asked for")
}

impl Default for Worker {
    fn default() -> Self {
        Self {
            color: Box::new([0; MOST]),
            depth: depths(),
            tags: Box::new([0; MOST]),
            light: Box::default(),
        }
    }
}

/// Where a tile lies: its left column and top row in the view, and its size there.
#[derive(Clone, Copy)]
struct Area {
    left: u16,
    top: u16,
    width: u16,
    height: u16,
}

impl Worker {
    /// Draw the tiles of `band`.
    fn draw<C: Deref<Target = Chunk>>(
        &mut self,
        frame: &Frame<'_>,
        chunks: &[C],
        mut band: Band<'_>,
    ) {
        let mut written = 0;
        // A view's sides are 16 bits.
        let side = |value: usize| u16::try_from(value).unwrap_or(u16::MAX);
        let top = side(band.row * frame.tile);
        for column in 0..usize::from(frame.size.width).div_ceil(WIDTH) {
            let left = side(column * WIDTH);
            let area = Area {
                left,
                top,
                width: side(WIDTH).min(frame.size.width - left),
                height: side(frame.tile).min(frame.size.height - top),
            };
            if let From::Drawn(drawn) = frame.from {
                self.take(drawn, area);
            } else {
                written += self.tile(frame, chunks, [column, band.row], area);
            }
            self.show(frame, area, &mut band);
        }
        frame.written.fetch_add(written, Ordering::Relaxed);
    }

    /// Take the pixels of `area` from `drawn`, a frame drawn before.
    fn take(&mut self, drawn: &FrameBuffer, area: Area) {
        let stride = usize::from(drawn.pixels().width);
        let width = usize::from(area.width);
        for row in 0..usize::from(area.height) {
            let from = (usize::from(area.top) + row) * stride + usize::from(area.left);
            let (from, to) = (from..from + width, row * WIDTH..row * WIDTH + width);
            self.color[to.clone()].copy_from_slice(&drawn.color[from.clone()]);
            self.depth[to.clone()].copy_from_slice(&drawn.depth[from.clone()]);
            self.tags[to].copy_from_slice(&drawn.tags[from]);
        }
    }

    /// Draw what `chunks` have in the tile in `column` and `row`, of the view's `area`, into the
    /// tile's pixels; how many were written.
    fn tile<C: Deref<Target = Chunk>>(
        &mut self,
        frame: &Frame<'_>,
        chunks: &[C],
        [column, row]: [usize; 2],
        area: Area,
    ) -> u64 {
        let environment = frame.scene.environment();
        let pixels = WIDTH * frame.tile;
        let (color, depth) = (&mut self.color[..pixels], &mut self.depth[..pixels]);
        let tags = &mut self.tags[..pixels];
        let mut empty = true;
        color.fill(pack(environment.sky));
        if let From::Parts(parts) = frame.from {
            empty = false;
            self.take(parts, area);
        } else {
            depth.fill(0.0);
            tags.fill(0);
        }
        let (color, depth) = (&mut self.color[..pixels], &mut self.depth[..pixels]);
        let tags = &mut self.tags[..pixels];
        let mut target = Target {
            x: area.left,
            y: area.top,
            width: area.width,
            height: area.height,
            stride: WIDTH,
            color,
            depth,
            tags,
        };
        let mut written = 0;
        for chunk in chunks {
            let prims = chunk.bins.tile(column, row);
            if prims.is_empty() {
                continue;
            }
            empty = false;
            written += fill::draw(
                &mut target,
                &chunk.geometry.prims,
                &chunk.geometry.looks,
                prims.iter().map(|&number| number as usize),
                |number| match frame.scene.numbered_one(number as usize) {
                    Some(Draw::Quad(draw)) => Some(&*draw.texture),
                    _ => None,
                },
            );
        }
        if empty || matches!(frame.from, From::PartsAlone) {
            return written;
        }
        if let Some(lights) = frame.lights {
            light_window(lights, &mut self.light, &mut target);
        }
        fill::fog(
            &mut self.color[..pixels],
            &self.depth[..pixels],
            environment.fog,
            environment.sky,
        );
        written
    }

    /// Write the tile's pixels, drawn in `area`, into `band`.
    fn show(&mut self, frame: &Frame<'_>, area: Area, band: &mut Band<'_>) {
        let left = usize::from(area.left);
        let width = usize::from(area.width);
        let stride = usize::from(frame.size.width);
        let rows = usize::from(area.height);
        if let Some(band) = &mut band.frame {
            for row in 0..rows {
                let from = row * WIDTH..row * WIDTH + width;
                let to = row * stride + left..row * stride + left + width;
                band.color[to.clone()].copy_from_slice(&self.color[from.clone()]);
                band.depth[to.clone()].copy_from_slice(&self.depth[from.clone()]);
                band.tags[to].copy_from_slice(&self.tags[from]);
            }
        }
        if band.cells.is_none() && band.image.is_none() {
            return;
        }
        for (row, y) in (0..rows).zip(area.top..) {
            let line = row * WIDTH..row * WIDTH + width;
            let (color, depth) = (&mut self.color[line.clone()], &self.depth[line.clone()]);
            let drawn = match frame.from {
                From::Drawn(drawn) => Some(drawn),
                _ => None,
            };
            let view = (frame.size, frame.view.as_ref(), drawn);
            let tags = &self.tags[line];
            let finish = frame.scene.finish();
            finish.apply(view, frame.samples, y, area.left, color, depth, tags);
        }
        if let Some((bytes, format)) = &mut band.image {
            let side = format.bytes_per_pixel();
            let [across, down] = frame.samples.map(usize::from);
            let (stride, left, width) = (stride / across, left / across, width / across);
            for row in 0..rows / down {
                let from = &self.color[row * down * WIDTH..];
                let start = (row * stride + left) * side;
                let bytes = &mut bytes[start..start + width * side];
                if frame.samples == [1, 1] {
                    write_row(bytes, &from[..width], *format);
                } else {
                    let grid = Grid::pixels_of(frame.samples);
                    let mut means = [CellPixels::default(); WIDTH];
                    resolve_row(from, WIDTH, grid, &mut means[..width]);
                    let color: [u32; WIDTH] = means.map(|mean| mean[0]);
                    write_row(bytes, &color[..width], *format);
                }
            }
        }
        if let Some((cells, output)) = &mut band.cells {
            let hold = band
                .hold
                .as_mut()
                .map(|(shown, hold)| (&mut **shown, *hold));
            if output.is_direct() {
                self.half_blocks(area, stride, cells, output.options, hold);
            } else {
                self.encode(
                    area,
                    stride,
                    cells,
                    output,
                    hold,
                    band.pixels.as_deref_mut(),
                );
            }
        }
    }

    /// Encode the tile's pixels, drawn in `area` of a view `stride` pixels wide, into a band of
    /// `cells`, or leave them in `pixels`.
    fn encode(
        &self,
        area: Area,
        stride: usize,
        cells: &mut [RasterCell],
        output: &CellOutput,
        mut hold: Option<(&mut [u32], u8)>,
        mut pixels: Option<&mut [CellPixels]>,
    ) {
        let CellOutput {
            options,
            grid,
            coloring,
        } = output;
        let [width, height] = grid.cell();
        let (columns, count) = (stride / width, usize::from(area.width) / width);
        let left = usize::from(area.left) / width;
        let top = usize::from(area.top) / height;
        let mut resolved = [CellPixels::default(); MOST_CELLS];
        let resolved = &mut resolved[..count];
        for row in 0..usize::from(area.height) / height {
            let from = row * height * WIDTH;
            resolve_row(&self.color[from..], WIDTH, *grid, resolved);
            let start = row * columns + left;
            if let Some((shown, threshold)) = &mut hold {
                let per_cell = grid.pixels();
                let shown = &mut shown[start * per_cell..(start + count) * per_cell];
                hold_row(resolved, per_cell, shown, *threshold);
            }
            let cells = &mut cells[start..start + count];
            for (column, cell) in cells.iter_mut().enumerate() {
                cell.tags = grid.tags(&*self.tags, WIDTH, from + column * width);
            }
            if let Some(pixels) = &mut pixels {
                pixels[start..start + count].copy_from_slice(resolved);
            } else {
                let at = [left, top + row];
                encode_row(options.encoding, *grid, resolved, at, coloring, cells);
            }
        }
    }

    /// Encode the tile's pixels, drawn in `area`, into a band of `cells`, `columns` per row.
    fn half_blocks(
        &self,
        area: Area,
        columns: usize,
        cells: &mut [RasterCell],
        options: CellOptions,
        mut hold: Option<(&mut [u32], u8)>,
    ) {
        for (row, upper_y) in (0..usize::from(area.height) / 2).zip((area.top..).step_by(2)) {
            let (upper, lower) = (row * 2 * WIDTH, (row * 2 + 1) * WIDTH);
            let start = row * columns + usize::from(area.left);
            for (lane, x) in (0..usize::from(area.width)).zip(area.left..) {
                let mut colors = [upper, lower].map(|line| self.color[line + lane]);
                if let Some((shown, threshold)) = &mut hold {
                    let shown = &mut shown[(start + lane) * 2..][..2];
                    held(shown, *threshold, &mut colors);
                }
                let colors = colors.map(unpack);
                let foreground = options.paint.color(colors[0], x, upper_y);
                let background = options.paint.color(colors[1], x, upper_y + 1);
                cells[start + lane] = RasterCell {
                    pattern: u8::from(foreground != background),
                    foreground,
                    background,
                    tags: [upper, lower].map(|line| self.tags[line + lane]),
                };
            }
        }
    }
}

/// Write the packed `colors` of a row into `bytes` in `format`.
fn write_row(bytes: &mut [u8], colors: &[u32], format: ImagePixelFormat) {
    if format.bytes_per_pixel() == 4 {
        for (out, color) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(colors) {
            *out = color.to_le_bytes();
        }
    } else {
        for (out, color) in bytes.as_chunks_mut::<3>().0.iter_mut().zip(colors) {
            let [red, green, blue, _] = color.to_le_bytes();
            *out = [red, green, blue];
        }
    }
}
