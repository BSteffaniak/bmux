//! Connectors: the lines a plane draws between its items.
//!
//! A [`Connector`] is a route in *world* coordinates (the plane's own units) from one item to
//! another, with an ink. A [`ConnectorLayer`] projects routes to the screen through a
//! [`WorldToScreen`] projection (the plane's camera) and strokes them on a
//! [`SubcellRaster`], so they move by sub-cell amounts while the camera glides and keep the same
//! shape at every zoom.
//!
//! # Routes
//!
//! Routes follow `bmux_arrange`'s connector contract. A route starts on the source item's far
//! side and ends on the target item's near side (right then left side when flowing
//! [`ConnectorFlow::LeftToRight`], bottom then top when flowing
//! [`ConnectorFlow::TopToBottom`]). Consecutive point pairs alternate: the first pair crosses
//! the gap between two layers and is drawn as a cubic S-curve whose ends are tangent to the
//! flow, the next pair runs along a layer and is drawn straight, and so on. A route of fewer
//! than two points draws nothing.
//!
//! # Inks and draw order
//!
//! Each connector brings its own [`ConnectorInk`]: a priority, a colour, and a fade factor that
//! blends the colour toward the layer's [`ConnectorLayer::fade_toward`] colour (the background,
//! so faded connectors recede). Strokes are drawn in ascending (priority, position) order and a
//! raster cell keeps the ink of its most important dot, so a highlighted connector wins every
//! cell it shares with ordinary ones, whatever the input order.
//!
//! Connectors are drawn *under* items: paint the layer (or draw it into a raster together with
//! other sub-cell marks and paint that), then paint items over it. The raster leaves cells
//! without dots untouched.
//!
//! # Ports and arrowheads
//!
//! With [`ConnectorLayer::arrowheads`] on, every connector ends in an arrowhead in the cell just
//! before its target (left of it flowing left to right, above it flowing top to bottom), on the
//! target's *port line*: the text row holding the item's vertical middle (or, top to bottom, the
//! text column holding its horizontal middle); see [`ConnectorLayer::port_line`]. The
//! arrowhead's cell is cleared first, so converging strokes never blur it, and it takes the
//! connector's colour at the highest priority. The arrowhead is drawn with dots on the
//! stroke's grid rather than as a glyph: a Braille right arrowhead is `⠗`, its tip on the
//! cell's dot row 1, and a downward one is `⡤`, its tip on dot column 0 of the bottom row.
//! Arrowhead dots never leave their own cell, so marks beside an arrowhead keep their dots
//! and colour.
//!
//! The first and last points of every route then snap across the flow to their item's port
//! (dot row 1 of the port row, or dot column 0 of the port column), so strokes meet their
//! arrowheads exactly at any camera offset, rather than wherever the exact middle of an item
//! falls within its port cell. Port lines come from each item's own bounds, so items of
//! different sizes work. Without arrowheads (items too small to carry them) routes are drawn
//! exactly as projected.
//!
//! # Culling
//!
//! A connector whose projected points' bounding box lies entirely off the layer's area is
//! skipped; the raster clips the rest, so a connector mostly off screen costs only its visible
//! part.
//!
//! # Parity
//!
//! On [`ConnectorLayer::raster`]'s raster (Braille, sampling clipped strokes with
//! [`SubcellLineClip::Parametric`]) this reproduces bdag's asset-graph edges cell for cell,
//! glyphs and colours: the projection, port, snapping, arrowhead, ordering, culling and fading
//! rules are bdag's, and the tests check fixtures generated from bdag's own drawing code.
//!
//! # Integration
//!
//! [`WorldToScreen`] is the seam to the plane's camera. A camera centred on world `(x, y)` at
//! `zoom` over a viewport `v` matches bdag (and the parity fixtures) when it maps
//! `(wx, wy)` to `((wx - x).mul_add(zoom, v.x + v.width / 2), (wy - y).mul_add(zoom, v.y +
//! v.height / 2))`, computed in that order. Closures implement the trait, so a camera type can
//! also be adapted with `|x, y| camera.to_screen(x, y)`.

use bmux_color::Rgb;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Style};
use bmux_tui::subcell::{
    SubcellDirection, SubcellInk, SubcellLineClip, SubcellMode, SubcellRaster,
};

/// Maps world coordinates to screen cells (fractional), in the frame the layer's area is in.
pub trait WorldToScreen {
    /// The screen position of world point `(x, y)`, in cells.
    fn to_screen(&self, x: f64, y: f64) -> (f64, f64);
}

impl<F: Fn(f64, f64) -> (f64, f64)> WorldToScreen for F {
    fn to_screen(&self, x: f64, y: f64) -> (f64, f64) {
        self(x, y)
    }
}

