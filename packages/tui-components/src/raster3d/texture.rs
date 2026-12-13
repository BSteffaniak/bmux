//! Textures (pixels that may be transparent, made from pictures or procedures) and the quads
//! that carry them into a scene.

use bmux_color::Rgb;
use bmux_tui::geometry::{Point, Size};
use bmux_tui::picture::{Picture, PictureCellCoverage};
use bmux_tui::style::{Color, Modifier};

use super::mesh::Shading;
use crate::world::{Placement, Vec3};

/// A grid of texels, each a colour or transparent (`None`): what a textured quad shows.
///
/// A texture made from a picture has two texels per cell, stacked vertically, as a
/// [`super::FrameBuffer`] has two pixels per cell: texel `(x, 2y)` is the upper half of cell
/// `(x, y)` and texel `(x, 2y + 1)` its lower half. Caller-owned; rebuilding one of the size it
/// has allocates nothing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Texture {
    width: u16,
    height: u16,
    texels: Vec<Option<Rgb>>,
}

impl Texture {
    /// An empty texture (no texels: a quad showing it draws nothing).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            texels: Vec::new(),
        }
    }

    /// A `width × height` texture of `texel` everywhere.
    #[must_use]
    pub fn filled(width: u16, height: u16, texel: Option<Rgb>) -> Self {
        let mut texture = Self::new();
        texture.reset(width, height, texel);
        texture
    }

    /// A `width × height` texture whose texel `(x, y)` is `texel(x, y)`, row by row: a small
    /// procedural pattern (road markings, a crossing, a checkerboard).
    #[must_use]
    pub fn from_fn(
        width: u16,
        height: u16,
        mut texel: impl FnMut(u16, u16) -> Option<Rgb>,
    ) -> Self {
        let mut texture = Self::filled(width, height, None);
        for y in 0..height {
            for x in 0..width {
                texture.set(x, y, texel(x, y));
            }
        }
        texture
    }

    /// The texture of `picture` (see [`Self::rasterize_picture`]).
    #[must_use]
    pub fn from_picture(picture: &Picture, options: &TextureOptions) -> Self {
        let mut texture = Self::new();
        texture.rasterize_picture(picture, options);
        texture
    }

    /// Size this texture to `width × height` and fill it with `texel`, keeping the allocation
    /// when it is large enough.
    pub fn reset(&mut self, width: u16, height: u16, texel: Option<Rgb>) {
        self.width = width;
        self.height = height;
        let count = usize::from(width) * usize::from(height);
        self.texels.clear();
        self.texels.resize(count, texel);
    }

    /// Replace this texture with `picture`'s cells, two texels per cell (upper and lower half),
    /// as half-block output shows a cell's two pixels; a picture taller than 32,767 rows is cut
    /// to that.
    ///
    /// Each half takes the cell's background mixed toward its foreground by how much of that
    /// half the glyph inks: exactly for the block elements (`▀`, `▄`, `█`, the eighths,
    /// quadrants and shades), by dot count for Braille, and as a constant [`TEXT_INK`] for any
    /// other visible glyph (letters, box drawing), whose shape a texel cannot hold; a space
    /// inks nothing. Reversed cells swap their colours; [`Color::Default`] takes the options'
    /// defaults. A cell the picture never wrote, or only restyled, is transparent; a cell it
    /// drew over without a background of its own shows only its ink. With
    /// [`TextureOptions::transparent_background`], a cell whose background is the default is
    /// transparent where its glyph has no ink and its foreground where it has any.
    pub fn rasterize_picture(&mut self, picture: &Picture, options: &TextureOptions) {
        let bounds = picture.bounds();
        let rows = bounds.height.min(u16::MAX / 2);
        self.reset(bounds.width, rows * 2, None);
        let buffer = picture.buffer();
        for row in 0..rows {
            for column in 0..bounds.width {
                let point = Point::new(bounds.x + column, bounds.y + row);
                let own_background = match picture.coverage_at(point) {
                    PictureCellCoverage::Opaque => true,
                    PictureCellCoverage::DrawnOver | PictureCellCoverage::Dependent => false,
                    PictureCellCoverage::Transparent | PictureCellCoverage::Restyled => continue,
                };
                // A wide glyph's continuation shows its leader.
                let leader = buffer.get(point).and_then(|cell| {
                    if cell.is_wide_continuation() && point.x > bounds.x {
                        buffer.get(Point::new(point.x - 1, point.y))
                    } else {
                        Some(cell)
                    }
                });
                let Some(cell) = leader else {
                    continue;
                };
                let halves = cell_texels(
                    cell.symbol.as_str(),
                    cell.style.fg,
                    cell.style.bg,
                    cell.style.modifiers.contains(Modifier::REVERSED),
                    own_background,
                    *options,
                );
                self.set(column, row * 2, halves[0]);
                self.set(column, row * 2 + 1, halves[1]);
            }
        }
    }

    /// The size in texels.
    #[must_use]
    pub const fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }

    fn index(&self, x: u16, y: u16) -> Option<usize> {
        (x < self.width && y < self.height)
            .then(|| usize::from(y) * usize::from(self.width) + usize::from(x))
    }

    /// Texel `(x, y)`: its colour, or `None` where it is transparent (or outside).
    #[must_use]
    pub fn texel(&self, x: u16, y: u16) -> Option<Rgb> {
        self.texels.get(self.index(x, y)?).copied().flatten()
    }

    /// Set texel `(x, y)` (nothing outside).
    pub fn set(&mut self, x: u16, y: u16, texel: Option<Rgb>) {
        if let Some(slot) = self
            .index(x, y)
            .and_then(|index| self.texels.get_mut(index))
        {
            *slot = texel;
        }
    }

    /// The texel the texture coordinate `(u, v)` falls in (`[0, 1)` spans the texture), the
    /// nearest one: no filtering, so every pixel shows exactly one texel.
    pub(super) fn sample(&self, u: f64, v: f64, wrap: Wrap) -> Option<Rgb> {
        let x = Self::coordinate(u, self.width, wrap)?;
        let y = Self::coordinate(v, self.height, wrap)?;
        self.texel(x, y)
    }

    fn coordinate(t: f64, size: u16, wrap: Wrap) -> Option<u16> {
        if size == 0 || !t.is_finite() {
            return None;
        }
        let t = match wrap {
            Wrap::Clamp => t.clamp(0.0, 1.0),
            Wrap::Repeat => t - t.floor(),
        };
        let scaled = (t * f64::from(size)).floor();
        // Within `0..=size` after the clamp or the wrap.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let index = scaled.clamp(0.0, f64::from(size - 1)) as u16;
        Some(index)
    }
}

