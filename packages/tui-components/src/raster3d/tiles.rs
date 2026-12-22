//! Drawing a recorded scene tile by tile: every prim that touches a tile, then its lights, fog
//! and finish, then its share of the outputs, while its pixels are in the cache.
//!
//! A tile draws its prims in the order the scene recorded them, and nothing a pixel becomes
//! depends on another pixel, so the result is that of drawing the whole frame step by step.

use bmux_color::Rgb;
use bmux_tui::geometry::Size;
use bmux_tui::image::ImagePixelFormat;

use super::effects::{LightTile, Lights, light_window};
use super::fill::{self, Prim, Target};
use super::frame::{ColorHold, FrameBuffer, held, pack, unpack};
use super::output::{CellEncoding, CellFrame, CellOptions, RasterCell};
use super::raster::{Geometry, RasterStats, scene_prims};
use super::scene::{Draw, SceneList};

/// A tile's size in pixels: multiples of the light's tiles, an even number of rows (whole
/// half-block cells), and small enough that its colours, depths and tags fit the first cache
/// but for a little.
const WIDTH: usize = 64;
const HEIGHT: usize = 32;

/// What to make of a scene.
pub(super) struct Outputs<'o> {
    pub frame: Option<&'o mut FrameBuffer>,
    pub cells: Option<(&'o mut CellFrame, CellOptions)>,
    /// What the cells showed last, to hold their colours.
    pub hold: Option<&'o mut ColorHold>,
    pub image: Option<(&'o mut [u8], ImagePixelFormat)>,
}

/// Draws scenes in tiles, keeping its scratch.
#[derive(Debug, Default)]
pub(super) struct Tiles {
    geometry: Geometry,
    bins: Bins,
    lights: Lights,
    worker: Worker,
}

impl Tiles {
    /// Draw `scene` into `outputs`, every pixel of each written.
    pub(super) fn draw(&mut self, scene: &SceneList, outputs: Outputs<'_>) -> RasterStats {
        let environment = scene.environment();
        let size = scene.pixels();
        self.geometry.clear();
        self.geometry.stats = RasterStats::default();
        let lit = scene.view().is_some_and(|view| {
            scene_prims(&mut self.geometry, view, environment, scene.draws(), 0);
            self.lights.prepare(view, environment, scene.lights())
        });
        self.bins.sort(&self.geometry.prims, size);
        let frame = Frame {
            scene,
            size,
            geometry: &self.geometry,
            bins: &self.bins,
            lights: lit.then_some(&self.lights),
        };
        self.worker.written = 0;
        for_each_band(size, scene.cells(), outputs, |band| {
            self.worker.draw(&frame, band);
        });
        let mut stats = self.geometry.stats;
        stats.pixels_written += self.worker.written;
        stats
    }
}

/// Which prims touch each tile, in order.
#[derive(Debug, Default)]
struct Bins {
    columns: usize,
    tiles: Vec<Vec<u32>>,
}

impl Bins {
    /// Sort `prims` of a view of `size` pixels into its tiles.
    fn sort(&mut self, prims: &[Prim], size: Size) {
        self.columns = usize::from(size.width).div_ceil(WIDTH);
        let count = self.columns * usize::from(size.height).div_ceil(HEIGHT);
        for tile in &mut self.tiles {
            tile.clear();
        }
        if self.tiles.len() < count {
            self.tiles.resize_with(count, Vec::new);
        }
        for (number, prim) in (0_u32..).zip(prims) {
            let bounds = &prim.bounds;
            let columns = usize::from(bounds.x0) / WIDTH..=usize::from(bounds.x1) / WIDTH;
            for row in usize::from(bounds.y0) / HEIGHT..=usize::from(bounds.y1) / HEIGHT {
                for column in columns.clone() {
                    self.tiles[row * self.columns + column].push(number);
                }
            }
        }
    }

    /// The prims of the tile in `column` and `row`.
    fn tile(&self, column: usize, row: usize) -> &[u32] {
        self.tiles
            .get(row * self.columns + column)
            .map_or(&[], Vec::as_slice)
    }
}

/// A prepared frame.
#[derive(Clone, Copy)]
struct Frame<'f> {
    scene: &'f SceneList,
    size: Size,
    geometry: &'f Geometry,
    bins: &'f Bins,
    /// The lights, if any may light it.
    lights: Option<&'f Lights>,
}

