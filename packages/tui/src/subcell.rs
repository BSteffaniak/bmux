//! Sub-cell raster: strokes, curves and fills drawn finer than terminal cells.
//!
//! A [`SubcellRaster`] covers a viewport of terminal cells (not the world it shows): each cell
//! holds a coverage mask of *dots* and one ink. Drawing works in dot coordinates, where `(0, 0)` is
//! the top-left corner of the top-left cell and one unit is one dot; the dot at integer `(px, py)`
//! covers `[px, px + 1) × [py, py + 1)`, so a fractional coordinate falls in the dot its floor
//! names. Output modes set how many dots a cell has and which glyphs show them:
//!
//! | [`SubcellMode`] | dots per cell | glyphs |
//! |---|---|---|
//! | [`SubcellMode::Braille`] | 2 × 4 | Braille patterns (`⡜`), optionally swapped for exact block glyphs ([`BlockSubstitution`]) |
//! | [`SubcellMode::Quadrant`] | 2 × 2 | quadrant blocks (`▚`) |
//! | [`SubcellMode::HalfBlock`] | 1 × 2 | half blocks (`▀`, `▄`, `█`) |
//!
//! Every cell keeps the ink of its most important dot: a dot replaces the cell's ink when its
//! [`SubcellInk::priority`] is at least the current one, so among equal priorities the last
//! write wins and highlighted strokes (higher priority) win the cells they share with others,
//! whatever order they were drawn in.
//!
//! Primitives clip to the raster, so a shape mostly off screen costs only its visible part and the
//! allocation never grows with the world:
//!
//! - [`SubcellRaster::dot`] and [`SubcellRaster::point`] set one dot.
//! - [`SubcellRaster::line`] clips the segment to the raster grown by one dot on every side
//!   (Liang–Barsky), then steps along it (DDA); [`SubcellLineClip`] sets where the samples of a
//!   clipped segment fall (a segment already inside that box is not clipped).
//!   [`SubcellRaster::polyline`] joins several.
//! - [`SubcellRaster::stroke`] interns an ink once for many lines, polylines and curves (a
//!   [`SubcellStroke`]), drawing exactly what the raster's own methods draw.
//! - [`SubcellRaster::dot_line`] joins two integer dots with Bresenham's algorithm, the exact
//!   dot-for-dot stroke integer layouts expect.
//! - [`SubcellRaster::cubic`] subdivides a cubic Bézier (de Casteljau at `t = ½`) until each piece
//!   is flat within [`SubcellCurve::flatness`] or [`SubcellCurve::max_depth`] is reached, dropping
//!   pieces whose control hull lies off the raster.
//! - [`SubcellRaster::fill_rect`], [`SubcellRaster::circle`] and [`SubcellRaster::fill_where`]
//!   fill areas.
//! - [`SubcellRaster::clear_cell`] empties one cell, so a mark drawn next reads cleanly over
//!   whatever strokes crossed it.
//! - [`SubcellRaster::arrowhead`] draws an arrowhead into the dot grid, pointing in any of four
//!   [`SubcellDirection`]s. Its tip is the dot a stroke ending at the same point ends on, and its
//!   axis is that stroke's dot row (or column), so stroke and arrowhead line up at any sub-cell
//!   offset rather than only where a cell-sized glyph happens to fit.
//!
//! [`SubcellRaster::paint`] writes the composed glyphs through
//! [`PaintCx::rasterize`](crate::paint::PaintCx::rasterize), so translation and clipping apply as
//! for any other content. Cells without dots are left untouched.

use crate::paint::{LocalRect, PaintCx};
use crate::style::Style;

/// Dot bits of a Braille cell, indexed `[column][row]` (Unicode Braille pattern order).
const BRAILLE_DOTS: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];

/// Dot bits of a quadrant cell, indexed `[column][row]`: top-left 1, top-right 2, bottom-left 4,
/// bottom-right 8 (the [`quadrant_glyph`] mask).
const QUADRANT_DOTS: [[u8; 2]; 2] = [[0x01, 0x04], [0x02, 0x08]];

/// Dot bits of a half-block cell, indexed by row: upper 1, lower 2 (the [`half_block_glyph`]
/// mask).
const HALF_BLOCK_DOTS: [u8; 2] = [0x01, 0x02];

/// How many dots a cell has and which glyphs show them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SubcellMode {
    /// Two dots across and four down, shown as Braille patterns.
    #[default]
    Braille,
    /// Two dots across and two down, shown as quadrant blocks.
    Quadrant,
    /// One dot across and two down, shown as half blocks.
    HalfBlock,
}

impl SubcellMode {
    /// Dots per cell, `(across, down)`.
    #[must_use]
    pub const fn dots_per_cell(self) -> (u8, u8) {
        match self {
            Self::Braille => (2, 4),
            Self::Quadrant => (2, 2),
            Self::HalfBlock => (1, 2),
        }
    }

    /// The mask bit of the dot at `(x, y)` within one cell; zero outside the cell.
    #[must_use]
    pub fn dot_bit(self, x: u8, y: u8) -> u8 {
        let (x, y) = (usize::from(x), usize::from(y));
        match self {
            Self::Braille => BRAILLE_DOTS.get(x).and_then(|column| column.get(y)),
            Self::Quadrant => QUADRANT_DOTS.get(x).and_then(|column| column.get(y)),
            Self::HalfBlock => (x == 0).then(|| HALF_BLOCK_DOTS.get(y)).flatten(),
        }
        .copied()
        .unwrap_or(0)
    }

    /// The glyph showing `mask` in this mode; Braille masks are composed with `substitution`.
    #[must_use]
    pub fn glyph(self, mask: u8, substitution: BlockSubstitution) -> char {
        match self {
            Self::Braille => compose_braille(mask, substitution),
            Self::Quadrant => quadrant_glyph(mask),
            Self::HalfBlock => half_block_glyph(mask),
        }
    }
}