/// How much of a half cell a glyph inks when it is not a block element, Braille or a space.
///
/// Letters, digits, punctuation and box drawing: a texel cannot hold their shape, so it shows
/// the cell's background tinted this far toward its foreground.
pub const TEXT_INK: f64 = 0.3;

/// How a picture's cells become texels ([`Texture::rasterize_picture`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureOptions {
    /// The colour of [`Color::Default`] as a foreground.
    pub default_foreground: Rgb,
    /// The colour of [`Color::Default`] as a background.
    pub default_background: Rgb,
    /// Whether cells on the default background are see-through (their ink still shows).
    pub transparent_background: bool,
}

impl TextureOptions {
    /// Light grey ink on a near-black background (as F7's reference rasterizer), opaque.
    pub const DEFAULT: Self = Self {
        default_foreground: Rgb::new(0xd0, 0xd0, 0xd0),
        default_background: Rgb::new(0x10, 0x10, 0x10),
        transparent_background: false,
    };
}

impl Default for TextureOptions {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The two texels (upper, lower) of one cell.
fn cell_texels(
    symbol: &str,
    fg: Option<Color>,
    bg: Option<Color>,
    reversed: bool,
    own_background: bool,
    options: TextureOptions,
) -> [Option<Rgb>; 2] {
    let (fg, bg) = if reversed { (bg, fg) } else { (fg, bg) };
    let known = |color: Option<Color>| color.and_then(Color::approximate_rgb);
    let (ink_default, paper_default) = if reversed {
        (options.default_background, options.default_foreground)
    } else {
        (options.default_foreground, options.default_background)
    };
    let foreground = known(fg).unwrap_or(ink_default);
    let background = known(bg)
        .or_else(|| (own_background && !options.transparent_background).then_some(paper_default));
    ink(symbol).map(|ink| {
        background.map_or_else(
            || (ink > 0.0).then_some(foreground),
            |background| Some(mix(background, foreground, ink)),
        )
    })
}

/// `from` mixed toward `to` by `amount` in `[0, 1]`, per channel, rounded.
pub(super) fn mix(from: Rgb, to: Rgb, amount: f64) -> Rgb {
    let channel = |a: u8, b: u8| {
        let value = (f64::from(b) - f64::from(a)).mul_add(amount, f64::from(a));
        // In 0..=255: a convex combination of two channels.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let byte = value.round().clamp(0.0, 255.0) as u8;
        byte
    };
    Rgb::new(
        channel(from.r, to.r),
        channel(from.g, to.g),
        channel(from.b, to.b),
    )
}

/// How much of the upper and lower half of a cell `symbol` inks, each in `[0, 1]`.
fn ink(symbol: &str) -> [f64; 2] {
    let mut chars = symbol.chars();
    let Some(first) = chars.next() else {
        return [0.0; 2];
    };
    if chars.next().is_none()
        && let Some(halves) = block_ink(first)
    {
        return halves;
    }
    if symbol.chars().all(char::is_whitespace) {
        [0.0; 2]
    } else {
        [TEXT_INK; 2]
    }
}

/// The ink of a block element, shade or Braille pattern by half; `None` for anything else.
fn block_ink(glyph: char) -> Option<[f64; 2]> {
    let code = u32::from(glyph);
    // Quadrants: upper left, upper right, lower left, lower right.
    let quadrants =
        |ul: u8, ur: u8, ll: u8, lr: u8| Some([f64::from(ul + ur) / 2.0, f64::from(ll + lr) / 2.0]);
    match glyph {
        '▀' => Some([1.0, 0.0]),
        '▔' => Some([0.25, 0.0]),
        '█' => Some([1.0, 1.0]),
        '░' => Some([0.25, 0.25]),
        '▒' | '▐' | '▌' => Some([0.5, 0.5]),
        '▓' => Some([0.75, 0.75]),
        '▕' => Some([0.125, 0.125]),
        '▘' => quadrants(1, 0, 0, 0),
        '▝' => quadrants(0, 1, 0, 0),
        '▖' => quadrants(0, 0, 1, 0),
        '▗' => quadrants(0, 0, 0, 1),
        '▚' => quadrants(1, 0, 0, 1),
        '▞' => quadrants(0, 1, 1, 0),
        '▙' => quadrants(1, 0, 1, 1),
        '▛' => quadrants(1, 1, 1, 0),
        '▜' => quadrants(1, 1, 0, 1),
        '▟' => quadrants(0, 1, 1, 1),
        // Lower eighths ▁ to ▇ and ▄ (U+2581 to U+2587): k eighths from the bottom.
        _ if (0x2581..=0x2587).contains(&code) => {
            let eighths = f64::from(code - 0x2580);
            Some([
                ((eighths - 4.0) / 4.0).clamp(0.0, 1.0),
                (eighths / 4.0).min(1.0),
            ])
        }
        // Left eighths ▉ to ▏ (U+2589 to U+258F): 7 down to 1 eighths of the width.
        _ if (0x2589..=0x258f).contains(&code) => {
            let eighths = f64::from(0x2590 - code);
            Some([eighths / 8.0; 2])
        }
        // Braille: dots 1, 2, 4, 5 are the upper two rows, 3, 6, 7, 8 the lower two; a dot
        // covers about half of its share of a half cell.
        _ if (0x2800..=0x28ff).contains(&code) => {
            let bits = code - 0x2800;
            let count = |mask: u32| f64::from((bits & mask).count_ones());
            Some([count(0b0001_1011) / 8.0, count(0b1110_0100) / 8.0])
        }
        _ => None,
    }
}

/// How a textured quad's coordinates outside `[0, 1)` read the texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Wrap {
    /// The edge texels repeat outward.
    #[default]
    Clamp,
    /// The texture tiles.
    Repeat,
}

