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
//! [`ConnectorFlow::TopToBottom`], left then right [`ConnectorFlow::RightToLeft`], top then
//! bottom [`ConnectorFlow::BottomToTop`]). Consecutive point pairs alternate: the first pair
//! crosses the gap between two layers and is drawn as a cubic S-curve whose ends are tangent to
//! the flow, the next pair runs along a layer and is drawn straight, and so on. A route of fewer
//! than two points draws nothing.
//!
//! A layer has one flow ([`ConnectorLayer::flow`]); a connector inside a zone laid out in a flow
//! of its own draws in that flow instead ([`Connector::flow`], [`ConnectorSource::flow`]): its
//! curves, ports and arrowhead follow it.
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
//! before its target (left of it flowing left to right, above it flowing top to bottom, right of
//! it flowing right to left, below it flowing bottom to top), on the target's *port line*: the
//! text row holding the item's vertical middle (or, flowing vertically, the text column holding
//! its horizontal middle); see [`ConnectorLayer::port_line`]. The arrowhead's cell is cleared
//! first, so converging strokes never blur it, and it takes the connector's colour at the
//! highest priority. The arrowhead is drawn with dots on the stroke's grid rather than as a
//! glyph: a Braille right arrowhead is `⠗`, its tip on dot row 1 of the right
//! column; a left one `⠺`, its tip on dot row 1 of the left column; a downward one `⡤`, its tip
//! on dot column 0 of the bottom row; an upward one `⠓`, its tip on dot column 0 of the top
//! row. Arrowhead dots never leave their own cell, so marks beside an arrowhead keep their dots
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
//! # Sources
//!
//! Connectors can be described on demand through a [`ConnectorSource`] (a slice of
//! [`Connector`]s is one): its count, each connector's world bounds, route, target and ink. A
//! [`ConnectorSelection`] asks for the inks only of connectors whose bounds touch a world region
//! (the viewport, grown enough to hold every mark a connector outside it could leave on the
//! layer), so a frame of a large plane evaluates the inks of what is near the viewport rather
//! than of every connector, and reuses its buffers frame after frame. Drawing a selection's
//! strokes asks for each selected route once, and drawing its arrowheads asks only for targets.
//! The layer draws a selection exactly as it draws the whole set: the order, culling, ports and
//! arrowheads are unchanged.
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
    BlockSubstitution, SubcellDirection, SubcellInk, SubcellLineClip, SubcellMode, SubcellRaster,
};

use super::geometry::{WorldBounds, WorldRect};
use super::styles::mix;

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

/// Any projection maps world to screen: connectors, items, zones and labels can be drawn
/// through one (a camera's is [`super::PlaneState::projection`]).
impl WorldToScreen for bmux_tui::projection::Projection {
    fn to_screen(&self, x: f64, y: f64) -> (f64, f64) {
        self.apply([x, y]).into()
    }
}

/// Which way connectors flow: the axis routes advance along, and which way along it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ConnectorFlow {
    /// Routes leave items on the right and enter them on the left; arrowheads point right.
    #[default]
    LeftToRight,
    /// Routes leave items at the bottom and enter them at the top; arrowheads point down.
    TopToBottom,
    /// Routes leave items on the left and enter them on the right; arrowheads point left.
    RightToLeft,
    /// Routes leave items at the top and enter them at the bottom; arrowheads point up.
    BottomToTop,
}

impl ConnectorFlow {
    /// Whether routes advance along x (left to right or right to left).
    #[must_use]
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::LeftToRight | Self::RightToLeft)
    }

    /// Whether routes advance toward smaller coordinates (right to left or bottom to top).
    #[must_use]
    pub const fn is_reversed(self) -> bool {
        matches!(self, Self::RightToLeft | Self::BottomToTop)
    }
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
    /// The flow this connector is drawn in, when it differs from the layer's (a connector
    /// inside a zone with a flow of its own); `None` follows [`ConnectorLayer::flow`].
    pub flow: Option<ConnectorFlow>,
}

