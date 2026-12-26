//! The pixel buffer and how it becomes cells.

use bmux_color::Rgb;
use bmux_color::ansi::XTERM_16;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::image::{
    ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat,
    ImagePlacement,
};
use bmux_tui::paint::{PaintCx, SizedCell};
use bmux_tui::style::{Color, Style};

use super::encode::DrawnView;
use super::fill::Target;

/// `color` as the buffer holds it: a `u32` whose bytes from the lowest are red, green, blue and
/// `255`, an opaque RGBA pixel's.
#[inline]
pub(super) const fn pack(color: Rgb) -> u32 {
    u32::from_le_bytes([color.r, color.g, color.b, u8::MAX])
}

/// The colour [`pack`] packed.
#[inline]
pub(super) const fn unpack(color: u32) -> Rgb {
    let [r, g, b, _] = color.to_le_bytes();
    Rgb::new(r, g, b)
}

/// Colours and depths at pixel resolution: `width` pixels per row and two pixel rows per cell
/// row.
///
/// Caller-owned and reused across frames: resizing to the size it has, clearing and drawing
/// allocate nothing. Depth is stored as `1 / z` (view depth): `0` where nothing was drawn,
/// larger nearer. Each pixel also keeps the tag of the draw that wrote it ([`Self::tag`]), `0`
/// where it was given none, so a pointer can be routed to the textured quad or the mesh it sees.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FrameBuffer {
    width: u16,
    height: u16,
    /// Packed: see [`pack`].
    pub(super) color: Vec<u32>,
    pub(super) depth: Vec<f64>,
    pub(super) tags: Vec<u32>,
}