/// How a textured quad is shaded and tested.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextureMaterial {
    /// [`Shading::Unlit`] shows the texels as they are; [`Shading::Flat`] (and
    /// [`Shading::Gouraud`], the same on a flat quad) lights them by the quad's normal.
    pub shading: Shading,
    /// How far a lit quad glows toward its texels' own colours, in `[0, 1]`.
    pub emissive: f64,
    /// Whether the quad is drawn from behind too (mirrored); otherwise its back is culled.
    pub two_sided: bool,
    /// How coordinates outside `[0, 1)` read the texture.
    pub wrap: Wrap,
    /// How much nearer than it is the quad counts in the depth test, as a fraction of its
    /// `1 / z` (`0` for none). A quad with any bias also counts nearer by the change of its
    /// `1 / z` over 1/64 pixel (a slope-scaled bias: coplanar triangles whose vertices snap
    /// to the 1/256-pixel grid differently disagree by less), so a decal lying on a surface
    /// wins against that surface whatever their draw order, and loses to anything really in
    /// front of it.
    pub depth_bias: f64,
}

impl TextureMaterial {
    /// Unlit, one-sided, clamped, unbiased: a screen or a sign.
    pub const DEFAULT: Self = Self {
        shading: Shading::Unlit,
        emissive: 0.0,
        two_sided: false,
        wrap: Wrap::Clamp,
        depth_bias: 0.0,
    };