impl<'a> Connector<'a> {
    /// A connector along `points` from `source` to `target`, in the layer's flow.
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
            flow: None,
        }
    }

    /// Return this connector drawn in `flow` (`None`: the layer's).
    #[must_use]
    pub const fn flowing(mut self, flow: Option<ConnectorFlow>) -> Self {
        self.flow = flow;
        self
    }
}

/// A connector's route and the items it joins: everything but its ink.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConnectorRoute<'a> {
    /// The route: alternating gap (curved) and layer (straight) segments.
    pub points: &'a [(f64, f64)],
    /// The item the route leaves.
    pub source: ItemBounds,
    /// The item the route enters (and its arrowhead points at).
    pub target: ItemBounds,
}

impl ConnectorRoute<'_> {
    /// World bounds holding every point of the route and both items' rectangles: what
    /// [`ConnectorSource::bounds`] must at least cover.
    #[must_use]
    pub fn bounds(&self) -> WorldBounds {
        let mut bounds = WorldBounds::EMPTY;
        for item in [self.source, self.target] {
            bounds.include(&WorldRect::new(item.x, item.y, item.width, item.height));
        }
        for &(x, y) in self.points {
            bounds.include_point(x, y);
        }
        bounds
    }
}

/// Connectors described on demand, by index. See the [module docs](self#sources).
///
/// Each frame a plane asks for the bounds of every connector, for targets to decide whether
/// connectors draw arrowheads (every connector's when none of them gets one, as when items are
/// points), and for the route and ink of each connector whose bounds touch the viewport (grown
/// by three cells), at most once each. So a source can keep routes, bounds and targets and
/// compute inks from its own state as they are asked for. The default [`Self::bounds`] and
/// [`Self::target`] ask for the route: override them unless routes are cheap. Indexes are the
/// drawing order among connectors of equal priority, as positions in a slice are.
pub trait ConnectorSource {
    /// How many connectors there are.
    fn connector_count(&self) -> usize;

    /// World bounds holding connector `index`'s route points and both its items' rectangles
    /// ([`ConnectorRoute::bounds`]); larger bounds are allowed, smaller ones are not. Keep them
    /// with the routes: they are asked for every frame.
    fn bounds(&self, index: usize) -> WorldBounds {
        self.route(index).bounds()
    }

    /// Connector `index`'s route and items.
    fn route(&self, index: usize) -> ConnectorRoute<'_>;

    /// The item connector `index` enters ([`ConnectorRoute::target`]). Keep it with the routes:
    /// it may be asked for every frame.
    fn target(&self, index: usize) -> ItemBounds {
        self.route(index).target
    }

    /// A width and a height at least as large as every connector's target's (each may come from
    /// a different target; larger is allowed, smaller is not), or `None`. When a target that
    /// large would be drawn as a point, so is every target, and a plane decides there are no
    /// arrowheads without asking for any target: far zoomed out, a frame then costs nothing per
    /// connector off the viewport. Keep it with the routes; the default offers none.
    fn target_extent(&self) -> Option<(f64, f64)> {
        None
    }

    /// Connector `index`'s ink.
    fn ink(&self, index: usize) -> ConnectorInk;

    /// The flow connector `index` is drawn in when it differs from the layer's (inside a zone
    /// with a flow of its own); the default, `None`, follows the layer's flow. It may be asked
    /// for every frame, for strokes and for arrowheads.
    fn flow(&self, _index: usize) -> Option<ConnectorFlow> {
        None
    }
}

impl ConnectorSource for [Connector<'_>] {
    fn connector_count(&self) -> usize {
        self.len()
    }

    fn flow(&self, index: usize) -> Option<ConnectorFlow> {
        self[index].flow
    }

    fn route(&self, index: usize) -> ConnectorRoute<'_> {
        let connector = &self[index];
        ConnectorRoute {
            points: connector.points,
            source: connector.source,
            target: connector.target,
        }
    }

    fn target(&self, index: usize) -> ItemBounds {
        self[index].target
    }

    fn ink(&self, index: usize) -> ConnectorInk {
        self[index].ink
    }
}