/// Which way connectors flow: the axis routes advance along.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ConnectorFlow {
    /// Routes leave items on the right and enter them on the left; arrowheads point right.
    #[default]
    LeftToRight,
    /// Routes leave items at the bottom and enter them at the top; arrowheads point down.
    TopToBottom,
}

/// An item's rectangle in world coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ItemBounds {
    /// Left edge.
    pub x: f64,
    /// Top edge.
    pub y: f64,
    /// Width.
    pub width: f64,
    /// Height.
    pub height: f64,
}

impl ItemBounds {
    /// The rectangle with top-left corner `(x, y)` and the given size.
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// How a connector is coloured and how much it matters where connectors share cells.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConnectorInk {
    /// Importance: higher priorities are drawn later and win the cells they share.
    pub priority: u8,
    /// The stroke colour before fading.
    pub color: Rgb,
    /// How far the colour is blended toward the layer's fade colour: 0 not at all, 1 entirely.
    pub fade: f64,
}

impl ConnectorInk {
    /// Ink of `color` at `priority`, unfaded.
    #[must_use]
    pub const fn new(priority: u8, color: Rgb) -> Self {
        Self {
            priority,
            color,
            fade: 0.0,
        }
    }

    /// Return this ink blended `fade` of the way toward the layer's fade colour.
    #[must_use]
    pub const fn faded(mut self, fade: f64) -> Self {
        self.fade = fade;
        self
    }
}

/// A route between two items, in world coordinates. See the [module docs](self).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Connector<'a> {
    /// The route: alternating gap (curved) and layer (straight) segments.
    pub points: &'a [(f64, f64)],
    /// The item the route leaves.
    pub source: ItemBounds,
    /// The item the route enters (and its arrowhead points at).
    pub target: ItemBounds,
    /// Colour and priority.
    pub ink: ConnectorInk,
}

impl<'a> Connector<'a> {
    /// A connector along `points` from `source` to `target`.
    #[must_use]
    pub const fn new(
        points: &'a [(f64, f64)],
        source: ItemBounds,
        target: ItemBounds,
        ink: ConnectorInk,
    ) -> Self {
        Self {
            points,
            source,
            target,
            ink,
        }
    }
}

/// Draws connectors through a projection onto a sub-cell raster covering `area`.
///
/// `area` is in the projection's screen frame, and is where [`Self::paint`] puts the raster in
/// the paint context's local frame. See the [module docs](self).
#[derive(Debug, Clone, Copy)]
pub struct ConnectorLayer<'a, P: ?Sized> {
    projection: &'a P,
    area: Rect,
    flow: ConnectorFlow,
    arrowheads: bool,
    fade_toward: Rgb,
}

impl<'a, P: WorldToScreen + ?Sized> ConnectorLayer<'a, P> {
    /// A layer projecting through `projection` onto `area`: flowing left to right, without
    /// arrowheads, fading toward black.
    #[must_use]
    pub const fn new(projection: &'a P, area: Rect) -> Self {
        Self {
            projection,
            area,
            flow: ConnectorFlow::LeftToRight,
            arrowheads: false,
            fade_toward: Rgb::new(0, 0, 0),
        }
    }

    /// Return this layer flowing `flow`.
    #[must_use]
    pub const fn flow(mut self, flow: ConnectorFlow) -> Self {
        self.flow = flow;
        self
    }

    /// Return this layer drawing arrowheads (and snapping route ends to ports) when `on`.
    #[must_use]
    pub const fn arrowheads(mut self, on: bool) -> Self {
        self.arrowheads = on;
        self
    }

    /// Return this layer fading inks toward `color` (usually the background).
    #[must_use]
    pub const fn fade_toward(mut self, color: Rgb) -> Self {
        self.fade_toward = color;
        self
    }

    /// The area the layer covers, in the projection's screen frame.
    #[must_use]
    pub const fn area(&self) -> Rect {
        self.area
    }

    /// A blank Braille raster covering the layer's area, sampling clipped strokes with
    /// [`SubcellLineClip::Parametric`] (as bdag does).
    #[must_use]
    pub fn raster(&self) -> SubcellRaster {
        SubcellRaster::new(self.area.width, self.area.height, SubcellMode::Braille)
            .line_clip(SubcellLineClip::Parametric)
    }