/// One row of tiles' share of the outputs.
struct Band<'b> {
    /// Its row of tiles.
    row: usize,
    frame: Option<FrameBand<'b>>,
    cells: Option<(&'b mut [RasterCell], CellOptions)>,
    hold: Option<(&'b mut [Option<[Rgb; 2]>], u8)>,
    image: Option<(&'b mut [u8], ImagePixelFormat)>,
}

struct FrameBand<'b> {
    color: &'b mut [u32],
    depth: &'b mut [f64],
    tags: &'b mut [u32],
}

/// Split `outputs` of a view of `size` pixels and `cells` into bands and give each to `draw`.
fn for_each_band(size: Size, cells: Size, outputs: Outputs<'_>, mut draw: impl FnMut(Band<'_>)) {
    let width = usize::from(size.width);
    if width == 0 || size.height == 0 {
        if let Some(frame) = outputs.frame {
            frame.resize_pixels(size);
        }
        if let Some((frame, options)) = outputs.cells {
            frame.reset(cells, options.encoding);
        }
        return;
    }
    let pixels = width * HEIGHT;
    let mut frame = outputs.frame.map(|frame| {
        let (color, depth, tags) = frame.buffers_mut(size);
        color
            .chunks_mut(pixels)
            .zip(depth.chunks_mut(pixels))
            .zip(tags.chunks_mut(pixels))
    });
    let in_band = |options: &CellOptions| {
        usize::from(cells.width) * (HEIGHT / usize::from(options.encoding.density()[1]))
    };
    let per_band = outputs
        .cells
        .as_ref()
        .map_or(1, |(_, options)| in_band(options));
    let mut cells = outputs.cells.map(|(frame, options)| {
        let all = frame.reset(cells, options.encoding);
        (all.chunks_mut(in_band(&options)), options)
    });
    let mut hold = outputs.hold.map(|hold| {
        let threshold = hold.threshold();
        (hold.cells_mut().chunks_mut(per_band), threshold)
    });
    let mut image = outputs
        .image
        .map(|(bytes, format)| (bytes.chunks_mut(pixels * format.bytes_per_pixel()), format));
    for row in 0..usize::from(size.height).div_ceil(HEIGHT) {
        draw(Band {
            row,
            frame: frame.as_mut().and_then(|bands| {
                let ((color, depth), tags) = bands.next()?;
                Some(FrameBand { color, depth, tags })
            }),
            cells: cells
                .as_mut()
                .and_then(|(bands, options)| Some((bands.next()?, *options))),
            hold: hold
                .as_mut()
                .and_then(|(bands, threshold)| Some((bands.next()?, *threshold))),
            image: image
                .as_mut()
                .and_then(|(bands, format)| Some((bands.next()?, *format))),
        });
    }
}

/// What draws tiles: one's pixels, and what it counted.
#[derive(Debug)]
struct Worker {
    color: Box<[u32; WIDTH * HEIGHT]>,
    depth: Box<[f64; WIDTH * HEIGHT]>,
    tags: Box<[u32; WIDTH * HEIGHT]>,
    light: Box<LightTile>,
    written: u64,
}

impl Default for Worker {
    fn default() -> Self {
        Self {
            color: Box::new([0; WIDTH * HEIGHT]),
            depth: Box::new([0.0; WIDTH * HEIGHT]),
            tags: Box::new([0; WIDTH * HEIGHT]),
            light: Box::default(),
            written: 0,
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
    fn draw(&mut self, frame: &Frame<'_>, mut band: Band<'_>) {
        // A view's sides are 16 bits.
        let side = |value: usize| u16::try_from(value).unwrap_or(u16::MAX);
        let top = side(band.row * HEIGHT);
        for column in 0..usize::from(frame.size.width).div_ceil(WIDTH) {
            let left = side(column * WIDTH);
            let area = Area {
                left,
                top,
                width: side(WIDTH).min(frame.size.width - left),
                height: side(HEIGHT).min(frame.size.height - top),
            };
            self.tile(frame, frame.bins.tile(column, band.row), area);
            self.show(frame, area, &mut band);
        }
    }

    /// Draw the scene's `prims` in `area` into the tile's pixels.
    fn tile(&mut self, frame: &Frame<'_>, prims: &[u32], area: Area) {
        let environment = frame.scene.environment();
        self.color.fill(pack(environment.sky));
        self.depth.fill(0.0);
        self.tags.fill(0);
        if prims.is_empty() {
            return;
        }
        let mut target = Target {
            x: area.left,
            y: area.top,
            width: area.width,
            height: area.height,
            stride: WIDTH,
            color: &mut *self.color,
            depth: &mut *self.depth,
            tags: &mut *self.tags,
        };
        let geometry = frame.geometry;
        self.written += fill::draw(
            &mut target,
            &geometry.prims,
            &geometry.looks,
            prims.iter().map(|&number| number as usize),
            |number| match frame.scene.draws().get(number as usize) {
                Some(Draw::Quad(draw)) => Some(&*draw.texture),
                _ => None,
            },
        );
        if let Some(lights) = frame.lights {
            light_window(lights, &mut self.light, &mut target);
        }
        fill::fog(
            &mut *self.color,
            &*self.depth,
            environment.fog,
            environment.sky,
        );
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
            let (color, depth) = (&mut self.color[line.clone()], &self.depth[line]);
            frame
                .scene
                .finish()
                .apply(frame.size, y, area.left, color, depth);
        }
        if let Some((bytes, format)) = &mut band.image {
            let side = format.bytes_per_pixel();
            for row in 0..rows {
                let color = &self.color[row * WIDTH..row * WIDTH + width];
                let start = (row * stride + left) * side;
                write_row(&mut bytes[start..start + width * side], color, *format);
            }
        }
        if let Some((cells, options)) = &mut band.cells {
            match options.encoding {
                CellEncoding::HalfBlocks => {
                    let hold = band
                        .hold
                        .as_mut()
                        .map(|(cells, hold)| (&mut **cells, *hold));
                    self.half_blocks(area, stride, cells, *options, hold);
                }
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
        mut hold: Option<(&mut [Option<[Rgb; 2]>], u8)>,
    ) {
        for (row, upper_y) in (0..usize::from(area.height) / 2).zip((area.top..).step_by(2)) {
            let (upper, lower) = (row * 2 * WIDTH, (row * 2 + 1) * WIDTH);
            let start = row * columns + usize::from(area.left);
            for (lane, x) in (0..usize::from(area.width)).zip(area.left..) {
                let mut colors = [upper, lower].map(|line| unpack(self.color[line + lane]));
                if let Some((shown, threshold)) = &mut hold {
                    colors = held(&mut shown[start + lane], *threshold, colors);
                }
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