/// Whether a Braille cell is shown as a block glyph when one shows its dots exactly.
///
/// A block glyph is used only when it covers exactly the cell's dots: a full or half block for a
/// whole half of the cell, a quadrant for whole quadrants (a quadrant's lower half is the cell's
/// bottom dot row, so one dot there fills it). Anything else stays Braille.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BlockSubstitution {
    /// Always Braille.
    #[default]
    None,
    /// An exact half block, else an exact quadrant, else Braille.
    HalfBlockFirst,
    /// An exact quadrant, else an exact half block, else Braille.
    QuadrantFirst,
}

/// Where [`SubcellRaster::line`] puts the samples of a segment cut by the raster's edge.
///
/// Both clip the segment to the raster grown by one dot (Liang–Barsky, the same cut parameters)
/// and draw an unclipped segment identically; they differ only in how a clipped one is sampled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SubcellLineClip {
    /// Sample between the clipped endpoints, each lying exactly on the side that cut it. Exact
    /// however far off screen the original endpoints are.
    #[default]
    Snapped,
    /// Sample the original segment's parameter over its visible interval, interpolating both
    /// coordinates from the original endpoints (the classic Liang–Barsky stepping, as drawn by
    /// rasters that predate [`Self::Snapped`]). Endpoints very far off screen lose precision.
    Parametric,
}

/// The color of a dot and how much it matters when dots share a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SubcellInk {
    /// Style of the cell's glyph.
    pub style: Style,
    /// Importance: a dot takes over its cell's ink when this is at least the current ink's.
    pub priority: u8,
}

impl SubcellInk {
    /// Ink with `style` and priority zero.
    #[must_use]
    pub const fn new(style: Style) -> Self {
        Self { style, priority: 0 }
    }

    /// Return this ink with `priority`.
    #[must_use]
    pub const fn priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }
}

/// Where an arrowhead points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubcellDirection {
    /// Toward smaller dot rows.
    Up,
    /// Toward larger dot rows.
    Down,
    /// Toward smaller dot columns.
    Left,
    /// Toward larger dot columns.
    Right,
}

/// How finely [`SubcellRaster::cubic_with`] follows a curve.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubcellCurve {
    /// Largest distance, in dots, the inner control points may sit from the chord for a piece to
    /// be drawn as a straight line.
    pub flatness: f64,
    /// Subdivision depth after which a piece is drawn straight regardless (at most
    /// `2^max_depth` pieces).
    pub max_depth: u8,
}

impl SubcellCurve {
    /// The default: within about a third of a dot, at most 14 halvings.
    pub const DEFAULT: Self = Self {
        flatness: 0.35,
        max_depth: 14,
    };
}

impl Default for SubcellCurve {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// One cell: its dot mask and the ink of its most important dot.
///
/// `ink` is 0 for none, else one more than the index of the cell's style in the raster's
/// [`InkTable`]; `priority` is that ink's priority. Eight bytes, so a dot write touches no
/// style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct SubcellCell {
    mask: u8,
    priority: u8,
    ink: u32,
}

/// An interned ink: one more than its style's index in the [`InkTable`], and its priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InkId {
    style: u32,
    priority: u8,
}

/// The styles a raster's cells name, each held once.
///
/// Indexed by an open-addressed slot array (linear probing, kept at most half full, entries only
/// appended or all cleared) over a fixed FNV-1a hash of the style, with the style last interned
/// checked first, so a primitive drawing many dots in one ink interns it once and a run of
/// primitives in one ink costs one comparison each. Indexes depend on interning order only, and
/// nothing observable depends on them: cells are read, compared and painted by the styles they
/// resolve to.
#[derive(Debug, Clone, Default)]
struct InkTable {
    styles: Vec<Style>,
    /// 0 empty, else one more than an index into `styles`.
    slots: Vec<u32>,
    /// The style last interned and its id.
    last: Option<(Style, u32)>,
}

impl InkTable {
    fn clear(&mut self) {
        self.styles.clear();
        self.slots.fill(0);
        self.last = None;
    }

    /// The style of cell ink `id` (0 is the default style).
    fn style(&self, id: u32) -> Style {
        id.checked_sub(1)
            .and_then(|index| self.styles.get(usize::try_from(index).ok()?))
            .copied()
            .unwrap_or_default()
    }