impl FrameBuffer {
    /// An empty buffer (zero pixels).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            color: Vec::new(),
            depth: Vec::new(),
            tags: Vec::new(),
        }
    }

    /// A buffer for a viewport of `cells`, cleared to black.
    #[must_use]
    pub fn for_cells(cells: Size) -> Self {
        let mut buffer = Self::new();
        buffer.resize(cells);
        buffer
    }

    /// Size the buffer for a viewport of `cells` (`width × 2 · height` pixels). A viewport taller
    /// than 32,767 rows is cut to that. Keeps the allocation when it is large enough; the
    /// contents are unspecified until the next clear.
    pub fn resize(&mut self, cells: Size) {
        self.resize_pixels(Size::new(cells.width, cells.height.min(u16::MAX / 2) * 2));
    }

    /// Size the buffer to `pixels` (as [`super::View::pixels`] gives for a view at any
    /// density). Keeps the allocation when it is large enough; the contents are unspecified
    /// until the next clear.
    pub fn resize_pixels(&mut self, pixels: Size) {
        let (width, height) = (pixels.width, pixels.height);
        if width == self.width && height == self.height {
            return;
        }
        self.width = width;
        self.height = height;
        let count = usize::from(width) * usize::from(height);
        self.color.resize(count, pack(Rgb::BLACK));
        self.depth.resize(count, 0.0);
        self.tags.resize(count, 0);
    }

    /// The viewport size in cells, for a buffer of two pixels per cell (half blocks).
    #[must_use]
    pub const fn cells(&self) -> Size {
        Size::new(self.width, self.height / 2)
    }

    /// The size in pixels.
    #[must_use]
    pub const fn pixels(&self) -> Size {
        Size::new(self.width, self.height)
    }

    /// Fill every pixel with `sky` and clear the depth and the tags.
    pub fn clear(&mut self, sky: Rgb) {
        self.color.fill(pack(sky));
        self.depth.fill(0.0);
        self.tags.fill(0);
    }

    fn index(&self, x: u16, y: u16) -> Option<usize> {
        (x < self.width && y < self.height)
            .then(|| usize::from(y) * usize::from(self.width) + usize::from(x))
    }

    /// The colour of pixel `(x, y)`.
    #[must_use]
    pub fn pixel(&self, x: u16, y: u16) -> Option<Rgb> {
        self.index(x, y)
            .and_then(|index| self.color.get(index).copied().map(unpack))
    }

    /// The view depth of pixel `(x, y)`, or `None` where nothing was drawn (or outside).
    #[must_use]
    pub fn depth(&self, x: u16, y: u16) -> Option<f64> {
        let inverse = *self.depth.get(self.index(x, y)?)?;
        (inverse > 0.0).then_some(1.0 / inverse)
    }

    /// The tag of the draw that wrote pixel `(x, y)`: `0` for the sky, and for whatever was
    /// given none ([`super::Instance::tagged`], [`super::Rasterizer::draw_textured`]).
    #[must_use]
    pub fn tag(&self, x: u16, y: u16) -> Option<u32> {
        self.tags.get(self.index(x, y)?).copied()
    }

    /// Make the buffer `pixels` large and give everything it holds, row by row, for a backend
    /// that draws elsewhere to fill: the colours (each `u32`'s bytes, from the lowest, are red,
    /// green, blue and `255`), the depths (`1 / z`, `0` where nothing is drawn) and the tags.
    /// What they hold before is unspecified.
    pub fn buffers_mut(&mut self, pixels: Size) -> (&mut [u32], &mut [f64], &mut [u32]) {
        self.resize_pixels(pixels);
        (&mut self.color, &mut self.depth, &mut self.tags)
    }

    /// The pixels as `image` shows them, a finished image of this frame, whose pixels are
    /// `samples` of this frame's: with its colours, and the depths and tags of the samples in
    /// their middles. `None` if it is not an image of this frame.
    pub(super) fn showing(&self, image: &ImagePayload, samples: [u16; 2]) -> Option<Self> {
        let ImagePayload::Pixels { bytes, format, .. } = image else {
            return None;
        };
        let [across, down] = samples.map(|samples| samples.max(1));
        let size = Size::new(self.width / across, self.height / down);
        let color: Vec<_> = bytes
            .chunks_exact(format.bytes_per_pixel())
            .map(|pixel| pack(Rgb::new(pixel[0], pixel[1], pixel[2])))
            .collect();
        if color.len() != usize::from(size.width) * usize::from(size.height) {
            return None;
        }
        let middles = (0..size.height).flat_map(|y| {
            let row = usize::from(y * down + down / 2) * usize::from(self.width);
            (0..size.width).map(move |x| row + usize::from(x * across + across / 2))
        });
        let (depth, tags) = middles.map(|at| (self.depth[at], self.tags[at])).unzip();
        Some(Self {
            width: size.width,
            height: size.height,
            color,
            depth,
            tags,
        })
    }

    /// These pixels as a view of `cells` to be encoded, each of one sample.
    pub(super) fn drawn(&self, cells: Size) -> DrawnView<'_> {
        DrawnView {
            colors: &self.color,
            tags: &self.tags,
            cells,
            samples: [1, 1],
        }
    }

    /// A coarser frame: of `image`, a finished image of this frame as for [`Self::showing`], the
    /// pixel in the middle of each of `cells`' `density` parts. `None` also if the image is
    /// coarser than that.
    pub(super) fn picked(
        &self,
        image: &ImagePayload,
        samples: [u16; 2],
        cells: Size,
        density: [u16; 2],
    ) -> Option<Self> {
        let ImagePayload::Pixels {
            bytes,
            format,
            width,
            height,
        } = image
        else {
            return None;
        };
        let samples = samples.map(|samples| usize::from(samples.max(1)));
        let whole = [*width, *height].map(|side| usize::try_from(side).unwrap_or(0));
        let own = [self.width, self.height].map(usize::from);
        let [across, down] = [0, 1].map(|axis| {
            let cells = [cells.width, cells.height][axis];
            let parts = usize::from(cells) * usize::from(density[axis]);
            let fits = parts > 0
                && whole[axis] >= parts
                && whole[axis].is_multiple_of(usize::from(cells))
                && whole[axis] * samples[axis] == own[axis];
            let middle = |part: usize| (2 * part + 1) * whole[axis] / (2 * parts);
            fits.then(|| (0..parts).map(middle).collect::<Vec<_>>())
        });
        let (across, down) = (across?, down?);
        let mut picked = Self::new();
        let (colors, depths, tags) = picked.buffers_mut(Size::new(
            u16::try_from(across.len()).ok()?,
            u16::try_from(down.len()).ok()?,
        ));
        let places = down
            .iter()
            .flat_map(|&y| across.iter().map(move |&x| (x, y)));
        let pixel = format.bytes_per_pixel();
        for (((x, y), color), (depth, tag)) in places.zip(colors).zip(depths.iter_mut().zip(tags)) {
            let from = (y * whole[0] + x) * pixel;
            let shown = bytes.get(from..from + 3)?;
            *color = pack(Rgb::new(shown[0], shown[1], shown[2]));
            let sample =
                (y * samples[1] + samples[1] / 2) * own[0] + x * samples[0] + samples[0] / 2;
            (*depth, *tag) = (self.depth[sample], self.tags[sample]);
        }
        Some(picked)
    }

    /// The whole buffer to draw into; `None` when it has no pixels.
    pub(super) fn target(&mut self) -> Option<Target<'_>> {
        (self.width > 0 && self.height > 0).then_some(Target {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
            stride: usize::from(self.width),
            color: &mut self.color,
            depth: &mut self.depth,
            tags: &mut self.tags,
        })
    }

    /// FNV-1a over the size and every pixel's colour and depth bits: equal buffers have equal
    /// digests, on every system.
    #[must_use]
    pub fn digest(&self) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |byte: u8| {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        };
        for byte in self
            .width
            .to_le_bytes()
            .into_iter()
            .chain(self.height.to_le_bytes())
        {
            feed(byte);
        }
        for (&color, depth) in self.color.iter().zip(&self.depth) {
            let color = unpack(color);
            feed(color.r);
            feed(color.g);
            feed(color.b);
            for byte in depth.to_bits().to_le_bytes() {
                feed(byte);
            }
        }
        hash
    }

    /// The glyph and style of cell `(x, y)` under `options`: `▀` with the upper pixel as
    /// foreground and the lower as background, or a space on the background where both are the
    /// same colour.
    #[must_use]
    pub fn cell(&self, x: u16, y: u16, options: &PaintOptions) -> Option<(&'static str, Style)> {
        let upper_y = y.checked_mul(2)?;
        let upper = self.pixel(x, upper_y)?;
        let lower = self.pixel(x, upper_y + 1)?;
        Some(half_block(
            options.color(upper, x, upper_y),
            options.color(lower, x, upper_y + 1),
        ))
    }

    /// Paint the buffer with its top-left cell at local `(x, y)`: one cell per pair of pixel
    /// rows (see [`Self::cell`]), each written with [`PaintCx::replace_cell`], so cells outside
    /// the context's clip are skipped and the frame diffs and records them like any paint.
    pub fn paint(&self, cx: &mut PaintCx<'_, '_>, x: i32, y: i64, options: &PaintOptions) {
        let cells = self.cells();
        for row in 0..cells.height {
            for column in 0..cells.width {
                if let Some((symbol, style)) = self.cell(column, row, options) {
                    cx.replace_cell(
                        x.saturating_add(i32::from(column)),
                        y.saturating_add(i64::from(row)),
                        symbol,
                        style,
                    );
                }
            }
        }
    }

    /// [`Self::paint`] through `hold`: a cell whose two pixels are each within the hold's
    /// threshold of what it painted there last keeps that (see [`ColorHold`]), so shading that
    /// drifts by a step or two does not repaint the cell.
    pub fn paint_held(
        &self,
        cx: &mut PaintCx<'_, '_>,
        x: i32,
        y: i64,
        options: &PaintOptions,
        hold: &mut ColorHold,
    ) {
        let cells = self.cells();
        hold.resize(cells);
        for row in 0..cells.height {
            let upper_y = row * 2;
            for column in 0..cells.width {
                let (Some(upper), Some(lower)) =
                    (self.pixel(column, upper_y), self.pixel(column, upper_y + 1))
                else {
                    continue;
                };
                let [upper, lower] = hold.hold(column, row, [upper, lower]);
                let (symbol, style) = half_block(
                    options.color(upper, column, upper_y),
                    options.color(lower, column, upper_y + 1),
                );
                cx.replace_cell(
                    x.saturating_add(i32::from(column)),
                    y.saturating_add(i64::from(row)),
                    symbol,
                    style,
                );
            }
        }
    }

    /// Paint it with its top left at local `(x, y)` as `cells` that `look` makes: a glyph one
    /// column wide and its style, for each cell, row by row. For what no [`CellEncoding`] does:
    /// letters by brightness, outlines from depths, a drop of rain over a cell.
    ///
    /// The buffer has the same number of pixels in each cell. With a `hold` the colours are
    /// those it holds. `look` is asked for every cell, also those outside the clip, so what it
    /// keeps from frame to frame stays right.
    ///
    /// [`CellEncoding`]: super::CellEncoding
    pub fn paint_with(
        &self,
        cx: &mut PaintCx<'_, '_>,
        x: i32,
        y: i64,
        cells: Size,
        mut hold: Option<&mut ColorHold>,
        mut look: impl FnMut(&CellPixelsView<'_>) -> (&'static str, Style),
    ) {
        if cells.width == 0 || cells.height == 0 {
            return;
        }
        let density = [self.width / cells.width, self.height / cells.height];
        let count = usize::from(density[0]) * usize::from(density[1]);
        if count == 0 {
            return;
        }
        if let Some(hold) = &mut hold {
            hold.resize_for(cells, count);
        }
        let mut colors = Vec::with_capacity(count);
        for row in 0..cells.height {
            let mut line = Vec::with_capacity(usize::from(cells.width));
            for column in 0..cells.width {
                let origin = [column * density[0], row * density[1]];
                colors.clear();
                for y in origin[1]..origin[1] + density[1] {
                    let start = usize::from(y) * usize::from(self.width);
                    let start = start + usize::from(origin[0]);
                    colors.extend_from_slice(&self.color[start..start + usize::from(density[0])]);
                }
                if let Some(hold) = &mut hold {
                    let index = usize::from(row) * usize::from(cells.width) + usize::from(column);
                    let threshold = hold.threshold;
                    let shown = &mut hold.pixels_mut()[index * count..(index + 1) * count];
                    held(shown, threshold, &mut colors);
                }
                let (symbol, style) = look(&CellPixelsView {
                    frame: self,
                    colors: &colors,
                    cell: [column, row],
                    density,
                });
                line.push(SizedCell {
                    symbol,
                    width: 1,
                    style,
                });
            }
            cx.replace_cells(x, y.saturating_add(i64::from(row)), line);
        }
    }

    /// The pixels as an image (three bytes per pixel, red, green and blue, rows top to bottom),
    /// for a presenter that shows images at pixel resolution: see [`Self::image`]. A
    /// [`RenderBackend`](super::RenderBackend) gives a finished one without a copy of its own.
    #[must_use]
    pub fn image_payload(&self) -> ImagePayload {
        ImagePayload::Pixels {
            bytes: self
                .color
                .iter()
                .flat_map(|&color| {
                    let color = unpack(color);
                    [color.r, color.g, color.b]
                })
                .collect(),
            width: u32::from(self.width),
            height: u32::from(self.height),
            format: ImagePixelFormat::Rgb8,
        }
    }

    /// [`Self::image_payload`] with the pixels nothing covered (the sky) coloured by
    /// `uncovered(row)`, asked once per row from the top, where it gives a colour (a gradient
    /// behind the scene).
    #[must_use]
    pub fn image_payload_with(
        &self,
        mut uncovered: impl FnMut(u16) -> Option<Rgb>,
    ) -> ImagePayload {
        let mut row = None;
        let mut sky = None;
        self.shaded_payload(|_, y, color, covered| {
            if row != Some(y) {
                row = Some(y);
                sky = uncovered(y).map(pack);
            }
            match sky {
                Some(sky) if !covered => sky,
                _ => color,
            }
        })
    }

    /// [`Self::image_payload`] with every pixel passed through `shade(x, y, scene)`, row by row
    /// from the top left, where `scene` is its colour, or `None` where nothing covered it (the
    /// sky): for an image shaded per pixel (stars, a palette, the program's own fog) without
    /// reading the buffer pixel by pixel.
    #[must_use]
    pub fn image_payload_shaded(
        &self,
        mut shade: impl FnMut(u16, u16, Option<Rgb>) -> Rgb,
    ) -> ImagePayload {
        self.shaded_payload(|x, y, color, covered| {
            pack(shade(x, y, covered.then(|| unpack(color))))
        })
    }

    /// The image of `shade(x, y, packed colour, whether something covered it)`.
    fn shaded_payload(&self, mut shade: impl FnMut(u16, u16, u32, bool) -> u32) -> ImagePayload {
        let mut bytes = Vec::with_capacity(self.color.len() * 3);
        // A buffer without columns has no rows to walk either.
        let width = usize::from(self.width).max(1);
        let rows = self
            .color
            .chunks_exact(width)
            .zip(self.depth.chunks_exact(width));
        for (y, (colors, depths)) in (0..self.height).zip(rows) {
            for (x, (color, depth)) in (0..self.width).zip(colors.iter().zip(depths)) {
                let [r, g, b, _] = shade(x, y, *color, *depth > 0.0).to_le_bytes();
                bytes.extend_from_slice(&[r, g, b]);
            }
        }
        ImagePayload::Pixels {
            bytes: bytes.into(),
            width: u32::from(self.width),
            height: u32::from(self.height),
            format: ImagePixelFormat::Rgb8,
        }
    }

    /// An image contribution showing `payload` (from [`Self::image_payload`]) stretched over
    /// `area` (cells, local to the paint context it is pushed through with
    /// [`PaintCx::push_image`]), for this frame only.
    ///
    /// This is the full-resolution path for pixel presenters (a GPU window, a browser): draw
    /// the scene at the presenter's pixel density ([`super::View::with_density`]), paint the
    /// half-block cells of a two-pixel-per-cell render as usual (they stay what a cell-only
    /// presenter shows, and the authority for hit regions and selection), then push this over
    /// them. Whatever is painted over the view afterwards (a HUD) must call
    /// [`PaintCx::occlude_images`] over its area, since an image is shown above the cells.
    #[must_use]
    pub fn image(key: ImageKey, payload: ImagePayload, area: Rect) -> ImageContribution {
        ImageContribution::Present(ImagePlacement {
            key,
            payload,
            destination: area,
            fit: ImageFit::Stretch,
            allocation: Some(area.into()),
            clip: area,
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        })
    }
}