    /// Lit like the ground it lies on, tiled, and biased over it: road markings.
    pub const DECAL: Self = Self {
        shading: Shading::Flat,
        emissive: 0.0,
        two_sided: false,
        wrap: Wrap::Repeat,
        depth_bias: 1.0e-6,
    };

    /// Return this material shaded by `shading`.
    #[must_use]
    pub const fn shading(mut self, shading: Shading) -> Self {
        self.shading = shading;
        self
    }

    /// Return this material glowing by `emissive`.
    #[must_use]
    pub const fn emissive(mut self, emissive: f64) -> Self {
        self.emissive = emissive;
        self
    }

    /// Return this material drawn from behind too (or not).
    #[must_use]
    pub const fn two_sided(mut self, two_sided: bool) -> Self {
        self.two_sided = two_sided;
        self
    }

    /// Return this material reading coordinates outside `[0, 1)` by `wrap`.
    #[must_use]
    pub const fn wrap(mut self, wrap: Wrap) -> Self {
        self.wrap = wrap;
        self
    }

    /// Return this material biased nearer by `depth_bias` (a fraction of `1 / z`).
    #[must_use]
    pub const fn depth_bias(mut self, depth_bias: f64) -> Self {
        self.depth_bias = depth_bias;
        self
    }
}

impl Default for TextureMaterial {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A quad in the world with texture coordinates at its corners.
///
/// Corners run top-left, top-right, bottom-right, bottom-left of the texture as seen from the
/// quad's front, which faces along `(bottom-left − top-left) × (top-right − top-left)`. It is
/// drawn as two triangles (top-left, top-right, bottom-right) and (top-left, bottom-right,
/// bottom-left), its coordinates interpolated with perspective. A coordinate of `(u, v)` reads
/// texel `(floor(u · width), floor(v · height))`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TexturedQuad {
    /// Top-left, top-right, bottom-right and bottom-left, in world units.
    pub corners: [Vec3; 4],
    /// The texture coordinates of each corner.
    pub uv: [[f64; 2]; 4],
}

impl TexturedQuad {
    /// The whole texture once over `corners`.
    #[must_use]
    pub const fn new(corners: [Vec3; 4]) -> Self {
        Self {
            corners,
            uv: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
        }
    }

    /// The rectangle a world surface of `size` cells at `placement` covers, on cells
    /// `cell_aspect` times as tall as wide, showing a texture of its cells (two texels per
    /// cell, as [`Texture::rasterize_picture`] makes) so each local cell lands where the world
    /// draws it.
    #[must_use]
    pub fn placed(placement: &Placement, size: Size, cell_aspect: f64) -> Self {
        let (w, h) = (f64::from(size.width), f64::from(size.height));
        Self::new([
            placement.point(size, cell_aspect, 0.0, 0.0),
            placement.point(size, cell_aspect, w, 0.0),
            placement.point(size, cell_aspect, w, h),
            placement.point(size, cell_aspect, 0.0, h),
        ])
    }

    /// Return this quad tiling its texture `u` times across and `v` times down (with
    /// [`Wrap::Repeat`]).
    #[must_use]
    pub const fn tiled(mut self, u: f64, v: f64) -> Self {
        self.uv = [[0.0, 0.0], [u, 0.0], [u, v], [0.0, v]];
        self
    }

    /// A rectangle lying flat on the ground plane `y` between `x0..x1` and `z0..z1`, facing up,
    /// with the texture's top toward `−z` (away from a camera looking down `−z`): a decal.
    #[must_use]
    pub const fn ground(x0: f64, x1: f64, z0: f64, z1: f64, y: f64) -> Self {
        let (left, right) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        let (far, near) = if z0 <= z1 { (z0, z1) } else { (z1, z0) };
        Self::new([
            Vec3::new(left, y, far),
            Vec3::new(right, y, far),
            Vec3::new(right, y, near),
            Vec3::new(left, y, near),
        ])
    }
}