    fn intern(&mut self, ink: SubcellInk) -> InkId {
        let priority = ink.priority;
        let style = ink.style;
        if let Some((last, id)) = self.last
            && last == style
        {
            return InkId {
                style: id,
                priority,
            };
        }
        if (self.styles.len() + 1) * 2 > self.slots.len() {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut slot = hash_style(&style) & mask;
        let id = loop {
            match self.slots[slot] {
                0 => {
                    self.styles.push(style);
                    // A raster holds far fewer than 2^32 distinct styles (each is a primitive
                    // call); saturating keeps the arithmetic total.
                    let id = u32::try_from(self.styles.len()).unwrap_or(u32::MAX);
                    self.slots[slot] = id;
                    break id;
                }
                id if self.style(id) == style => break id,
                _ => slot = (slot + 1) & mask,
            }
        };
        self.last = Some((style, id));
        InkId {
            style: id,
            priority,
        }
    }

    /// Double the slot array (at least 16 slots) and re-index every style.
    fn grow(&mut self) {
        let size = (self.slots.len() * 2).max(16);
        self.slots.clear();
        self.slots.resize(size, 0);
        let mask = size - 1;
        for (index, style) in self.styles.iter().enumerate() {
            let mut slot = hash_style(style) & mask;
            while self.slots[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            self.slots[slot] = u32::try_from(index + 1).unwrap_or(u32::MAX);
        }
    }
}

/// FNV-1a over a style's `Hash` bytes: fixed, so no output depends on a random seed (and none
/// depends on the hash at all; see [`InkTable`]).
fn hash_style(style: &Style) -> usize {
    struct Fnv(u64);
    impl std::hash::Hasher for Fnv {
        fn finish(&self) -> u64 {
            self.0
        }
        fn write(&mut self, bytes: &[u8]) {
            for byte in bytes {
                self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    let mut hasher = Fnv(0xcbf2_9ce4_8422_2325);
    std::hash::Hash::hash(style, &mut hasher);
    // Only the low bits index slots; truncation on 32-bit targets keeps them.
    #[allow(clippy::cast_possible_truncation)]
    let hash = std::hash::Hasher::finish(&hasher) as usize;
    hash
}

/// Plots one stroke's dots: the raster's geometry and cells held locally (so the hot loop keeps
/// them in registers), with the stroke's interned ink.
///
/// Each dot is applied to its cell as it comes, exactly as [`SubcellRaster::dot_id`] applies
/// it: grouping a stroke's consecutive dots per cell saves writes but costs a compare and a
/// branch per dot, which on short strokes outweighs the writes it saves.
struct Plot<'a> {
    geometry: Geometry,
    width: usize,
    cells: &'a mut [SubcellCell],
    ink: InkId,
}

impl Plot<'_> {
    /// Set dot `(px, py)`; dots off the raster are ignored.
    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    fn dot(&mut self, px: i64, py: i64) {
        let g = &self.geometry;
        if px < 0 || py < 0 || px >= g.dot_width || py >= g.dot_height {
            return;
        }
        // On the raster: non-negative, and the remainders are below the dots per cell.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let (index, bit) = (
            ((py >> g.down_shift) as usize) * self.width + (px >> g.across_shift) as usize,
            g.bits[(px & g.across_mask) as usize][(py & g.down_mask) as usize],
        );
        if let Some(cell) = self.cells.get_mut(index) {
            cell.mask |= bit;
            if cell.ink == 0 || self.ink.priority >= cell.priority {
                cell.ink = self.ink.style;
                cell.priority = self.ink.priority;
            }
        }
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// The dots under `steps + 1` evenly spaced samples of the part `t0..=t1` of the segment from
    /// `a` along `d`.
    fn plot_samples(
        plot: &mut Plot<'_>,
        a: (f64, f64),
        d: (f64, f64),
        t: (f64, f64),
        steps: u64,
    ) {
        // Steps are viewport-sized, far below f64's exact integer range.
        #[allow(clippy::cast_precision_loss)]
        let count = steps as f64;
        let mut sample = |t: f64| {
            // Finite: the endpoints are, and `t` lies in `[0, 1]`.
            plot.dot(
                finite_dot_index(d.0.mul_add(t, a.0)),
                finite_dot_index(d.1.mul_add(t, a.1)),
            );
        };
        #[allow(clippy::cast_precision_loss)]
        if t == (0.0, 1.0) {
            // Every unclipped or snapped segment: `(t1 - t0).mul_add(q, t0)` below is
            // `1.0 * q + 0.0`, exactly `q` (a quotient in `[0, 1]`), so `t` is `s / steps` itself
            // and the samples are the same without the multiply-add.
            for s in 0..=steps {
                sample(s as f64 / count);
            }
        } else {
            for s in 0..=steps {
                sample((t.1 - t.0).mul_add(s as f64 / count, t.0));
            }
        }
    }
}

/// Strokes in one ink, interned once, from [`SubcellRaster::stroke`].
///
/// Each method draws exactly what the raster's method of the same name draws in that ink.
#[derive(Debug)]
pub struct SubcellStroke<'a> {
    raster: &'a mut SubcellRaster,
    ink: InkId,
}

impl SubcellStroke<'_> {
    /// [`SubcellRaster::line`] from `a` to `b`.
    pub fn line(&mut self, a: (f64, f64), b: (f64, f64)) {
        self.raster.line_id(a, b, self.ink);
    }

    /// [`SubcellRaster::polyline`] through `points`.
    pub fn polyline(&mut self, points: &[(f64, f64)]) {
        for pair in points.windows(2) {
            self.raster.line_id(pair[0], pair[1], self.ink);
        }
    }

    /// [`SubcellRaster::cubic`] with control points `p`.
    pub fn cubic(&mut self, p: [(f64, f64); 4]) {
        self.cubic_with(p, SubcellCurve::DEFAULT);
    }

    /// [`SubcellRaster::cubic_with`] with control points `p`, followed as `curve` asks.
    pub fn cubic_with(&mut self, p: [(f64, f64); 4], curve: SubcellCurve) {
        if p.iter().all(|(x, y)| x.is_finite() && y.is_finite()) {
            self.raster.cubic_piece(p, curve, self.ink, 0);
        }
    }
}

// `Geometry` needs every mode's dots per cell to be powers of two (shifts and masks) and to fit
// its `[[u8; 4]; 2]` bit table. The match makes adding a mode fail to compile until it is listed.
const _: () = {
    const fn next(mode: SubcellMode) -> Option<SubcellMode> {
        match mode {
            SubcellMode::Braille => Some(SubcellMode::Quadrant),
            SubcellMode::Quadrant => Some(SubcellMode::HalfBlock),
            SubcellMode::HalfBlock => None,
        }
    }
    let mut mode = Some(SubcellMode::Braille);
    while let Some(current) = mode {
        let (across, down) = current.dots_per_cell();
        assert!(across.is_power_of_two() && down.is_power_of_two());
        assert!(across <= 2 && down <= 4);
        mode = next(current);
    }
};

/// A mode's dot geometry, worked out once per raster: dots per cell are powers of two (asserted
/// for every mode above), so a dot's cell and bit come from shifts, masks and one table lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Geometry {
    across_shift: u32,
    down_shift: u32,
    across_mask: i64,
    down_mask: i64,
    /// Mask bit of each dot within a cell, `[column][row]`.
    bits: [[u8; 4]; 2],
    dot_width: i64,
    dot_height: i64,
}

