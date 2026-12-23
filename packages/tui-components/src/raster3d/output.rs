//! What a backend is asked for and what it gives back.

use std::sync::Arc;

use bmux_tui::geometry::Size;
use bmux_tui::image::{ImagePayload, ImagePixelFormat};
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Style};

use super::frame::{FrameBuffer, PaintOptions};
use super::raster::RasterStats;

/// What one [`RenderBackend::submit`](super::RenderBackend::submit) should give: any of the
/// outputs, from one drawing of the scene.
///
/// Nothing is asked for at first, and a backend only does what is. Built with its methods, so
/// a new output or setting changes no caller.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[non_exhaustive]
pub struct RenderSpec {
    /// Give the scene's pixels with their depths and tags ([`Rendered::frame`]).
    pub frame: bool,
    /// Give terminal cells ([`Rendered::cells`]).
    pub cells: Option<CellOptions>,
    /// Give an image in this format ([`Rendered::image`]).
    pub image: Option<ImagePixelFormat>,
    /// Which sequence of frames this one belongs to. What depends on the frame before
    /// ([`CellOptions::hold`]) looks at the stream's last one, so a backend that draws two
    /// views needs a stream for each.
    pub stream: u32,
}

impl RenderSpec {
    /// Nothing asked for, in stream `0`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            frame: false,
            cells: None,
            image: None,
            stream: 0,
        }
    }

    /// Ask for the pixels, depths and tags.
    #[must_use]
    pub const fn frame(mut self) -> Self {
        self.frame = true;
        self
    }

    /// Ask for cells. The scene's view must have the encoding's density
    /// ([`CellEncoding::density`]).
    #[must_use]
    pub const fn cells(mut self, options: CellOptions) -> Self {
        self.cells = Some(options);
        self
    }

    /// Ask for an image in `format`. Every pixel is opaque; [`ImagePixelFormat::Rgba8`] is the
    /// cheapest to make.
    #[must_use]
    pub const fn image(mut self, format: ImagePixelFormat) -> Self {
        self.image = Some(format);
        self
    }

    /// Put the frame in stream `stream`.
    #[must_use]
    pub const fn stream(mut self, stream: u32) -> Self {
        self.stream = stream;
        self
    }
}

/// How pixels become cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct CellOptions {
    /// The glyphs, and so how many pixels a cell shows.
    pub encoding: CellEncoding,
    /// The palette and the quantization.
    pub paint: PaintOptions,
    /// Keep what a cell showed in its stream's last frame while every one of its pixels is
    /// within this of it, per channel (`0`: off; see [`ColorHold`](super::ColorHold)).
    pub hold: u8,
}

impl CellOptions {
    /// Half blocks in the exact colours.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return these options with `encoding`.
    #[must_use]
    pub const fn encoding(mut self, encoding: CellEncoding) -> Self {
        self.encoding = encoding;
        self
    }

    /// Return these options with the palette and quantization of `paint`.
    #[must_use]
    pub const fn paint(mut self, paint: PaintOptions) -> Self {
        self.paint = paint;
        self
    }

    /// Return these options holding colours within `threshold`.
    #[must_use]
    pub const fn hold(mut self, threshold: u8) -> Self {
        self.hold = threshold;
        self
    }
}

/// The glyphs cells are made of: which part of a cell shows its foreground.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum CellEncoding {
    /// Two pixels, one above the other: `▀`, or a space where they are equal.
    #[default]
    HalfBlocks,
}

impl CellEncoding {
    /// The pixels per cell (columns, rows) it shows: the density of the view to draw
    /// ([`View::with_density`](super::View::with_density)).
    #[must_use]
    pub const fn density(self) -> [u16; 2] {
        match self {
            Self::HalfBlocks => [1, 2],
        }
    }

    /// The glyph whose foreground covers the pixels set in `pattern`: bit `0` is the cell's top
    /// left pixel, then row by row. Bits past [`Self::density`]'s are ignored.
    #[must_use]
    pub const fn symbol(self, pattern: u8) -> &'static str {
        match self {
            Self::HalfBlocks => match pattern & 0b11 {
                0b00 => " ",
                0b01 => "▀",
                0b10 => "▄",
                _ => "█",
            },
        }
    }
}

/// One cell of a [`CellFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RasterCell {
    /// Which pixels are the foreground's ([`CellEncoding::symbol`]).
    pub pattern: u8,
    /// The colour of the pixels in `pattern`.
    pub foreground: Color,
    /// The colour of the others.
    pub background: Color,
    /// What the cell's upper and its lower half show: the tags of the pixels there
    /// ([`FrameBuffer::tag`]), so a pointer can be routed.
    pub tags: [u32; 2],
}

/// A frame as terminal cells.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CellFrame {
    size: Size,
    encoding: CellEncoding,
    cells: Vec<RasterCell>,
}

impl CellFrame {
    /// A frame of `cells`, `size` large, row by row.
    ///
    /// # Panics
    ///
    /// * If there are not as many cells as `size` has
    #[must_use]
    pub fn new(size: Size, encoding: CellEncoding, cells: Vec<RasterCell>) -> Self {
        assert_eq!(cells.len(), area(size), "one cell for each of {size:?}");
        Self {
            size,
            encoding,
            cells,
        }
    }

