//! The pixel buffer and how it becomes cells.

use bmux_color::Rgb;
use bmux_tui::geometry::Size;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Style};

/// Colours and depths at pixel resolution: `width` pixels per row and two pixel rows per cell
/// row.
///
/// Caller-owned and reused across frames: resizing to the size it has, clearing and drawing
/// allocate nothing. Depth is stored as `1 / z` (view depth): `0` where nothing was drawn,
/// larger nearer. Each pixel also keeps the tag of the draw that wrote it ([`Self::tag`]): `0`
/// for meshes and the sky, the tag given to [`super::Rasterizer::draw_textured`] otherwise, so
/// a pointer can be routed to the textured quad it sees.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FrameBuffer {
    width: u16,
    height: u16,
    pub(super) color: Vec<Rgb>,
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
        let width = cells.width;
        let height = cells.height.min(u16::MAX / 2) * 2;
        if width == self.width && height == self.height {
            return;
        }
        self.width = width;
        self.height = height;
        let count = usize::from(width) * usize::from(height);
        self.color.resize(count, Rgb::BLACK);
        self.depth.resize(count, 0.0);
        self.tags.resize(count, 0);
    }

    /// The viewport size in cells.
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
        self.color.fill(sky);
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
            .and_then(|index| self.color.get(index).copied())
    }

    /// The view depth of pixel `(x, y)`, or `None` where nothing was drawn (or outside).
    #[must_use]
    pub fn depth(&self, x: u16, y: u16) -> Option<f64> {
        let inverse = *self.depth.get(self.index(x, y)?)?;
        (inverse > 0.0).then(|| 1.0 / inverse)
    }

    /// The tag of the draw that wrote pixel `(x, y)`: `0` for the sky and meshes, the tag a
    /// textured quad was drawn with otherwise ([`super::Rasterizer::draw_textured`]).
    #[must_use]
    pub fn tag(&self, x: u16, y: u16) -> Option<u32> {
        self.tags.get(self.index(x, y)?).copied()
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
        for (color, depth) in self.color.iter().zip(&self.depth) {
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
        let upper = options.palette.color(upper, x, upper_y);
        let lower = options.palette.color(lower, x, upper_y + 1);
        Some(if upper == lower {
            (" ", Style::new().bg(lower))
        } else {
            ("▀", Style::new().fg(upper).bg(lower))
        })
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
}

/// How a buffer is painted into cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PaintOptions {
    /// The colours cells are painted in.
    pub palette: Palette,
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
}

/// The 4 × 4 Bayer matrix.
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
                    // Thresholds spread over about one cube step (40), centred on zero.
                    let level = i16::from(BAYER[usize::from(y % 4)][usize::from(x % 4)]);
                    let offset = (level * 2 + 1) * 40 / 32 - 20;
                    let shift = |channel: u8| {
                        u8::try_from((i16::from(channel) + offset).clamp(0, 255)).unwrap_or(0)
                    };
                    Rgb::new(shift(color.r), shift(color.g), shift(color.b))
                } else {
                    color
                };
                Color::Indexed(xterm_256(color))
            }
        }
    }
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