/// The glyph and style of a cell whose upper and lower pixels are `upper` and `lower`.
pub(super) fn half_block(upper: Color, lower: Color) -> (&'static str, Style) {
    if upper == lower {
        (" ", Style::new().bg(lower))
    } else {
        ("▀", Style::new().fg(upper).bg(lower))
    }
}

/// The pixels of one cell, for [`FrameBuffer::paint_with`].
#[derive(Debug, Clone, Copy)]
pub struct CellPixelsView<'f> {
    frame: &'f FrameBuffer,
    colors: &'f [u32],
    cell: [u16; 2],
    density: [u16; 2],
}

impl CellPixelsView<'_> {
    /// The cell: column and row.
    #[must_use]
    pub const fn cell(&self) -> [u16; 2] {
        self.cell
    }

    /// How many pixels it has: columns and rows.
    #[must_use]
    pub const fn density(&self) -> [u16; 2] {
        self.density
    }

    /// The colour of its pixel `(x, y)`, held if there is a hold; `None` outside the cell.
    #[must_use]
    pub fn color(&self, x: u16, y: u16) -> Option<Rgb> {
        if x >= self.density[0] {
            return None;
        }
        let index = usize::from(y) * usize::from(self.density[0]) + usize::from(x);
        self.colors.get(index).map(|&color| unpack(color))
    }

    /// The depth `(x, y)` pixels from its top left one: also of the cells around it, for an
    /// outline. `None` where nothing was drawn and outside the frame.
    #[must_use]
    pub fn depth(&self, x: i16, y: i16) -> Option<f64> {
        let [x, y] = self.at(x, y)?;
        self.frame.depth(x, y)
    }

    /// The tag `(x, y)` pixels from its top left one, as for [`Self::depth`].
    #[must_use]
    pub fn tag(&self, x: i16, y: i16) -> Option<u32> {
        let [x, y] = self.at(x, y)?;
        self.frame.tag(x, y)
    }

    fn at(&self, x: i16, y: i16) -> Option<[u16; 2]> {
        let [column, row] = [0, 1].map(|axis| self.cell[axis] * self.density[axis]);
        Some([column.checked_add_signed(x)?, row.checked_add_signed(y)?])
    }
}