    /// Make it `size` large in `encoding`, keeping its allocation, and give its cells to fill.
    pub fn reset(&mut self, size: Size, encoding: CellEncoding) -> &mut [RasterCell] {
        self.size = size;
        self.encoding = encoding;
        self.cells.resize(area(size), RasterCell::default());
        &mut self.cells
    }

    /// Its size in cells.
    #[must_use]
    pub const fn size(&self) -> Size {
        self.size
    }

    /// The glyphs its patterns stand for.
    #[must_use]
    pub const fn encoding(&self) -> CellEncoding {
        self.encoding
    }

    /// Its cells, row by row.
    #[must_use]
    pub fn cells(&self) -> &[RasterCell] {
        &self.cells
    }

    /// Cell `(x, y)`.
    #[must_use]
    pub fn cell(&self, x: u16, y: u16) -> Option<&RasterCell> {
        (x < self.size.width)
            .then(|| usize::from(y) * usize::from(self.size.width) + usize::from(x))
            .and_then(|index| self.cells.get(index))
    }

    /// Paint it with its top-left cell at local `(x, y)`, each cell written with
    /// [`PaintCx::replace_cell`].
    pub fn paint(&self, cx: &mut PaintCx<'_, '_>, x: i32, y: i64) {
        let width = usize::from(self.size.width).max(1);
        for (row, cells) in (0_u16..).zip(self.cells.chunks_exact(width)) {
            let y = y.saturating_add(i64::from(row));
            for (column, cell) in (0_u16..).zip(cells) {
                let style = Style::new().bg(cell.background);
                let style = if cell.pattern == 0 {
                    style
                } else {
                    style.fg(cell.foreground)
                };
                cx.replace_cell(
                    x.saturating_add(i32::from(column)),
                    y,
                    self.encoding.symbol(cell.pattern),
                    style,
                );
            }
        }
    }
}

fn area(size: Size) -> usize {
    usize::from(size.width) * usize::from(size.height)
}

/// Something drawn that knows which tag each cell shows, for pointer routing and text over the
/// surfaces that show ([`SurfaceRaster`](super::SurfaceRaster)).
pub trait CellTags {
    /// The tags of the upper and the lower half of cell `(x, y)`; `None` outside.
    fn cell_tags(&self, x: u16, y: u16) -> Option<[u32; 2]>;
}

impl CellTags for CellFrame {
    fn cell_tags(&self, x: u16, y: u16) -> Option<[u32; 2]> {
        self.cell(x, y).map(|cell| cell.tags)
    }
}

/// For a buffer of two pixels per cell.
impl CellTags for FrameBuffer {
    fn cell_tags(&self, x: u16, y: u16) -> Option<[u32; 2]> {
        let upper = y.checked_mul(2)?;
        Some([self.tag(x, upper)?, self.tag(x, upper.checked_add(1)?)?])
    }
}

/// What a backend drew: the outputs its [`RenderSpec`] asked for.
///
/// They are shared with the backend, which draws into them again once nothing else holds them:
/// drop what is no longer shown and a steady state allocates nothing.
#[derive(Debug, Clone, Default)]
pub struct Rendered {
    frame: Option<Arc<FrameBuffer>>,
    cells: Option<Arc<CellFrame>>,
    image: Option<ImagePayload>,
    stats: RasterStats,
}

impl Rendered {
    /// Nothing drawn but `stats`: a backend adds the outputs it was asked for.
    #[must_use]
    pub const fn new(stats: RasterStats) -> Self {
        Self {
            frame: None,
            cells: None,
            image: None,
            stats,
        }
    }

    /// Return this with the pixels.
    #[must_use]
    pub fn with_frame(mut self, frame: Arc<FrameBuffer>) -> Self {
        self.frame = Some(frame);
        self
    }

    /// Return this with the cells.
    #[must_use]
    pub fn with_cells(mut self, cells: Arc<CellFrame>) -> Self {
        self.cells = Some(cells);
        self
    }

    /// Return this with the image.
    #[must_use]
    pub fn with_image(mut self, image: ImagePayload) -> Self {
        self.image = Some(image);
        self
    }

    /// The scene's pixels, depths and tags ([`RenderSpec::frame`]).
    #[must_use]
    pub const fn frame(&self) -> Option<&Arc<FrameBuffer>> {
        self.frame.as_ref()
    }

    /// The cells ([`RenderSpec::cells`]).
    #[must_use]
    pub const fn cells(&self) -> Option<&Arc<CellFrame>> {
        self.cells.as_ref()
    }

    /// The image ([`RenderSpec::image`]), to show with [`FrameBuffer::image`].
    #[must_use]
    pub const fn image(&self) -> Option<&ImagePayload> {
        self.image.as_ref()
    }

    /// What was drawn, as far as the backend counts it.
    #[must_use]
    pub const fn stats(&self) -> RasterStats {
        self.stats
    }
}