impl Geometry {
    fn new(width: u16, height: u16, mode: SubcellMode) -> Self {
        let (across, down) = mode.dots_per_cell();
        let mut bits = [[0; 4]; 2];
        for (x, column) in (0..).zip(bits.iter_mut()) {
            for (y, bit) in (0..).zip(column.iter_mut()) {
                *bit = mode.dot_bit(x, y);
            }
        }
        Self {
            across_shift: u32::from(across).trailing_zeros(),
            down_shift: u32::from(down).trailing_zeros(),
            across_mask: i64::from(across) - 1,
            down_mask: i64::from(down) - 1,
            bits,
            dot_width: i64::from(width) * i64::from(across),
            dot_height: i64::from(height) * i64::from(down),
        }
    }
}

/// A viewport-sized grid of cells drawn at sub-cell resolution. See the [module docs](self).
#[derive(Debug, Clone)]
pub struct SubcellRaster {
    width: u16,
    height: u16,
    mode: SubcellMode,
    substitution: BlockSubstitution,
    line_clip: SubcellLineClip,
    geometry: Geometry,
    cells: Vec<SubcellCell>,
    inks: InkTable,
}

/// Rasters are equal when they have the same size, mode, substitution and line clipping and
/// every cell has the same dots and the same ink (however their inks were interned).
impl PartialEq for SubcellRaster {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.mode == other.mode
            && self.substitution == other.substitution
            && self.line_clip == other.line_clip
            && self
                .cells
                .iter()
                .zip(&other.cells)
                .all(|(a, b)| self.resolved(*a) == other.resolved(*b))
    }
}

impl Eq for SubcellRaster {}

impl SubcellRaster {
    /// A blank raster of `width × height` cells.
    #[must_use]
    pub fn new(width: u16, height: u16, mode: SubcellMode) -> Self {
        Self {
            width,
            height,
            mode,
            substitution: BlockSubstitution::None,
            line_clip: SubcellLineClip::Snapped,
            geometry: Geometry::new(width, height, mode),
            cells: vec![SubcellCell::default(); usize::from(width) * usize::from(height)],
            inks: InkTable::default(),
        }
    }

    /// Make this raster a blank one of `width × height` cells in `mode`, keeping its storage, its
    /// substitution and its line clipping: a raster reused frame after frame allocates only when
    /// it grows.
    pub fn reset(&mut self, width: u16, height: u16, mode: SubcellMode) {
        self.width = width;
        self.height = height;
        self.mode = mode;
        self.geometry = Geometry::new(width, height, mode);
        self.cells.clear();
        self.cells.resize(
            usize::from(width) * usize::from(height),
            SubcellCell::default(),
        );
        self.inks.clear();
    }

    /// Return this raster with `substitution` for Braille cells (other modes ignore it).
    #[must_use]
    pub const fn substitution(mut self, substitution: BlockSubstitution) -> Self {
        self.substitution = substitution;
        self
    }

    /// Return this raster sampling clipped strokes as `line_clip` says.
    #[must_use]
    pub const fn line_clip(mut self, line_clip: SubcellLineClip) -> Self {
        self.line_clip = line_clip;
        self
    }

    /// Width in cells.
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    /// Height in cells.
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    /// The output mode.
    #[must_use]
    pub const fn mode(&self) -> SubcellMode {
        self.mode
    }

    /// Width in dots.
    #[must_use]
    pub const fn dot_width(&self) -> i64 {
        self.geometry.dot_width
    }

    /// Height in dots.
    #[must_use]
    pub const fn dot_height(&self) -> i64 {
        self.geometry.dot_height
    }

    /// Number of cells stored: always `width × height`, whatever was drawn.
    #[must_use]
    pub const fn cell_count(&self) -> usize {
        self.cells.len()
    }

    /// Remove every dot and ink.
    pub fn clear(&mut self) {
        self.cells.fill(SubcellCell::default());
        self.inks.clear();
    }

    /// Remove every dot and the ink of cell `(x, y)`; cells off the raster are ignored.
    ///
    /// A mark that must read cleanly whatever strokes already cross its cell (an arrowhead
    /// where several strokes converge on one port) clears the cell before it is drawn.
    pub fn clear_cell(&mut self, x: u16, y: u16) {
        if x < self.width && y < self.height {
            let index = usize::from(y) * usize::from(self.width) + usize::from(x);
            self.cells[index] = SubcellCell::default();
        }
    }

    /// The coverage mask of cell `(x, y)`, in this mode's bit layout ([`SubcellMode::dot_bit`]).
    #[must_use]
    pub fn mask(&self, x: u16, y: u16) -> u8 {
        self.cell(x, y).map_or(0, |cell| cell.mask)
    }

    /// The ink of cell `(x, y)`, if any dot was set there.
    #[must_use]
    pub fn ink(&self, x: u16, y: u16) -> Option<SubcellInk> {
        let cell = self.cell(x, y)?;
        (cell.ink != 0).then(|| SubcellInk {
            style: self.inks.style(cell.ink),
            priority: cell.priority,
        })
    }

    /// Whether the dot at `(px, py)` is set.
    #[must_use]
    pub fn dot_at(&self, px: i64, py: i64) -> bool {
        self.locate(px, py)
            .is_some_and(|(index, bit)| self.cells[index].mask & bit != 0)
    }

    /// The glyph and style of cell `(x, y)`, or `None` when it has no dots.
    #[must_use]
    pub fn glyph(&self, x: u16, y: u16) -> Option<(char, Style)> {
        let cell = self.cell(x, y)?;
        if cell.mask == 0 {
            return None;
        }
        Some((
            self.mode.glyph(cell.mask, self.substitution),
            self.inks.style(cell.ink),
        ))
    }