/// What each cell showed last, so small colour changes need not repaint it.
///
/// An opt-in way to cut terminal output for a scene whose shading drifts by a step or two a
/// frame (fog, Gouraud gradients, sub-pixel motion), where a terminal must rewrite every cell
/// whose colour changed at all. It suits a slowly changing view: in a moving one most cells
/// change by more than any threshold that keeps the look, and held cells break runs of equal
/// colours that would have shared their escape sequences.
///
/// [`Self::hold`] returns the colours a cell showed last when both of its new pixels are within
/// `threshold` (per channel) of them, and the new colours otherwise. A held cell is never more
/// than `threshold` from the scene, and anything that moves farther repaints at once. Caller-
/// owned and reused; [`Self::clear`] (or a resize) forgets everything.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ColorHold {
    threshold: u8,
    cells: Size,
    /// How many pixels a cell shows.
    pixels: usize,
    /// Each cell's pixels, packed ([`pack`]); `0` for a cell that showed nothing yet.
    shown: Vec<u32>,
}

impl ColorHold {
    /// A hold of `threshold` per channel (`0` holds only exact repeats, which change nothing).
    #[must_use]
    pub const fn new(threshold: u8) -> Self {
        Self {
            threshold,
            cells: Size::new(0, 0),
            pixels: 2,
            shown: Vec::new(),
        }
    }

