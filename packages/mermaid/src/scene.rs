//! The backend-neutral laid-out diagram: shapes, edges, labels and primitives in float
//! coordinates. Both the SVG and the cell renderer consume it.

use crate::config::CurveStyle;
use crate::style::Style;
use crate::text::Label;

pub use crate::model::{LineKind, Marker, NodeShape, Role, TaskState};

/// A point.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    /// X (right).
    pub x: f64,
    /// Y (down).
    pub y: f64,
}

impl Point {
    /// Create a point.
    #[must_use]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// An axis-aligned rectangle (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    /// Left.
    pub x: f64,
    /// Top.
    pub y: f64,
    /// Width.
    pub width: f64,
    /// Height.
    pub height: f64,
}

impl Rect {
    /// Create a rectangle.
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Create a rectangle from its centre and size.
    #[must_use]
    pub fn centered(center: Point, width: f64, height: f64) -> Self {
        Self::new(
            center.x - width / 2.0,
            center.y - height / 2.0,
            width,
            height,
        )
    }

    /// Centre.
    #[must_use]
    pub fn center(&self) -> Point {
        Point::new(self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// Right edge.
    #[must_use]
    pub fn right(&self) -> f64 {
        self.x + self.width
    }

    /// Bottom edge.
    #[must_use]
    pub fn bottom(&self) -> f64 {
        self.y + self.height
    }

    /// Whether the two rectangles overlap with positive area.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.x < other.right() - 1e-6
            && other.x < self.right() - 1e-6
            && self.y < other.bottom() - 1e-6
            && other.y < self.bottom() - 1e-6
    }

    /// Smallest rectangle containing both.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self::new(
            x,
            y,
            self.right().max(other.right()) - x,
            self.bottom().max(other.bottom()) - y,
        )
    }
}

/// Units a scene is laid out in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Units {
    /// CSS pixels.
    #[default]
    Pixels,
    /// Terminal cells: x in columns, y in rows.
    Cells,
}

/// A label placed at a centre point.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlacedLabel {
    /// Centre of the label box.
    pub center: Point,
    /// Size of the label box.
    pub width: f64,
    /// Height of the label box.
    pub height: f64,
    /// The text.
    pub label: Label,
}

impl PlacedLabel {
    /// The label's bounding box.
    #[must_use]
    pub fn rect(&self) -> Rect {
        Rect::centered(self.center, self.width, self.height)
    }
}

/// A node.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NodeItem {
    /// Diagram id.
    pub id: String,
    /// Outline.
    pub shape: NodeShape,
    /// Bounding box.
    pub rect: Rect,
    /// Text, centred.
    pub label: Label,
    /// Theme role.
    pub role: Role,
    /// Style overrides.
    pub style: Style,
    /// CSS classes (`classDef` names).
    pub classes: Vec<String>,
    /// Hyperlink target from `click` (validated: http(s), mailto, relative, or fragment).
    pub link: Option<String>,
    /// Tooltip from `click`.
    pub tooltip: Option<String>,
}

/// An edge.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EdgeItem {
    /// Diagram id (`L-A-B-0` style, or the user's `e1@` id).
    pub id: String,
    /// Route from start to end, at least two points.
    pub points: Vec<Point>,
    /// Interpolation.
    pub curve: CurveStyle,
    /// Line style.
    pub line: LineKind,
    /// Decoration at the first point.
    pub start: Marker,
    /// Decoration at the last point.
    pub end: Marker,
    /// Main label.
    pub label: Option<PlacedLabel>,
    /// Label near the start (class / ER cardinality).
    pub start_label: Option<PlacedLabel>,
    /// Label near the end.
    pub end_label: Option<PlacedLabel>,
    /// Theme role.
    pub role: Role,
    /// Style overrides (`linkStyle`).
    pub style: Style,
    /// Routing hint: the edge leaves and enters its nodes through their top / bottom sides
    /// (vertical rank flow) rather than left / right. Orthogonal renderers bend accordingly.
    pub vertical: bool,
}

/// A cluster (subgraph, composite state, frame).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClusterItem {
    /// Diagram id.
    pub id: String,
    /// Bounding box.
    pub rect: Rect,
    /// Title, drawn at the top centre.
    pub label: Label,
    /// Height reserved for the title.
    pub title_height: f64,
    /// Theme role.
    pub role: Role,
    /// Style overrides.
    pub style: Style,
}

/// Horizontal text anchoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Anchor {
    /// The point is the left edge.
    Start,
    /// The point is the centre.
    #[default]
    Middle,
    /// The point is the right edge.
    End,
}

/// Free text.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TextItem {
    /// Anchor point; the text block is vertically centred on `pos.y`.
    pub pos: Point,
    /// Horizontal anchoring.
    pub anchor: Anchor,
    /// The text.
    pub label: Label,
    /// Theme role.
    pub role: Role,
    /// Style overrides.
    pub style: Style,
    /// Font scale relative to the theme font (1.0 = normal).
    pub scale: f64,
    /// Bold.
    pub bold: bool,
    /// Clockwise rotation about `pos`, in degrees (`-90.0` reads bottom to top). Cell
    /// renderers ignore it; layouts stack words instead when targeting cells.
    pub rotate: f64,
}

/// A plain rectangle (activations, gantt bars, frames, backgrounds).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RectItem {
    /// Bounds.
    pub rect: Rect,
    /// Corner radius.
    pub radius: f64,
    /// Theme role.
    pub role: Role,
    /// Style overrides.
    pub style: Style,
    /// Draw only the outline (no fill).
    pub outline_only: bool,
    /// Outline style.
    pub line: LineKind,
}