    /// Paint every cell with dots, the raster's top-left cell at local `(x, y)`.
    pub fn paint(&self, cx: &mut PaintCx<'_, '_>, x: i32, y: i64) {
        let width = usize::from(self.width);
        cx.rasterize_chars(LocalRect::new(x, y, self.width, self.height), |x, y| {
            let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y)) else {
                return None;
            };
            if x >= width {
                return None;
            }
            let cell = self.cells.get(y * width + x)?;
            (cell.mask != 0).then(|| {
                (
                    self.mode.glyph(cell.mask, self.substitution),
                    self.inks.style(cell.ink),
                )
            })
        });
    }

    /// Set the dot at integer `(px, py)`; dots outside the raster are ignored.
    pub fn dot(&mut self, px: i64, py: i64, ink: SubcellInk) {
        let ink = self.inks.intern(ink);
        self.dot_id(px, py, ink);
    }

    /// [`Self::dot`] with an interned ink: the one per-dot path every primitive takes.
    #[inline]
    fn dot_id(&mut self, px: i64, py: i64, ink: InkId) {
        let g = &self.geometry;
        if px < 0 || py < 0 || px >= g.dot_width || py >= g.dot_height {
            return;
        }
        // Both are on the raster, so non-negative and below its dot extent; the remainders are
        // below the dots per cell.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let (index, bit) = (
            ((py >> g.down_shift) as usize) * usize::from(self.width)
                + (px >> g.across_shift) as usize,
            g.bits[(px & g.across_mask) as usize][(py & g.down_mask) as usize],
        );
        let cell = &mut self.cells[index];
        cell.mask |= bit;
        if cell.ink == 0 || ink.priority >= cell.priority {
            cell.ink = ink.style;
            cell.priority = ink.priority;
        }
    }

    /// A cell's dots and its ink (priority and style), as it reads.
    fn resolved(&self, cell: SubcellCell) -> (u8, Option<(u8, Style)>) {
        (
            cell.mask,
            (cell.ink != 0).then(|| (cell.priority, self.inks.style(cell.ink))),
        )
    }

    /// A plotter of one stroke's dots in `ink` (see [`Plot`]).
    fn plot(&mut self, ink: InkId) -> Plot<'_> {
        Plot {
            geometry: self.geometry,
            width: usize::from(self.width),
            cells: &mut self.cells,
            ink,
        }
    }

    /// Set the dot containing `(x, y)`.
    pub fn point(&mut self, x: f64, y: f64, ink: SubcellInk) {
        if let (Some(px), Some(py)) = (dot_index(x), dot_index(y)) {
            self.dot(px, py, ink);
        }
    }

    /// A straight stroke from `a` to `b`, clipped to the raster grown by one dot on every side.
    ///
    /// It sets the dots under evenly spaced samples (about 1.2 per dot of the longer axis), the
    /// first in `a`'s dot and the last in `b`'s when they are on the raster. A clipped segment is
    /// sampled as the raster's [`SubcellLineClip`] says.
    pub fn line(&mut self, a: (f64, f64), b: (f64, f64), ink: SubcellInk) {
        self.stroke(ink).line(a, b);
    }

    /// A pen drawing strokes in `ink`, interned once for all of them: a caller drawing many
    /// pieces in one ink (a connector's segments) draws exactly what [`Self::line`],
    /// [`Self::polyline`] and [`Self::cubic`] draw, without looking the ink up for each.
    pub fn stroke(&mut self, ink: SubcellInk) -> SubcellStroke<'_> {
        let ink = self.inks.intern(ink);
        SubcellStroke { raster: self, ink }
    }

    #[allow(clippy::many_single_char_names)] // a, b, w, h, s, t: the sampling's own names
    fn line_id(&mut self, a: (f64, f64), b: (f64, f64), ink: InkId) {
        if !(a.0.is_finite() && a.1.is_finite() && b.0.is_finite() && b.1.is_finite()) {
            return;
        }
        let (w, h) = self.dot_extent();
        let inside =
            |p: (f64, f64)| (-1.0..=w + 1.0).contains(&p.0) && (-1.0..=h + 1.0).contains(&p.1);
        // A segment inside the grown raster needs no clipping: both clippings would keep it
        // whole (no side cuts it), so it skips their divisions.
        let (a, (dx, dy), (t0, t1)) = if inside(a) && inside(b) {
            (a, (b.0 - a.0, b.1 - a.1), (0.0, 1.0))
        } else if self.line_clip == SubcellLineClip::Parametric {
            let Some((d, t)) = self.parametric_clip(a, b) else {
                return;
            };
            (a, d, t)
        } else {
            let Some((a, b)) = self.clip(a, b) else {
                return;
            };
            (a, (b.0 - a.0, b.1 - a.1), (0.0, 1.0))
        };
        let length = (t1 - t0) * dx.abs().max(dy.abs());
        // Clipped to the raster, so the count stays viewport-sized.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let steps = (length * 1.2).ceil().max(1.0) as u64;
        plot_samples(&mut self.plot(ink), a, (dx, dy), (t0, t1), steps);
    }

    /// The direction of segment `a → b` and the parameter interval of it inside the raster
    /// grown by one dot, if any (classic Liang–Barsky, for [`SubcellLineClip::Parametric`]).
    #[allow(clippy::many_single_char_names)] // a, b, w, h, p, q, r, t: the algorithm's own names
    fn parametric_clip(&self, a: (f64, f64), b: (f64, f64)) -> Option<((f64, f64), (f64, f64))> {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        if !(dx.is_finite() && dy.is_finite()) {
            return None;
        }
        let (w, h) = self.dot_extent();
        let (mut t0, mut t1) = (0.0_f64, 1.0_f64);
        for (p, q) in [
            (-dx, a.0 + 1.0),
            (dx, w + 1.0 - a.0),
            (-dy, a.1 + 1.0),
            (dy, h + 1.0 - a.1),
        ] {
            if p == 0.0 {
                if q < 0.0 {
                    return None;
                }
            } else {
                let r = q / p;
                if p < 0.0 {
                    t0 = t0.max(r);
                } else {
                    t1 = t1.min(r);
                }
            }
        }
        (t0 <= t1).then_some(((dx, dy), (t0, t1)))
    }

    /// Strokes joining consecutive `points`.
    pub fn polyline(&mut self, points: &[(f64, f64)], ink: SubcellInk) {
        self.stroke(ink).polyline(points);
    }

    /// A stroke joining integer dots `a` and `b` with Bresenham's algorithm (both ends set).
    ///
    /// Endpoints more than one dot off the raster are first clipped to the raster grown by one dot
    /// and rounded to the nearest dot, so the visible part costs only its own length; that part
    /// may then differ by a dot from an unclipped stroke near the raster's edge.
    pub fn dot_line(&mut self, a: (i64, i64), b: (i64, i64), ink: SubcellInk) {
        let ink = self.inks.intern(ink);
        let inside = |p: (i64, i64)| {
            (-1..=self.dot_width()).contains(&p.0) && (-1..=self.dot_height()).contains(&p.1)
        };
        let (a, b) = if inside(a) && inside(b) {
            (a, b)
        } else {
            // Dot indices convert exactly far beyond any viewport; the rest only need direction.
            #[allow(clippy::cast_precision_loss)]
            let (fa, fb) = ((a.0 as f64, a.1 as f64), (b.0 as f64, b.1 as f64));
            let Some((ca, cb)) = self.clip(fa, fb) else {
                return;
            };
            let at = |p: (f64, f64)| (nearest_dot(p.0), nearest_dot(p.1));
            (at(ca), at(cb))
        };
        let dx = (b.0 - a.0).abs();
        let dy = -(b.1 - a.1).abs();
        let sx = if a.0 < b.0 { 1 } else { -1 };
        let sy = if a.1 < b.1 { 1 } else { -1 };
        let mut error = dx + dy;
        let (mut x, mut y) = a;
        let mut plot = self.plot(ink);
        loop {
            plot.dot(x, y);
            if (x, y) == b {
                break;
            }
            let double_error = error.saturating_mul(2);
            if double_error >= dy {
                error += dy;
                x += sx;
            }
            if double_error <= dx {
                error += dx;
                y += sy;
            }
        }
    }

    /// A cubic Bézier with control points `p`, followed with [`SubcellCurve::DEFAULT`].
    pub fn cubic(&mut self, p: [(f64, f64); 4], ink: SubcellInk) {
        self.cubic_with(p, SubcellCurve::DEFAULT, ink);
    }

    /// A cubic Bézier with control points `p`, followed as finely as `curve` asks.
    ///
    /// The curve is halved (de Casteljau at `t = ½`) until both inner control points of a piece
    /// lie within `curve.flatness` of its chord, or `curve.max_depth` halvings are reached; each
    /// such piece is drawn as a [`Self::line`]. A piece whose control hull (which contains it)
    /// lies entirely off the raster grown by one dot is dropped without further work.
    pub fn cubic_with(&mut self, p: [(f64, f64); 4], curve: SubcellCurve, ink: SubcellInk) {
        self.stroke(ink).cubic_with(p, curve);
    }

    fn cubic_piece(&mut self, p: [(f64, f64); 4], curve: SubcellCurve, ink: InkId, depth: u8) {
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for (x, y) in p {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
        let (w, h) = self.dot_extent();
        if x1 < -1.0 || y1 < -1.0 || x0 > w + 1.0 || y0 > h + 1.0 {
            return;
        }
        // Flat when the inner control points sit close to the chord.
        let (vx, vy) = (p[3].0 - p[0].0, p[3].1 - p[0].1);
        let length = libm::hypot(vx, vy).max(1e-9);
        let distance =
            |c: (f64, f64)| vx.mul_add(c.1 - p[0].1, -(vy * (c.0 - p[0].0))).abs() / length;
        if depth >= curve.max_depth || distance(p[1]).max(distance(p[2])) < curve.flatness {
            self.line_id(p[0], p[3], ink);
            return;
        }
        let mid = |a: (f64, f64), b: (f64, f64)| (f64::midpoint(a.0, b.0), f64::midpoint(a.1, b.1));
        let (ab, bc, cd) = (mid(p[0], p[1]), mid(p[1], p[2]), mid(p[2], p[3]));
        let (left, right) = (mid(ab, bc), mid(bc, cd));
        let m = mid(left, right);
        self.cubic_piece([p[0], ab, left, m], curve, ink, depth + 1);
        self.cubic_piece([m, right, cd, p[3]], curve, ink, depth + 1);
    }

    /// Set every dot in columns `x0..x1` and rows `y0..y1` (half-open), clipped to the raster.
    pub fn fill_rect(&mut self, x0: i64, y0: i64, x1: i64, y1: i64, ink: SubcellInk) {
        let (x0, x1) = (x0.max(0), x1.min(self.dot_width()));
        let (y0, y1) = (y0.max(0), y1.min(self.dot_height()));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let ink = self.inks.intern(ink);
        for py in y0..y1 {
            for px in x0..x1 {
                self.dot_id(px, py, ink);
            }
        }
    }

    /// A circle of `radius` dots around `center`, filled or as a ring.
    ///
    /// A filled circle sets every dot whose center lies within `radius`; a ring sets every dot
    /// whose center lies within half a dot's diagonal of the circle, which keeps it connected.
    /// Only dots near the circle's bounding box are visited.
    pub fn circle(&mut self, center: (f64, f64), radius: f64, filled: bool, ink: SubcellInk) {
        if !(center.0.is_finite() && center.1.is_finite() && radius.is_finite()) || radius <= 0.0 {
            return;
        }
        let reach = radius + 1.0;
        let (Some(x0), Some(x1), Some(y0), Some(y1)) = (
            dot_index(center.0 - reach),
            dot_index(center.0 + reach),
            dot_index(center.1 - reach),
            dot_index(center.1 + reach),
        ) else {
            return;
        };
        let tolerance = std::f64::consts::FRAC_1_SQRT_2;
        let ink = self.inks.intern(ink);
        for py in y0.max(0)..=y1.min(self.dot_height() - 1) {
            for px in x0.max(0)..=x1.min(self.dot_width() - 1) {
                // Dot indices on a viewport convert exactly.
                #[allow(clippy::cast_precision_loss)]
                let distance = libm::hypot(px as f64 + 0.5 - center.0, py as f64 + 0.5 - center.1);
                let hit = if filled {
                    distance <= radius
                } else {
                    (distance - radius).abs() <= tolerance
                };
                if hit {
                    self.dot_id(px, py, ink);
                }
            }
        }
    }

    /// Set every dot of the raster for which `covered(px, py)` is true, row by row.
    pub fn fill_where(&mut self, ink: SubcellInk, mut covered: impl FnMut(i64, i64) -> bool) {
        let ink = self.inks.intern(ink);
        for py in 0..self.dot_height() {
            for px in 0..self.dot_width() {
                if covered(px, py) {
                    self.dot_id(px, py, ink);
                }
            }
        }
    }

    /// An arrowhead two dots long whose tip is the dot containing `tip`.
    ///
    /// Pointing right, it is the tip dot plus the three dots of the column behind it centered on
    /// the tip's row (the shape of `⠗` when the tip sits on a Braille cell's second dot row).
    /// A [`Self::line`] ending at `tip` ends on the tip dot and, when straight along `direction`,
    /// runs along the tip's row (or column), so the two meet at any sub-cell offset.
    pub fn arrowhead(&mut self, tip: (f64, f64), direction: SubcellDirection, ink: SubcellInk) {
        self.arrowhead_with_length(tip, direction, 2, ink);
    }

    /// An arrowhead `length` dots long (at least one: the tip alone): the dot row (or column)
    /// `k` dots behind the tip spans `k` dots to each side of the axis.
    pub fn arrowhead_with_length(
        &mut self,
        tip: (f64, f64),
        direction: SubcellDirection,
        length: u8,
        ink: SubcellInk,
    ) {
        let (Some(tx), Some(ty)) = (dot_index(tip.0), dot_index(tip.1)) else {
            return;
        };
        let length = i64::from(length.max(1));
        // Every dot lies within `length` dots of the tip, so a tip farther off the raster
        // than that draws nothing; skipping it also keeps the offsets below from overflowing
        // a saturated far-off tip.
        let reach = |t: i64, extent: i64| t > -length && t < extent + length;
        if !reach(tx, self.dot_width()) || !reach(ty, self.dot_height()) {
            return;
        }
        let ink = self.inks.intern(ink);
        for k in 0..length {
            for side in -k..=k {
                let (px, py) = match direction {
                    SubcellDirection::Right => (tx - k, ty + side),
                    SubcellDirection::Left => (tx + k, ty + side),
                    SubcellDirection::Down => (tx + side, ty - k),
                    SubcellDirection::Up => (tx + side, ty + k),
                };
                self.dot_id(px, py, ink);
            }
        }
    }

    fn cell(&self, x: u16, y: u16) -> Option<&SubcellCell> {
        if x >= self.width || y >= self.height {
            return None;
        }
        self.cells
            .get(usize::from(y) * usize::from(self.width) + usize::from(x))
    }

    /// The cell index and mask bit of dot `(px, py)`, if it is on the raster.
    fn locate(&self, px: i64, py: i64) -> Option<(usize, u8)> {
        let g = &self.geometry;
        if px < 0 || py < 0 || px >= g.dot_width || py >= g.dot_height {
            return None;
        }
        // On the raster: non-negative, and the remainders are below the dots per cell.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let located = (
            ((py >> g.down_shift) as usize) * usize::from(self.width)
                + (px >> g.across_shift) as usize,
            g.bits[(px & g.across_mask) as usize][(py & g.down_mask) as usize],
        );
        Some(located)
    }

    /// The raster's size in dots, as coordinates.
    const fn dot_extent(&self) -> (f64, f64) {
        // Dot counts of a viewport convert exactly.
        #[allow(clippy::cast_precision_loss)]
        let extent = (self.dot_width() as f64, self.dot_height() as f64);
        extent
    }

    /// The part of segment `a → b` inside the raster grown by one dot, if any (Liang–Barsky).
    ///
    /// An end cut by a side of that box lands exactly on the side, and the other coordinate is
    /// interpolated, so far-off endpoints (where interpolating both coordinates would lose whole
    /// dots to rounding) still give the exact crossing along the axis they are cut on. A segment
    /// too long for its extent to be finite is split in half first.
    #[allow(clippy::many_single_char_names)] // a, b, w, h, p, q, r, t: the algorithm's own names
    fn clip(&self, a: (f64, f64), b: (f64, f64)) -> Option<((f64, f64), (f64, f64))> {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        if !(dx.is_finite() && dy.is_finite()) {
            let mid = (f64::midpoint(a.0, b.0), f64::midpoint(a.1, b.1));
            return match (self.clip(a, mid), self.clip(mid, b)) {
                (Some((start, _)), Some((_, end))) => Some((start, end)),
                (first, second) => first.or(second),
            };
        }
        let (w, h) = self.dot_extent();
        // Each side: (p, q, axis, coordinate) of the box edge it stands for.
        let sides = [
            (-dx, a.0 + 1.0, 0, -1.0),
            (dx, w + 1.0 - a.0, 0, w + 1.0),
            (-dy, a.1 + 1.0, 1, -1.0),
            (dy, h + 1.0 - a.1, 1, h + 1.0),
        ];
        let (mut t0, mut t1) = (0.0_f64, 1.0_f64);
        let (mut cut0, mut cut1) = (None, None);
        for (p, q, axis, edge) in sides {
            if p == 0.0 {
                if q < 0.0 {
                    return None;
                }
            } else {
                let r = q / p;
                if p < 0.0 {
                    if r > t0 {
                        t0 = r;
                        cut0 = Some((axis, edge));
                    }
                } else if r < t1 {
                    t1 = r;
                    cut1 = Some((axis, edge));
                }
            }
        }
        if t0 > t1 {
            return None;
        }
        let at = |t: f64, cut: Option<(u8, f64)>| {
            let mut point = (dx.mul_add(t, a.0), dy.mul_add(t, a.1));
            match cut {
                Some((0, edge)) => point.0 = edge,
                Some((_, edge)) => point.1 = edge,
                None => {}
            }
            point
        };
        let start = if cut0.is_some() { at(t0, cut0) } else { a };
        let end = if cut1.is_some() { at(t1, cut1) } else { b };
        Some((start, end))
    }
}