    /// The threshold per channel.
    #[must_use]
    pub const fn threshold(&self) -> u8 {
        self.threshold
    }

    /// Forget what every cell showed.
    pub fn clear(&mut self) {
        self.shown.fill(0);
    }

    /// Track a viewport of `cells`; a new size forgets everything.
    pub fn resize(&mut self, cells: Size) {
        self.resize_for(cells, 2);
    }

    /// Track `cells` of `pixels` pixels each; another size of either forgets everything.
    pub(super) fn resize_for(&mut self, cells: Size, pixels: usize) {
        if cells != self.cells || pixels != self.pixels {
            self.cells = cells;
            self.pixels = pixels;
            let count = usize::from(cells.width) * usize::from(cells.height) * pixels;
            self.shown.clear();
            self.shown.resize(count, 0);
        }
    }

    /// The colours cell `(column, row)` shows for new pixels `pixels` (upper, lower): what it
    /// showed last when both are within the threshold of that, else `pixels`, which it then
    /// remembers. Outside the tracked size, `pixels` unchanged.
    pub fn hold(&mut self, column: u16, row: u16, pixels: [Rgb; 2]) -> [Rgb; 2] {
        if column >= self.cells.width || row >= self.cells.height || self.pixels != 2 {
            return pixels;
        }
        let index = usize::from(row) * usize::from(self.cells.width) + usize::from(column);
        let mut pixels = pixels.map(pack);
        held(
            &mut self.shown[index * 2..index * 2 + 2],
            self.threshold,
            &mut pixels,
        );
        pixels.map(unpack)
    }