    /// Draw `connectors` into a new raster and paint it with its top-left cell at the area's
    /// origin, in `cx`'s local frame. Paint items afterwards: connectors go under them.
    pub fn paint(&self, cx: &mut PaintCx<'_, '_>, connectors: &[Connector<'_>]) {
        let mut raster = self.raster();
        self.draw(&mut raster, connectors);
        raster.paint(cx, i32::from(self.area.x), i64::from(self.area.y));
    }

    /// Draw `connectors` into `raster` (which covers the layer's area): their strokes, then
    /// their arrowheads when the layer has them.
    ///
    /// Any raster mode works (coordinates scale by its dots per cell); bdag's look and parity
    /// need a raster like [`Self::raster`]'s: Braille, with parametric line clipping.
    pub fn draw(&self, raster: &mut SubcellRaster, connectors: &[Connector<'_>]) {
        self.draw_strokes(raster, connectors);
        if self.arrowheads {
            self.draw_arrowheads(raster, connectors);
        }
    }

    /// Draw the strokes of `connectors`, lowest priority first; when the layer has arrowheads,
    /// route ends snap to their items' ports.
    pub fn draw_strokes(&self, raster: &mut SubcellRaster, connectors: &[Connector<'_>]) {
        let (across, down) = dots_per_cell(raster.mode());
        let (ox, oy) = (f64::from(self.area.x), f64::from(self.area.y));
        let (w, h) = (f64::from(self.area.width), f64::from(self.area.height));
        let mut order: Vec<(u8, usize)> = connectors
            .iter()
            .enumerate()
            .map(|(i, connector)| (connector.ink.priority, i))
            .collect();
        order.sort_unstable();
        let mut points = Vec::new();
        for (_, i) in order {
            let connector = &connectors[i];
            if connector.points.len() < 2 {
                continue;
            }
            points.clear();
            points.extend(connector.points.iter().map(|&(x, y)| {
                let (sx, sy) = self.projection.to_screen(x, y);
                ((sx - ox) * across, (sy - oy) * down)
            }));
            if self.arrowheads {
                let last = points.len() - 1;
                let source = self.port_dot(connector.source, raster.mode());
                let target = self.port_dot(connector.target, raster.mode());
                match self.flow {
                    ConnectorFlow::LeftToRight => {
                        points[0].1 = source;
                        points[last].1 = target;
                    }
                    ConnectorFlow::TopToBottom => {
                        points[0].0 = source;
                        points[last].0 = target;
                    }
                }
            }
            // Cull connectors entirely off the area.
            let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for &(x, y) in &points {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
            if x1 < 0.0 || y1 < 0.0 || x0 > w * across || y0 > h * down {
                continue;
            }
            let ink = self.ink(connector.ink);
            for (segment, pair) in points.windows(2).enumerate() {
                let ((ax, ay), (bx, by)) = (pair[0], pair[1]);
                if segment % 2 == 0 {
                    // A gap between layers: an S-curve tangent to the flow at both ends.
                    let controls = match self.flow {
                        ConnectorFlow::LeftToRight => {
                            let dx = (bx - ax) * 0.5;
                            [(ax, ay), (ax + dx, ay), (bx - dx, by), (bx, by)]
                        }
                        ConnectorFlow::TopToBottom => {
                            let dy = (by - ay) * 0.5;
                            [(ax, ay), (ax, ay + dy), (bx, by - dy), (bx, by)]
                        }
                    };
                    raster.cubic(controls, ink);
                } else {
                    // Along a layer: straight.
                    raster.line((ax, ay), (bx, by), ink);
                }
            }
        }
    }

    /// Draw the arrowheads of `connectors`, in input order (a later arrowhead on the same cell
    /// wins). Each clears its cell first; see the [module docs](self#ports-and-arrowheads).
    pub fn draw_arrowheads(&self, raster: &mut SubcellRaster, connectors: &[Connector<'_>]) {
        let mode = raster.mode();
        let (across, down) = mode.dots_per_cell();
        let (across, down) = (i64::from(across), i64::from(down));
        for connector in connectors {
            let target = connector.target;
            let (column, row, direction) = match self.flow {
                ConnectorFlow::LeftToRight => {
                    let (sx, _) = self
                        .projection
                        .to_screen(target.x, target.y + target.height / 2.0);
                    (
                        nearest_cell(sx)
                            .saturating_sub(1)
                            .saturating_sub(i64::from(self.area.x)),
                        self.port_line(target)
                            .saturating_sub(i64::from(self.area.y)),
                        SubcellDirection::Right,
                    )
                }
                ConnectorFlow::TopToBottom => {
                    let (_, sy) = self
                        .projection
                        .to_screen(target.x + target.width / 2.0, target.y);
                    (
                        self.port_line(target)
                            .saturating_sub(i64::from(self.area.x)),
                        nearest_cell(sy)
                            .saturating_sub(1)
                            .saturating_sub(i64::from(self.area.y)),
                        SubcellDirection::Down,
                    )
                }
            };
            let (Ok(x), Ok(y)) = (u16::try_from(column), u16::try_from(row)) else {
                continue;
            };
            if x >= raster.width() || y >= raster.height() {
                continue;
            }
            raster.clear_cell(x, y);
            let (tip_x, tip_y) = match direction {
                // The cell's last dot column, on the port's dot row.
                SubcellDirection::Right => {
                    (column * across + across - 1, row * down + (down - 1) / 2)
                }
                // The port's dot column, on the cell's last dot row.
                _ => (column * across + (across - 1) / 2, row * down + down - 1),
            };
            // The arrowhead's dots, two deep (the shape of `SubcellRaster::arrowhead`), kept
            // inside the cleared cell: a downward tip sits on dot column 0, so the left dot of
            // its base would otherwise land in the neighbouring cell at the highest priority,
            // adding a dot to whatever is drawn there and taking over its colour.
            let ink = self.ink(connector.ink).priority(u8::MAX);
            let cell_x = column * across..(column + 1) * across;
            let cell_y = row * down..(row + 1) * down;
            for k in 0..2_i64 {
                for side in -k..=k {
                    let (px, py) = match direction {
                        SubcellDirection::Right => (tip_x - k, tip_y + side),
                        _ => (tip_x + side, tip_y - k),
                    };
                    if cell_x.contains(&px) && cell_y.contains(&py) {
                        raster.dot(px, py, ink);
                    }
                }
            }
        }
    }

    /// The screen line `item`'s ports sit on, in the projection's cell frame: the text row
    /// holding its vertical middle flowing left to right, the text column holding its
    /// horizontal middle flowing top to bottom. Arrowheads (and one-row item labels that
    /// should line up with them) sit on this line.
    #[must_use]
    pub fn port_line(&self, item: ItemBounds) -> i64 {
        let screen = match self.flow {
            ConnectorFlow::LeftToRight => {
                self.projection
                    .to_screen(item.x, item.y + item.height / 2.0)
                    .1
            }
            ConnectorFlow::TopToBottom => {
                self.projection
                    .to_screen(item.x + item.width / 2.0, item.y)
                    .0
            }
        };
        floor_cell(screen)
    }

    /// Where a route meets `item`, across the flow, in dots relative to the area: the middle of
    /// dot row `(down - 1) / 2` of its port row (row 1 of a Braille cell) flowing left to
    /// right, of dot column `(across - 1) / 2` of its port column (column 0) top to bottom.
    fn port_dot(&self, item: ItemBounds, mode: SubcellMode) -> f64 {
        let (across, down) = mode.dots_per_cell();
        let (origin, dots) = match self.flow {
            ConnectorFlow::LeftToRight => (i64::from(self.area.y), down),
            ConnectorFlow::TopToBottom => (i64::from(self.area.x), across),
        };
        // Screen lines are viewport-sized.
        #[allow(clippy::cast_precision_loss)]
        let line = self.port_line(item).saturating_sub(origin) as f64;
        line.mul_add(f64::from(dots), f64::from((dots - 1) / 2) + 0.5)
    }

    /// The raster ink for `ink`: its colour faded toward the layer's fade colour.
    fn ink(&self, ink: ConnectorInk) -> SubcellInk {
        let rgb = if ink.fade == 0.0 {
            ink.color
        } else {
            mix(ink.color, self.fade_toward, ink.fade)
        };
        SubcellInk::new(Style::new().fg(Color::Rgb(rgb.r, rgb.g, rgb.b))).priority(ink.priority)
    }
}

/// Dots per cell of `mode`, as coordinates.
fn dots_per_cell(mode: SubcellMode) -> (f64, f64) {
    let (across, down) = mode.dots_per_cell();
    (f64::from(across), f64::from(down))
}

/// Blend `a` toward `b` by `t` (0 = a, 1 = b), per channel, rounded.
fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    // Clamped to 0..=255 before converting.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let channel = |x: u8, y: u8| -> u8 {
        (f64::from(y) - f64::from(x))
            .mul_add(t, f64::from(x))
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgb::new(channel(a.r, b.r), channel(a.g, b.g), channel(a.b, b.b))
}

/// The cell containing screen coordinate `v`.
const fn floor_cell(v: f64) -> i64 {
    // `as` saturates far-off coordinates, which the raster then ignores.
    #[allow(clippy::cast_possible_truncation)]
    let cell = v.floor() as i64;
    cell
}

/// The cell boundary nearest screen coordinate `v` (half up).
const fn nearest_cell(v: f64) -> i64 {
    floor_cell(v + 0.5)
}

#[cfg(test)]
mod parity_tests;
#[cfg(test)]
mod tests;