/// The dot index containing coordinate `v`, if it is finite.
fn dot_index(v: f64) -> Option<i64> {
    // `as` saturates far-off coordinates, which every primitive then clips.
    #[allow(clippy::cast_possible_truncation)]
    v.is_finite().then(|| v.floor() as i64)
}

/// The dot index containing coordinate `v`, which the caller knows is finite (a NaN would
/// land on dot 0).
#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
const fn finite_dot_index(v: f64) -> i64 {
    // `as` saturates far-off coordinates, which every primitive then clips.
    #[allow(clippy::cast_possible_truncation)]
    let dot = v.floor() as i64;
    dot
}

/// The dot index nearest coordinate `v` (callers pass clipped, finite values).
const fn nearest_dot(v: f64) -> i64 {
    // Clipped to the raster before rounding.
    #[allow(clippy::cast_possible_truncation)]
    let dot = v.round() as i64;
    dot
}

/// The Braille mask bit of the dot at `(x, y)` within a cell (2 × 4); zero outside it.
#[must_use]
pub fn braille_dot_bit(x: u8, y: u8) -> u8 {
    SubcellMode::Braille.dot_bit(x, y)
}

/// The Braille pattern for `mask` (`U+2800 + mask`).
#[must_use]
pub fn braille_glyph(mask: u8) -> char {
    char::from_u32(0x2800 + u32::from(mask)).unwrap_or('\u{2800}')
}