    /// What each cell showed, row by row, each its pixels, for [`held`].
    pub(super) fn pixels_mut(&mut self) -> &mut [u32] {
        &mut self.shown
    }
}

/// [`ColorHold::hold`] of the cell that showed `shown`, for its new `pixels` (as many), both
/// packed.
#[inline]
pub(super) fn held(shown: &mut [u32], threshold: u8, pixels: &mut [u32]) {
    let close = |(a, b): (&u32, &u32)| {
        // A cell that showed nothing has no alpha, which is too far from a pixel's.
        let (a, b) = (a.to_le_bytes(), b.to_le_bytes());
        a[3] == b[3]
            && a[..3]
                .iter()
                .zip(&b[..3])
                .all(|(a, b)| a.abs_diff(*b) <= threshold)
    };
    if shown.iter().zip(&*pixels).all(close) {
        pixels.copy_from_slice(shown);
    } else {
        shown.copy_from_slice(pixels);
    }
}

/// How a buffer is painted into cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PaintOptions {
    /// The colours cells are painted in.
    pub palette: Palette,
    /// Round each channel to a multiple of this step before the palette (`0` and `1` leave
    /// colours as they are). Steps are even in sRGB values, which are already spaced about
    /// evenly for the eye, so a step of 4 to 8 is hard to see while shading that differs by
    /// less than a step paints identical cells: neighbouring cells share their escape
    /// sequences and slow gradients repaint less often.
    pub quantize: u8,
}