/// A straight line.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LineItem {
    /// Start.
    pub from: Point,
    /// End.
    pub to: Point,
    /// Line style.
    pub line: LineKind,
    /// Theme role.
    pub role: Role,
    /// Style overrides.
    pub style: Style,
}

/// A polyline (chart series).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PolylineItem {
    /// Points.
    pub points: Vec<Point>,
    /// Theme role.
    pub role: Role,
    /// Line style.
    pub line: LineKind,
}

/// A filled polygon.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PolygonItem {
    /// Vertices.
    pub points: Vec<Point>,
    /// Theme role.
    pub role: Role,
    /// Style overrides.
    pub style: Style,
}

/// A circle.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CircleItem {
    /// Centre.
    pub center: Point,
    /// Radius.
    pub radius: f64,
    /// Theme role.
    pub role: Role,
    /// Style overrides.
    pub style: Style,
    /// Text inside (gitGraph commit ids are drawn as separate text).
    pub label: Option<Label>,
}

/// A pie wedge.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WedgeItem {
    /// Centre.
    pub center: Point,
    /// Radius.
    pub radius: f64,
    /// Start angle in radians, clockwise from 12 o'clock.
    pub start: f64,
    /// End angle in radians.
    pub end: f64,
    /// Theme role.
    pub role: Role,
}

/// One drawable.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// A cluster (drawn first).
    Cluster(ClusterItem),
    /// A node.
    Node(NodeItem),
    /// An edge.
    Edge(EdgeItem),
    /// Text.
    Text(TextItem),
    /// A rectangle.
    Rect(RectItem),
    /// A line.
    Line(LineItem),
    /// A polyline.
    Polyline(PolylineItem),
    /// A polygon.
    Polygon(PolygonItem),
    /// A circle.
    Circle(CircleItem),
    /// A pie wedge.
    Wedge(WedgeItem),
}

/// A laid-out diagram.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Scene {
    /// Total width.
    pub width: f64,
    /// Total height.
    pub height: f64,
    /// Coordinate units.
    pub units: Units,
    /// Items in paint order.
    pub items: Vec<Item>,
    /// Accessible title.
    pub title: Option<String>,
    /// Accessible description.
    pub description: Option<String>,
}

impl Scene {
    /// Iterate the nodes.
    pub fn nodes(&self) -> impl Iterator<Item = &NodeItem> {
        self.items.iter().filter_map(|item| match item {
            Item::Node(node) => Some(node),
            _ => None,
        })
    }

    /// Iterate the edges.
    pub fn edges(&self) -> impl Iterator<Item = &EdgeItem> {
        self.items.iter().filter_map(|item| match item {
            Item::Edge(edge) => Some(edge),
            _ => None,
        })
    }

    /// Iterate the clusters.
    pub fn clusters(&self) -> impl Iterator<Item = &ClusterItem> {
        self.items.iter().filter_map(|item| match item {
            Item::Cluster(cluster) => Some(cluster),
            _ => None,
        })
    }

    /// Translate every item by `(dx, dy)`.
    pub fn translate(&mut self, dx: f64, dy: f64) {
        let shift = |p: &mut Point| {
            p.x += dx;
            p.y += dy;
        };
        let shift_rect = |r: &mut Rect| {
            r.x += dx;
            r.y += dy;
        };
        for item in &mut self.items {
            match item {
                Item::Cluster(c) => shift_rect(&mut c.rect),
                Item::Node(n) => shift_rect(&mut n.rect),
                Item::Edge(e) => {
                    e.points.iter_mut().for_each(shift);
                    for label in [&mut e.label, &mut e.start_label, &mut e.end_label]
                        .into_iter()
                        .flatten()
                    {
                        shift(&mut label.center);
                    }
                }
                Item::Text(t) => shift(&mut t.pos),
                Item::Rect(r) => shift_rect(&mut r.rect),
                Item::Line(l) => {
                    shift(&mut l.from);
                    shift(&mut l.to);
                }
                Item::Polyline(p) => p.points.iter_mut().for_each(shift),
                Item::Polygon(p) => p.points.iter_mut().for_each(shift),
                Item::Circle(c) => shift(&mut c.center),
                Item::Wedge(w) => shift(&mut w.center),
            }
        }
    }

    /// Bounding box of all items.
    #[must_use]
    pub fn bounds(&self) -> Option<Rect> {
        let mut bounds: Option<Rect> = None;
        let mut add = |r: Rect| {
            bounds = Some(bounds.map_or(r, |b| b.union(&r)));
        };
        for item in &self.items {
            match item {
                Item::Cluster(c) => add(c.rect),
                Item::Node(n) => add(n.rect),
                Item::Edge(e) => {
                    for p in &e.points {
                        add(Rect::new(p.x, p.y, 0.0, 0.0));
                    }
                    for label in [&e.label, &e.start_label, &e.end_label]
                        .into_iter()
                        .flatten()
                    {
                        add(label.rect());
                    }
                }
                Item::Text(t) => add(Rect::new(t.pos.x, t.pos.y, 0.0, 0.0)),
                Item::Rect(r) => add(r.rect),
                Item::Line(l) => {
                    add(Rect::new(l.from.x, l.from.y, 0.0, 0.0));
                    add(Rect::new(l.to.x, l.to.y, 0.0, 0.0));
                }
                Item::Polyline(p) => {
                    for point in &p.points {
                        add(Rect::new(point.x, point.y, 0.0, 0.0));
                    }
                }
                Item::Polygon(p) => {
                    for point in &p.points {
                        add(Rect::new(point.x, point.y, 0.0, 0.0));
                    }
                }
                Item::Circle(c) => add(Rect::centered(c.center, c.radius * 2.0, c.radius * 2.0)),
                Item::Wedge(w) => add(Rect::centered(w.center, w.radius * 2.0, w.radius * 2.0)),
            }
        }
        bounds
    }
}