/// The block glyph for a quadrant `mask` (top-left 1, top-right 2, bottom-left 4,
/// bottom-right 8); a space for an empty mask.
#[must_use]
pub const fn quadrant_glyph(mask: u8) -> char {
    match mask & 0x0f {
        0x01 => '▘',
        0x02 => '▝',
        0x03 => '▀',
        0x04 => '▖',
        0x05 => '▌',
        0x06 => '▞',
        0x07 => '▛',
        0x08 => '▗',
        0x09 => '▚',
        0x0a => '▐',
        0x0b => '▜',
        0x0c => '▄',
        0x0d => '▙',
        0x0e => '▟',
        0x0f => '█',
        _ => ' ',
    }
}

/// The block glyph for a half-block `mask` (upper 1, lower 2); a space for an empty mask.
#[must_use]
pub const fn half_block_glyph(mask: u8) -> char {
    match mask & 0x03 {
        0x01 => '▀',
        0x02 => '▄',
        0x03 => '█',
        _ => ' ',
    }
}

/// The half block showing a Braille `mask` exactly, if one does: the top three dot rows as
/// the upper half, the bottom dot row as the lower half.
#[must_use]
pub const fn braille_as_half_block(mask: u8) -> Option<char> {
    match (mask & 0x3f, mask & 0xc0) {
        (0x3f, 0x00) => Some('▀'),
        (0x00, 0xc0) => Some('▄'),
        (0x3f, 0xc0) => Some('█'),
        _ => None,
    }
}