impl PaintOptions {
    /// The cell colour of pixel `(x, y)` of colour `color`: quantized, then in the palette.
    #[must_use]
    pub fn color(&self, color: Rgb, x: u16, y: u16) -> Color {
        self.palette.color(quantize(color, self.quantize), x, y)
    }
}

/// `color` with each channel rounded to the nearest multiple of `step` (at most 255); `0` and
/// `1` change nothing.
#[must_use]
pub fn quantize(color: Rgb, step: u8) -> Rgb {
    if step <= 1 {
        return color;
    }
    let step = u16::from(step);
    let round = |channel: u8| {
        let value = (u16::from(channel) + step / 2) / step * step;
        u8::try_from(value.min(255)).unwrap_or(u8::MAX)
    };
    Rgb::new(round(color.r), round(color.g), round(color.b))
}

/// The colours a buffer's pixels become in cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Palette {
    /// 24-bit colour, exactly the pixels.
    #[default]
    TrueColor,
    /// The xterm 256-colour cube and grey ramp (indices 16–255, which terminals do not
    /// redefine), mapped arithmetically; with `dither`, a 4 × 4 ordered (Bayer) threshold per
    /// pixel first, so gradients band less.
    Xterm256 {
        /// Whether to dither.
        dither: bool,
    },
    /// The 16 ANSI colours, nearest by squared distance in RGB to xterm's defaults, or to the
    /// terminal's own where [`CellOptions::ansi`](super::CellOptions::ansi) has them.
    Ansi16,
}

/// The 4 × 4 Bayer matrix, by row and column.
const BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

/// The xterm colour cube's channel levels.
const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

impl Palette {
    /// The cell colour of pixel `(x, y)` of colour `color`.
    #[must_use]
    pub fn color(self, color: Rgb, x: u16, y: u16) -> Color {
        match self {
            Self::TrueColor => Color::Rgb(color.r, color.g, color.b),
            Self::Xterm256 { dither } => {
                let color = if dither {
                    Inks::Xterm.shifted(color, usize::from(x), usize::from(y))
                } else {
                    color
                };
                Color::Indexed(xterm_256(color))
            }
            Self::Ansi16 => Inks::Ansi(XTERM_16).nearest(color).0,
        }
    }
}