/// The connectors of a frame a layer draws, with their inks, and the buffers drawing them uses;
/// reuse one frame after frame so drawing allocates nothing once its buffers have grown.
#[derive(Debug, Clone, Default)]
pub struct ConnectorSelection {
    /// Selected connectors in index order, with their inks.
    selected: Vec<(usize, ConnectorInk)>,
    /// `(priority, position in selected)`, sorted: the stroke order.
    order: Vec<(u8, u32)>,
    /// One route's points in raster dots.
    points: Vec<(f64, f64)>,
}

impl ConnectorSelection {
    /// An empty selection.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            selected: Vec::new(),
            order: Vec::new(),
            points: Vec::new(),
        }
    }

    /// Select the connectors of `source` whose bounds touch `near` (every connector when it is
    /// `None`), asking for the ink of each selected one.
    ///
    /// To draw exactly what the whole set draws, `near` must hold every world point that
    /// projects onto the layer's area or within two cells of it (ports snap route ends by less
    /// than a cell, and arrowheads sit within two cells of their targets).
    pub fn select<S: ConnectorSource + ?Sized>(&mut self, source: &S, near: Option<WorldBounds>) {
        self.selected.clear();
        let count = source.connector_count();
        match near {
            None => {
                self.selected.reserve(count);
                self.selected
                    .extend((0..count).map(|index| (index, source.ink(index))));
            }
            Some(near) => {
                for index in 0..count {
                    if source.bounds(index).intersects(&near) {
                        self.selected.push((index, source.ink(index)));
                    }
                }
            }
        }
    }

    /// How many connectors are selected.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.selected.len()
    }

    /// Whether no connector is selected.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.selected.is_empty()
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

    /// [`Self::raster`] reusing `raster`'s storage: blank, covering the layer's area, Braille,
    /// with parametric line clipping.
    #[must_use]
    pub fn reuse_raster(&self, mut raster: SubcellRaster) -> SubcellRaster {
        raster.reset(self.area.width, self.area.height, SubcellMode::Braille);
        raster
            .substitution(BlockSubstitution::None)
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
        let mut selection = ConnectorSelection::new();
        selection.select(connectors, None);
        self.draw_selected_strokes(raster, connectors, &mut selection);
        if self.arrowheads {
            self.draw_selected_arrowheads(raster, connectors, &selection);
        }
    }

    /// Draw the strokes of `connectors`, lowest priority first; when the layer has arrowheads,
    /// route ends snap to their items' ports.
    pub fn draw_strokes(&self, raster: &mut SubcellRaster, connectors: &[Connector<'_>]) {
        let mut selection = ConnectorSelection::new();
        selection.select(connectors, None);
        self.draw_selected_strokes(raster, connectors, &mut selection);
    }

    /// Draw the arrowheads of `connectors`, in input order (a later arrowhead on the same cell
    /// wins). Each clears its cell first; see the [module docs](self#ports-and-arrowheads).
    pub fn draw_arrowheads(&self, raster: &mut SubcellRaster, connectors: &[Connector<'_>]) {
        let mut selection = ConnectorSelection::new();
        selection.select(connectors, None);
        self.draw_selected_arrowheads(raster, connectors, &selection);
    }

    /// [`Self::draw_strokes`] for the connectors of `source` that `selection` selected (with
    /// their inks), lowest priority first, then lowest index, asking for each one's route once.
    pub fn draw_selected_strokes<S: ConnectorSource + ?Sized>(
        &self,
        raster: &mut SubcellRaster,
        source: &S,
        selection: &mut ConnectorSelection,
    ) {
        let (across, down) = dots_per_cell(raster.mode());
        let (ox, oy) = (f64::from(self.area.x), f64::from(self.area.y));
        let (w, h) = (f64::from(self.area.width), f64::from(self.area.height));
        let ConnectorSelection {
            selected,
            order,
            points,
        } = selection;
        order.clear();
        // Selections hold far fewer than 2^32 connectors (each is a world route in memory).
        order.extend(
            (0_u32..)
                .zip(selected.iter())
                .map(|(position, (_, ink))| (ink.priority, position)),
        );
        // Positions follow indexes, so this is (priority, index) order.
        order.sort_unstable();
        for &(_, position) in order.iter() {
            let (index, ink) = selected[position as usize];
            let route = source.route(index);
            if route.points.len() < 2 {
                continue;
            }
            let flow = source.flow(index).unwrap_or(self.flow);
            let horizontal = flow.is_horizontal();
            points.clear();
            points.extend(route.points.iter().map(|&(x, y)| {
                let (sx, sy) = self.projection.to_screen(x, y);
                ((sx - ox) * across, (sy - oy) * down)
            }));
            if self.arrowheads {
                let last = points.len() - 1;
                let source = self.port_dot(route.source, raster.mode(), flow);
                let target = self.port_dot(route.target, raster.mode(), flow);
                if horizontal {
                    points[0].1 = source;
                    points[last].1 = target;
                } else {
                    points[0].0 = source;
                    points[last].0 = target;
                }
            }
            // Cull connectors entirely off the area.
            let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for &(x, y) in points.iter() {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
            if x1 < 0.0 || y1 < 0.0 || x0 > w * across || y0 > h * down {
                continue;
            }
            let mut stroke = raster.stroke(self.ink(ink));
            for (segment, pair) in points.windows(2).enumerate() {
                let ((ax, ay), (bx, by)) = (pair[0], pair[1]);
                if segment % 2 == 0 {
                    // A gap between layers: an S-curve tangent to the flow at both ends.
                    // Against the axis the half-gap is negative, so the controls still lead
                    // along the route.
                    let controls = if horizontal {
                        let dx = (bx - ax) * 0.5;
                        [(ax, ay), (ax + dx, ay), (bx - dx, by), (bx, by)]
                    } else {
                        let dy = (by - ay) * 0.5;
                        [(ax, ay), (ax, ay + dy), (bx, by - dy), (bx, by)]
                    };
                    stroke.cubic(controls);
                } else {
                    // Along a layer: straight.
                    stroke.line((ax, ay), (bx, by));
                }
            }
        }
    }

    /// [`Self::draw_arrowheads`] for the connectors of `source` that `selection` selected (with
    /// their inks), in index order, asking only for their targets ([`ConnectorSource::target`]).
    pub fn draw_selected_arrowheads<S: ConnectorSource + ?Sized>(
        &self,
        raster: &mut SubcellRaster,
        source: &S,
        selection: &ConnectorSelection,
    ) {
        let mode = raster.mode();
        let (across, down) = mode.dots_per_cell();
        let (across, down) = (i64::from(across), i64::from(down));
        for &(index, ink) in &selection.selected {
            let target = source.target(index);
            let flow = source.flow(index).unwrap_or(self.flow);
            let (ax, ay) = (i64::from(self.area.x), i64::from(self.area.y));
            let (column, row, direction) = match flow {
                ConnectorFlow::LeftToRight => {
                    let (sx, _) = self
                        .projection
                        .to_screen(target.x, target.y + target.height / 2.0);
                    (
                        nearest_cell(sx).saturating_sub(1).saturating_sub(ax),
                        self.port_line_in(target, flow).saturating_sub(ay),
                        SubcellDirection::Right,
                    )
                }
                ConnectorFlow::TopToBottom => {
                    let (_, sy) = self
                        .projection
                        .to_screen(target.x + target.width / 2.0, target.y);
                    (
                        self.port_line_in(target, flow).saturating_sub(ax),
                        nearest_cell(sy).saturating_sub(1).saturating_sub(ay),
                        SubcellDirection::Down,
                    )
                }
                // The cell just past the target's right edge.
                ConnectorFlow::RightToLeft => {
                    let (sx, _) = self
                        .projection
                        .to_screen(target.x + target.width, target.y + target.height / 2.0);
                    (
                        nearest_cell(sx).saturating_sub(ax),
                        self.port_line_in(target, flow).saturating_sub(ay),
                        SubcellDirection::Left,
                    )
                }
                // The cell just below the target's bottom edge.
                ConnectorFlow::BottomToTop => {
                    let (_, sy) = self
                        .projection
                        .to_screen(target.x + target.width / 2.0, target.y + target.height);
                    (
                        self.port_line_in(target, flow).saturating_sub(ax),
                        nearest_cell(sy).saturating_sub(ay),
                        SubcellDirection::Up,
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
            let port_row = row * down + (down - 1) / 2;
            let port_column = column * across + (across - 1) / 2;
            let (tip_x, tip_y) = match direction {
                // The cell's last dot column, on the port's dot row.
                SubcellDirection::Right => (column * across + across - 1, port_row),
                // The cell's first dot column, on the port's dot row.
                SubcellDirection::Left => (column * across, port_row),
                // The port's dot column, on the cell's first dot row.
                SubcellDirection::Up => (port_column, row * down),
                // The port's dot column, on the cell's last dot row.
                SubcellDirection::Down => (port_column, row * down + down - 1),
            };
            // The arrowhead's dots, two deep (the shape of `SubcellRaster::arrowhead`), kept
            // inside the cleared cell: a vertical tip sits on dot column 0, so the left dot of
            // its base would otherwise land in the neighbouring cell at the highest priority,
            // adding a dot to whatever is drawn there and taking over its colour.
            let ink = self.ink(ink).priority(u8::MAX);
            let cell_x = column * across..(column + 1) * across;
            let cell_y = row * down..(row + 1) * down;
            for k in 0..2_i64 {
                for side in -k..=k {
                    let (px, py) = match direction {
                        SubcellDirection::Right => (tip_x - k, tip_y + side),
                        SubcellDirection::Left => (tip_x + k, tip_y + side),
                        SubcellDirection::Up => (tip_x + side, tip_y + k),
                        SubcellDirection::Down => (tip_x + side, tip_y - k),
                    };
                    if cell_x.contains(&px) && cell_y.contains(&py) {
                        raster.dot(px, py, ink);
                    }
                }
            }
        }
    }

    /// The screen line `item`'s ports sit on, in the projection's cell frame: the text row
    /// holding its vertical middle flowing horizontally (left to right or right to left), the
    /// text column holding its horizontal middle flowing vertically. Arrowheads (and one-row
    /// item labels that should line up with them) sit on this line.
    #[must_use]
    pub fn port_line(&self, item: ItemBounds) -> i64 {
        self.port_line_in(item, self.flow)
    }

    /// [`Self::port_line`] for a connector drawn in `flow` (see [`ConnectorSource::flow`]).
    #[must_use]
    pub fn port_line_in(&self, item: ItemBounds, flow: ConnectorFlow) -> i64 {
        let screen = if flow.is_horizontal() {
            self.projection
                .to_screen(item.x, item.y + item.height / 2.0)
                .1
        } else {
            self.projection
                .to_screen(item.x + item.width / 2.0, item.y)
                .0
        };
        floor_cell(screen)
    }

    /// Where a route meets `item`, across `flow`, in dots relative to the area: the middle of
    /// dot row `(down - 1) / 2` of its port row (row 1 of a Braille cell) flowing
    /// horizontally, of dot column `(across - 1) / 2` of its port column (column 0)
    /// vertically.
    fn port_dot(&self, item: ItemBounds, mode: SubcellMode, flow: ConnectorFlow) -> f64 {
        let (across, down) = mode.dots_per_cell();
        let (origin, dots) = if flow.is_horizontal() {
            (i64::from(self.area.y), down)
        } else {
            (i64::from(self.area.x), across)
        };
        // Screen lines are viewport-sized.
        #[allow(clippy::cast_precision_loss)]
        let line = self.port_line_in(item, flow).saturating_sub(origin) as f64;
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