/// The quadrant glyph showing a Braille `mask` exactly, if one does: each top quadrant is its
/// column's top three dots (all or none), each bottom quadrant its column's bottom dot.
#[must_use]
pub const fn braille_as_quadrant(mask: u8) -> Option<char> {
    let top_left = mask & 0x07;
    let top_right = mask & 0x38;
    let mut quadrants = 0u8;
    if top_left == 0x07 {
        quadrants |= 0x01;
    } else if top_left != 0 {
        return None;
    }
    if top_right == 0x38 {
        quadrants |= 0x02;
    } else if top_right != 0 {
        return None;
    }
    if mask & 0x40 != 0 {
        quadrants |= 0x04;
    }
    if mask & 0x80 != 0 {
        quadrants |= 0x08;
    }
    Some(quadrant_glyph(quadrants))
}

/// The glyph for a Braille `mask` under `substitution`.
#[must_use]
pub fn compose_braille(mask: u8, substitution: BlockSubstitution) -> char {
    match substitution {
        BlockSubstitution::None => braille_glyph(mask),
        BlockSubstitution::HalfBlockFirst => braille_as_half_block(mask)
            .or_else(|| braille_as_quadrant(mask))
            .unwrap_or_else(|| braille_glyph(mask)),
        BlockSubstitution::QuadrantFirst => braille_as_quadrant(mask)
            .or_else(|| braille_as_half_block(mask))
            .unwrap_or_else(|| braille_glyph(mask)),
    }
}

#[cfg(test)]
mod bench;
#[cfg(test)]
mod tests;