/// The colours a palette comes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Inks {
    /// Every one.
    All,
    /// xterm's 16 to 255.
    Xterm,
    /// The 16 ANSI colours, as the terminal shows them.
    Ansi([Rgb; 16]),
}

impl Inks {
    /// The cell colour nearest to `color`, and the colour that shows.
    #[inline]
    pub(super) fn nearest(&self, color: Rgb) -> (Color, Rgb) {
        match self {
            Self::All => (Color::Rgb(color.r, color.g, color.b), color),
            Self::Xterm => {
                let index = xterm_256(color);
                (Color::Indexed(index), bmux_color::ansi::xterm_256(index))
            }
            Self::Ansi(colors) => {
                let mut nearest = (i32::MAX, 0);
                for (index, &candidate) in colors.iter().enumerate() {
                    let distance = distance(color, candidate);
                    if distance < nearest.0 {
                        nearest = (distance, index);
                    }
                }
                (Color::ANSI_16[nearest.1], colors[nearest.1])
            }
        }
    }

    /// `color` moved by the ordered dither's threshold of pixel `(x, y)`: each channel by
    /// `(2 · level + 1) · step / 32 - step / 2` (rounded down), with the level of [`BAYER`] and a
    /// step of about how far the palette's colours lie apart, clamped.
    #[inline]
    pub(super) fn shifted(&self, color: Rgb, x: usize, y: usize) -> Rgb {
        let step = match self {
            Self::All => return color,
            Self::Xterm => 40,
            Self::Ansi(_) => 96,
        };
        let level = i16::from(BAYER[y % 4][x % 4]);
        let offset = (level * 2 + 1) * step / 32 - step / 2;
        let shift =
            |channel: u8| u8::try_from((i16::from(channel) + offset).clamp(0, 255)).unwrap_or(0);
        Rgb::new(shift(color.r), shift(color.g), shift(color.b))
    }
}

/// The squared distance between two colours in RGB.
#[inline]
fn distance(a: Rgb, b: Rgb) -> i32 {
    let square = |a: u8, b: u8| {
        let delta = i32::from(a) - i32::from(b);
        delta * delta
    };
    square(a.r, b.r) + square(a.g, b.g) + square(a.b, b.b)
}

/// The nearest xterm colour among the cube and the grey ramp (16–255), by squared distance in
/// RGB; ties go to the cube.
#[must_use]
pub fn xterm_256(color: Rgb) -> u8 {
    let level = |channel: u8| -> u8 {
        if channel < 48 {
            0
        } else if channel < 115 {
            1
        } else {
            (channel - 35) / 40
        }
    };
    let (r, g, b) = (level(color.r), level(color.g), level(color.b));
    let cube = [
        CUBE[usize::from(r)],
        CUBE[usize::from(g)],
        CUBE[usize::from(b)],
    ];
    let sum = u16::from(color.r) + u16::from(color.g) + u16::from(color.b);
    // The grey ramp is 8 + 10·i for i in 0..24; the nearest i to the mean.
    let step = (i32::from(sum) - 24 + 15) / 30;
    let grey_index = u8::try_from(step.clamp(0, 23)).unwrap_or(0);
    let grey = 8 + 10 * grey_index;
    let distance = |candidate: [u8; 3]| {
        [color.r, color.g, color.b]
            .into_iter()
            .zip(candidate)
            .map(|(a, b)| {
                let delta = i32::from(a) - i32::from(b);
                delta * delta
            })
            .sum::<i32>()
    };
    if distance([grey; 3]) < distance(cube) {
        232 + grey_index
    } else {
        16 + 36 * r + 6 * g + b
    }
}
