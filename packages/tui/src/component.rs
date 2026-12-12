//! Constraint-driven component layout primitives.
//!
//! Components resolve caller-supplied constraints into an authoritative layout
//! tree. Painting and interaction consume that tree instead of recomputing
//! geometry independently.
//!
//! Application and control state remains caller-owned and is supplied by the
//! concrete component value. The framework retains only derived geometry in
//! [`LayoutCache`]; cache entries are disposable and can always be recreated
//! from caller state, revisions, constraints, and [`LayoutEnvironment`].

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;

use crate::event::{Event, EventOutcome};
use crate::geometry::{Rect, Size};
use crate::paint::PaintCx;
use crate::projection::Projection;

/// Logical padding around component content, independent of terminal size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct LogicalInsets {
    /// Top padding in rows.
    pub top: u64,
    /// Right padding in cells.
    pub right: u64,
    /// Bottom padding in rows.
    pub bottom: u64,
    /// Left padding in cells.
    pub left: u64,
}

impl LogicalInsets {
    /// Create logical edge padding.
    #[must_use]
    pub const fn new(top: u64, right: u64, bottom: u64, left: u64) -> Self {
        Self {
            top,
            right,
            bottom,
            left,
        }
    }

    /// Use the same padding on every edge.
    #[must_use]
    pub const fn all(value: u64) -> Self {
        Self::new(value, value, value, value)
    }

    /// Combined horizontal padding.
    #[must_use]
    pub const fn horizontal(self) -> u64 {
        self.left.saturating_add(self.right)
    }

    /// Combined vertical padding.
    #[must_use]
    pub const fn vertical(self) -> u64 {
        self.top.saturating_add(self.bottom)
    }
}

impl From<crate::geometry::Insets> for LogicalInsets {
    fn from(value: crate::geometry::Insets) -> Self {
        Self::new(
            value.top.into(),
            value.right.into(),
            value.bottom.into(),
            value.left.into(),
        )
    }
}

/// Root-relative rectangle in logical component coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct LogicalRect {
    /// Horizontal origin in logical cells.
    pub x: u64,
    /// Vertical origin in logical rows.
    pub y: u64,
    /// Width in logical cells.
    pub width: u64,
    /// Height in logical rows.
    pub height: u64,
}

impl LogicalRect {
    /// Create a logical rectangle.
    #[must_use]
    pub const fn new(x: u64, y: u64, width: u64, height: u64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Logical component size.
///
/// Both axes remain logical so scrollable content can exceed terminal coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct LogicalSize {
    /// Width in logical cells.
    pub width: u64,
    /// Height in logical terminal rows.
    pub height: u64,
}

impl LogicalSize {
    /// Create a logical size.
    #[must_use]
    pub const fn new(width: u64, height: u64) -> Self {
        Self { width, height }
    }

    /// Create a terminal-sized logical size.
    #[must_use]
    pub const fn terminal(size: Size) -> Self {
        Self::new(size.width as u64, size.height as u64)
    }
}

/// Normalized minimum and maximum dimensions supplied to component layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Constraints {
    min_width: u64,
    max_width: u64,
    min_height: u64,
    max_height: Option<u64>,
}

impl Constraints {
    /// Create normalized constraints. Minimum dimensions are clamped to finite
    /// maxima when a caller supplies an inverted range.
    #[must_use]
    pub const fn new(
        min_width: u64,
        max_width: u64,
        min_height: u64,
        max_height: Option<u64>,
    ) -> Self {
        let min_width = if min_width > max_width {
            max_width
        } else {
            min_width
        };
        let min_height = match max_height {
            Some(maximum) if min_height > maximum => maximum,
            _ => min_height,
        };
        Self {
            min_width,
            max_width,
            min_height,
            max_height,
        }
    }

    /// Require exactly one terminal size.
    #[must_use]
    pub const fn tight(size: Size) -> Self {
        Self::new(
            size.width as u64,
            size.width as u64,
            size.height as u64,
            Some(size.height as u64),
        )
    }

    /// Permit any height at one exact width.
    #[must_use]
    pub const fn for_width(width: u64) -> Self {
        Self::new(width, width, 0, None)
    }

    /// Permit any size up to a terminal size.
    #[must_use]
    pub const fn loose(size: Size) -> Self {
        Self::new(0, size.width as u64, 0, Some(size.height as u64))
    }

    /// Minimum width.
    #[must_use]
    pub const fn min_width(self) -> u64 {
        self.min_width
    }

    /// Maximum width.
    #[must_use]
    pub const fn max_width(self) -> u64 {
        self.max_width
    }

    /// Minimum logical height.
    #[must_use]
    pub const fn min_height(self) -> u64 {
        self.min_height
    }

    /// Maximum logical height, or `None` when height is unbounded.
    #[must_use]
    pub const fn max_height(self) -> Option<u64> {
        self.max_height
    }

    /// Clamp a proposed size to these constraints.
    #[must_use]
    pub fn constrain(self, size: LogicalSize) -> LogicalSize {
        let width = size.width.clamp(self.min_width, self.max_width);
        let height = self.max_height.map_or_else(
            || size.height.max(self.min_height),
            |maximum| size.height.clamp(self.min_height, maximum),
        );
        LogicalSize::new(width, height)
    }

    /// Return constraints for content inside fixed terminal-cell insets.
    #[must_use]
    pub const fn inset(self, horizontal: u64, vertical: u64) -> Self {
        Self::new(
            self.min_width.saturating_sub(horizontal),
            self.max_width.saturating_sub(horizontal),
            self.min_height.saturating_sub(vertical),
            match self.max_height {
                Some(height) => Some(height.saturating_sub(vertical)),
                None => None,
            },
        )
    }
}

/// Stable caller-owned identity for one component layout node.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LayoutId(Cow<'static, str>);

impl LayoutId {
    /// Create a layout identity.
    #[must_use]
    pub fn new(id: impl Into<Cow<'static, str>>) -> Self {
        Self(id.into())
    }

    /// Return the identity text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&'static str> for LayoutId {
    fn from(value: &'static str) -> Self {
        Self::new(value)
    }
}

impl From<String> for LayoutId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// Independent caller-owned revisions for geometry and paint output.
///
/// Revisions made with [`Self::new`] are *declared*: the component promises that its paint
/// output (cells and metadata) is a function of its identity, these revisions, its resolved
/// layout, its size and its inherited style, so the framework's picture cache
/// ([`crate::picture::cache`]) may replay a recording of it while they are unchanged. The
/// [`Default`] revision, which [`Component::revision`] returns unless a component overrides it,
/// is undeclared, and [`Self::combine`] keeps a parent declared only while every child is: a
/// component that never reported revisions, or a container holding one, is always painted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ComponentRevision {
    /// Increment when measurement or child placement can change.
    pub layout: u64,
    /// Increment when paint output can change without changing geometry.
    pub paint: u64,
    /// Made with [`Self::new`] (or combined only from such revisions).
    declared: bool,
}

impl ComponentRevision {
    /// Create declared component revisions.
    #[must_use]
    pub const fn new(layout: u64, paint: u64) -> Self {
        Self {
            layout,
            paint,
            declared: true,
        }
    }

    /// Deterministically combine a parent revision with one ordered child.
    /// Layout and paint channels remain independent; the result is declared only when both are.
    #[must_use]
    pub const fn combine(self, child: Self) -> Self {
        Self {
            layout: combine_revision(self.layout, child.layout),
            paint: combine_revision(self.paint, child.paint),
            declared: self.declared && child.declared,
        }
    }

    /// Whether the component declared these revisions (see the [type documentation](Self)):
    /// only then may a recording of its paint be reused.
    #[must_use]
    pub const fn is_declared(self) -> bool {
        self.declared
    }
}

const fn combine_revision(parent: u64, child: u64) -> u64 {
    parent
        .wrapping_mul(0x9e37_79b1_85eb_ca87)
        .rotate_left(17)
        .wrapping_add(child)
        .wrapping_add(0x517c_c1b7_2722_0a95)
}

/// Placement and resolved layout for one child node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildLayout {
    /// Logical child column relative to its parent.
    pub x: u64,
    /// Logical child row relative to its parent.
    pub y: u64,
    /// Child layout.
    pub node: LayoutNode,
}

impl ChildLayout {
    /// Create a child placement.
    #[must_use]
    pub const fn new(x: u64, y: u64, node: LayoutNode) -> Self {
        Self { x, y, node }
    }
}

/// Measured source geometry for one text row, without paint-time styling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextRowGeometry {
    pub source_line: usize,
    pub source_range: std::ops::Range<usize>,
}

/// Additional component-owned metadata attached to authoritative layout.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayoutMetadata {
    /// Stable semantic labels/roles consumed by accessibility and inspection
    /// layers without reconstructing component geometry.
    pub semantics: Vec<String>,
    pub(crate) text_rows: Option<std::sync::Arc<[TextRowGeometry]>>,
}

impl LayoutMetadata {
    /// Create empty metadata.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            semantics: Vec::new(),
            text_rows: None,
        }
    }

    /// Append one semantic label or role.
    #[must_use]
    pub fn semantic(mut self, value: impl Into<String>) -> Self {
        self.semantics.push(value.into());
        self
    }
}

/// Authoritative resolved geometry for a component and its children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutNode {
    /// Stable node identity.
    pub id: LayoutId,
    /// Resolved logical size.
    pub size: LogicalSize,
    /// Component-owned semantic metadata.
    pub metadata: LayoutMetadata,
    /// Child placements in deterministic paint order.
    pub children: Vec<ChildLayout>,
}

impl LayoutNode {
    /// Create a leaf layout node.
    #[must_use]
    pub const fn leaf(id: LayoutId, size: LogicalSize) -> Self {
        Self {
            id,
            size,
            metadata: LayoutMetadata::new(),
            children: Vec::new(),
        }
    }

    /// Create a layout node with children.
    #[must_use]
    pub const fn with_children(
        id: LayoutId,
        size: LogicalSize,
        children: Vec<ChildLayout>,
    ) -> Self {
        Self {
            id,
            size,
            metadata: LayoutMetadata::new(),
            children,
        }
    }

    /// Attach component-owned metadata to this resolved node.
    #[must_use]
    pub fn with_metadata(mut self, metadata: LayoutMetadata) -> Self {
        self.metadata = metadata;
        self
    }

    /// Find one resolved node by stable layout identity without recalculating
    /// child placement or component measurement.
    #[must_use]
    pub fn find(&self, id: &LayoutId) -> Option<&Self> {
        if &self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|child| child.node.find(id))
    }

    /// Find one resolved node and its root-relative logical rectangle without
    /// recalculating component placement or saturating document coordinates.
    #[must_use]
    pub fn find_logical_rect(&self, id: &LayoutId) -> Option<LogicalRect> {
        self.find_logical_rect_at(id, 0, 0)
    }

    fn find_logical_rect_at(&self, id: &LayoutId, x: u64, y: u64) -> Option<LogicalRect> {
        if &self.id == id {
            return Some(LogicalRect::new(x, y, self.size.width, self.size.height));
        }
        self.children.iter().find_map(|child| {
            child.node.find_logical_rect_at(
                id,
                x.saturating_add(child.x),
                y.saturating_add(child.y),
            )
        })
    }

    /// Find one resolved node and its root-relative terminal rectangle without
    /// recalculating component placement.
    ///
    /// Prefer [`Self::find_logical_rect`] for scroll/document geometry; this
    /// terminal projection saturates logical rows at the `u16` boundary.
    #[must_use]
    pub fn find_rect(&self, id: &LayoutId) -> Option<Rect> {
        self.find_rect_at(id, 0, 0)
    }

    fn find_rect_at(&self, id: &LayoutId, x: u16, y: u64) -> Option<Rect> {
        if &self.id == id {
            return Some(self.terminal_rect(x, u16::try_from(y).unwrap_or(u16::MAX)));
        }
        self.children.iter().find_map(|child| {
            child.node.find_rect_at(
                id,
                x.saturating_add(u16::try_from(child.x).unwrap_or(u16::MAX)),
                y.saturating_add(child.y),
            )
        })
    }

    /// Return a visible terminal rectangle at an assigned origin, saturating
    /// logical height only at the terminal-coordinate boundary.
    #[must_use]
    pub fn terminal_rect(&self, x: u16, y: u16) -> Rect {
        Rect::new(
            x,
            y,
            u16::try_from(self.size.width).unwrap_or(u16::MAX),
            u16::try_from(self.size.height).unwrap_or(u16::MAX),
        )
    }
}

/// Mutable services available while resolving component layout.
#[derive(Debug, Default)]
pub struct LayoutCx {
    measured_nodes: usize,
    clock: Option<crate::clock::PresentationClock>,
}

impl LayoutCx {
    /// Create a layout context without a presentation clock.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            measured_nodes: 0,
            clock: None,
        }
    }

    /// Create a layout context for a frame presented at `clock`.
    ///
    /// Use [`PaintCx::layout_cx`](crate::paint::PaintCx::layout_cx) to resolve
    /// layout inside a render callback with the frame's own clock.
    #[must_use]
    pub const fn with_clock(clock: crate::clock::PresentationClock) -> Self {
        Self {
            measured_nodes: 0,
            clock: Some(clock),
        }
    }

    /// The presentation clock of the frame being laid out, when the caller
    /// supplied one.
    ///
    /// Layout that depends on time must read this instead of a wall clock and
    /// must fold any time-derived value into its layout revision, so retained
    /// layouts are never reused across an animation step they depend on.
    #[must_use]
    pub const fn clock(&self) -> Option<crate::clock::PresentationClock> {
        self.clock
    }

    /// Record one component measurement.
    pub const fn record_measurement(&mut self) {
        self.measured_nodes = self.measured_nodes.saturating_add(1);
    }

    /// Number of component measurements performed through this context.
    #[must_use]
    pub const fn measured_nodes(&self) -> usize {
        self.measured_nodes
    }
}

/// Read-only services available while routing events through authoritative
/// resolved layout.
///
/// A context maps its local cells to terminal cells through one
/// [`Projection`] ([`Self::projection`]). An integer translation, every
/// context's until [`Self::with_projection`] routes through another class, is
/// kept as integers: the fast path. Below such a projection, local points and
/// visible rectangles follow the resampler's sampling, so input reaches the
/// cells a resampled paint drew.
pub struct EventCx<'a> {
    root: &'a LayoutNode,
    translation_x: i32,
    translation_y: i64,
    /// Local cells to terminal cells below a projection that is not an integer
    /// translation; the integer translation is then zero (folded in).
    projection: Option<Projection>,
    logical_x: u64,
    logical_y: u64,
    clip: Option<Rect>,
}

impl<'a> EventCx<'a> {
    /// Create an event context from the exact resolved tree used for painting.
    #[must_use]
    pub const fn new(root: &'a LayoutNode) -> Self {
        Self {
            root,
            translation_x: 0,
            translation_y: 0,
            projection: None,
            logical_x: 0,
            logical_y: 0,
            clip: None,
        }
    }

    /// Create an event context with a terminal-space clip for one presented tree.
    #[must_use]
    pub const fn with_clip(root: &'a LayoutNode, clip: Rect) -> Self {
        Self {
            root,
            translation_x: 0,
            translation_y: 0,
            projection: None,
            logical_x: 0,
            logical_y: 0,
            clip: Some(clip),
        }
    }

    /// Complete authoritative tree for this event pass.
    #[must_use]
    pub const fn root(&self) -> &'a LayoutNode {
        self.root
    }

    /// Look up resolved component metadata/geometry by stable identity.
    #[must_use]
    pub fn find(&self, id: &LayoutId) -> Option<&'a LayoutNode> {
        self.root.find(id)
    }

    /// Look up root-relative logical geometry by stable identity.
    #[must_use]
    pub fn find_logical_rect(&self, id: &LayoutId) -> Option<LogicalRect> {
        self.root.find_logical_rect(id)
    }

    /// Current terminal-space clip, when event routing is viewport-scoped.
    #[must_use]
    pub const fn clip(&self) -> Option<Rect> {
        self.clip
    }

    /// Route a resolved child using its logical bounds projected into terminal space.
    pub fn with_child<R>(&mut self, child: &ChildLayout, f: impl FnOnce(&mut Self) -> R) -> R {
        let dx = i32::try_from(child.x).unwrap_or(i32::MAX);
        let dy = i64::try_from(child.y).unwrap_or(i64::MAX);
        let size = LogicalRect::new(0, 0, child.node.size.width, child.node.size.height);
        let clip = match &self.projection {
            None => translate_logical_rect(
                size,
                self.translation_x.saturating_add(dx),
                self.translation_y.saturating_add(dy),
            ),
            Some(projection) => projected_logical_rect(&projection.child(i64::from(dx), dy), size),
        };
        self.with_transform(child.x, child.y, dx, dy, clip, f)
    }

    /// Route a child placed at whole cells `(dx, dy)` in this context, with a
    /// terminal-space clip (an integer translation; see [`Self::with_projection`]
    /// for any other).
    pub fn with_transform<R>(
        &mut self,
        logical_x: u64,
        logical_y: u64,
        dx: i32,
        dy: i64,
        clip: Rect,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let old_x = self.translation_x;
        let old_y = self.translation_y;
        let old_projection = self.projection;
        let old_logical_x = self.logical_x;
        let old_logical_y = self.logical_y;
        let old_clip = self.clip;
        match &mut self.projection {
            None => {
                self.translation_x = self.translation_x.saturating_add(dx);
                self.translation_y = self.translation_y.saturating_add(dy);
            }
            Some(projection) => *projection = projection.child(i64::from(dx), dy),
        }
        self.logical_x = self.logical_x.saturating_add(logical_x);
        self.logical_y = self.logical_y.saturating_add(logical_y);
        self.clip = Some(old_clip.map_or(clip, |parent| parent.intersection(clip)));
        let result = f(self);
        self.translation_x = old_x;
        self.translation_y = old_y;
        self.projection = old_projection;
        self.logical_x = old_logical_x;
        self.logical_y = old_logical_y;
        self.clip = old_clip;
        result
    }

    /// Route a child whose local cells map to this context's through
    /// `projection`, with a terminal-space clip (typically
    /// [`crate::resample::PictureMapping::visible`] of the draw that painted it,
    /// whose [`crate::resample::PictureMapping::projection`] is `projection`).
    ///
    /// An integer translation routes exactly as [`Self::with_transform`]. Below
    /// any other projection, [`Self::local_point`] is the local cell a terminal
    /// cell's centre samples, and [`Self::visible_rect`] the cells sampling a
    /// rectangle (axis-aligned projections) or covering its projection (others),
    /// as the resampler paints and registers hit regions. Covering rectangles of
    /// neighbouring regions overlap under rotation, skew or perspective, so a
    /// component that finds its target by rectangle there should receive events
    /// localized by [`crate::resample::PictureMapping::forward_mouse`] instead;
    /// `local_point` is exact under every class. A composition outside
    /// [`crate::projection::ProjectionLimits::DEFAULT`] routes with nothing
    /// visible.
    pub fn with_projection<R>(
        &mut self,
        projection: &Projection,
        clip: Rect,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        if let Some([dx, dy]) = projection.translation()
            && let Ok(dx) = i32::try_from(dx)
        {
            return self.with_transform(0, 0, dx, dy, clip, f);
        }
        let (composed, clip) = match &self.projection {
            None => (
                Some(projection.offset_by(i64::from(self.translation_x), self.translation_y)),
                clip,
            ),
            Some(outer) => projection.then(outer).map_or_else(
                |_| (Some(*outer), Rect::new(clip.x, clip.y, 0, 0)),
                |composed| (Some(composed), clip),
            ),
        };
        let old_x = self.translation_x;
        let old_y = self.translation_y;
        let old_projection = self.projection;
        let old_clip = self.clip;
        self.translation_x = 0;
        self.translation_y = 0;
        self.projection = composed;
        self.clip = Some(old_clip.map_or(clip, |parent| parent.intersection(clip)));
        let result = f(self);
        self.translation_x = old_x;
        self.translation_y = old_y;
        self.projection = old_projection;
        self.clip = old_clip;
        result
    }

    /// This context's local cells to terminal cells.
    #[must_use]
    pub fn projection(&self) -> Projection {
        self.projection.unwrap_or_else(|| {
            Projection::offset(i64::from(self.translation_x), self.translation_y)
        })
    }

    /// Route against a separately retained subtree while preserving the current
    /// terminal transform and clip. The subtree becomes the geometry root for
    /// the duration of the callback.
    pub fn with_root<R>(&mut self, root: &LayoutNode, f: impl FnOnce(&mut EventCx<'_>) -> R) -> R {
        let mut nested = EventCx {
            root,
            translation_x: self.translation_x,
            translation_y: self.translation_y,
            projection: self.projection,
            logical_x: 0,
            logical_y: 0,
            clip: self.clip,
        };
        f(&mut nested)
    }

    /// Project local logical geometry through the current projection and clip.
    #[must_use]
    pub fn visible_rect(&self, rect: LogicalRect) -> Rect {
        let rect = self.projection.as_ref().map_or_else(
            || translate_logical_rect(rect, self.translation_x, self.translation_y),
            |projection| projected_logical_rect(projection, rect),
        );
        self.clip.map_or(rect, |clip| clip.intersection(rect))
    }

    /// Map a terminal point to local logical coordinates, including captured
    /// pointer positions outside the current clip. Below a projection that is
    /// not an integer translation this is the local cell the point's cell centre
    /// samples, or `(i64::MIN, i64::MIN)` (outside any rectangle) where it has
    /// none (behind a projective horizon).
    #[must_use]
    pub fn local_point(&self, point: crate::geometry::Point) -> (i64, i64) {
        let Some(projection) = &self.projection else {
            return (
                i64::from(point.x) - i64::from(self.translation_x),
                i64::from(point.y).saturating_sub(self.translation_y),
            );
        };
        let centre = [f64::from(point.x) + 0.5, f64::from(point.y) + 0.5];
        projection
            .unproject(centre)
            .and_then(|local| {
                Some((
                    crate::resample::floor(local[0])?,
                    crate::resample::floor(local[1])?,
                ))
            })
            .unwrap_or((i64::MIN, i64::MIN))
    }

    /// Look up translated, clipped terminal geometry by stable identity.
    #[must_use]
    pub fn find_visible_rect(&self, id: &LayoutId) -> Option<Rect> {
        let logical = self.find_logical_rect(id)?;
        let local = LogicalRect::new(
            logical.x.saturating_sub(self.logical_x),
            logical.y.saturating_sub(self.logical_y),
            logical.width,
            logical.height,
        );
        Some(self.visible_rect(local))
    }

    /// Look up root-relative terminal geometry by stable identity.
    #[must_use]
    pub fn find_rect(&self, id: &LayoutId) -> Option<Rect> {
        self.find_visible_rect(id)
    }
}

/// The terminal cells (unclipped, inside the terminal's coordinates) a local
/// rectangle shows through `projection`: the cells sampling it on an
/// axis-aligned grid, the cells covering its projection otherwise.
fn projected_logical_rect(projection: &Projection, rect: LogicalRect) -> Rect {
    let empty = Rect::new(0, 0, 0, 0);
    let (Ok(x), Ok(y)) = (u16::try_from(rect.x), u16::try_from(rect.y)) else {
        return empty;
    };
    let width = u16::try_from(rect.width.min(u64::from(u16::MAX - x))).unwrap_or(0);
    let height = u16::try_from(rect.height.min(u64::from(u16::MAX - y))).unwrap_or(0);
    let area = Rect::new(x, y, width, height);
    let terminal = Rect::new(0, 0, u16::MAX, u16::MAX);
    let mapping = crate::resample::PictureMapping::new(area, *projection, [0, 0], terminal);
    mapping
        .region_cells(area)
        .and_then(|cells| crate::resample::clip_cells(cells, terminal))
        .unwrap_or(empty)
}

fn translate_logical_rect(rect: LogicalRect, dx: i32, dy: i64) -> Rect {
    let x = i64::try_from(rect.x)
        .unwrap_or(i64::MAX)
        .saturating_add(i64::from(dx));
    let y = i64::try_from(rect.y).unwrap_or(i64::MAX).saturating_add(dy);
    let left = x.clamp(0, i64::from(u16::MAX));
    let top = y.clamp(0, i64::from(u16::MAX));
    let right = x
        .saturating_add(i64::try_from(rect.width).unwrap_or(i64::MAX))
        .clamp(0, i64::from(u16::MAX));
    let bottom = y
        .saturating_add(i64::try_from(rect.height).unwrap_or(i64::MAX))
        .clamp(0, i64::from(u16::MAX));
    Rect::new(
        u16::try_from(left).unwrap_or(0),
        u16::try_from(top).unwrap_or(0),
        u16::try_from(right.saturating_sub(left)).unwrap_or(u16::MAX),
        u16::try_from(bottom.saturating_sub(top)).unwrap_or(u16::MAX),
    )
}

/// A measurable, paintable, and event-participating terminal component.
pub trait Component {
    /// Resolve this component under explicit constraints.
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode;

    /// Paint this component from its authoritative resolved layout.
    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>);

    /// Route one event using the authoritative resolved layout. Caller-owned
    /// component/control state remains outside the framework cache.
    fn event(&self, _event: &Event, _layout: &LayoutNode, _cx: &mut EventCx<'_>) -> EventOutcome {
        EventOutcome::Ignored
    }

    /// Caller-owned revisions used by retained layout and paint systems.
    fn revision(&self) -> ComponentRevision {
        ComponentRevision::default()
    }
}

/// Geometry-affecting inputs supplied by the presentation environment.
///
/// Consumers increment `capability_revision` when a terminal capability that
/// can change measurement changes. Paint-only capability changes do not belong
/// here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LayoutEnvironment {
    /// Revision of terminal capabilities that affect component geometry.
    pub capability_revision: u64,
}

impl LayoutEnvironment {
    /// Create layout environment inputs.
    #[must_use]
    pub const fn new(capability_revision: u64) -> Self {
        Self {
            capability_revision,
        }
    }
}

/// Cache key for one exact component measurement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct LayoutCacheKey {
    id: LayoutId,
    layout_revision: u64,
    constraints: Constraints,
    environment: LayoutEnvironment,
}

/// Structural counters for retained layout behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayoutCacheStats {
    /// Exact cache matches.
    pub hits: usize,
    /// Measurements required because no exact entry existed.
    pub misses: usize,
    /// Entries released by explicit retention.
    pub released: usize,
}

/// Framework-owned retained layouts keyed by identity, layout revision, and constraints.
#[derive(Debug, Default)]
pub struct LayoutCache {
    entries: BTreeMap<LayoutCacheKey, LayoutNode>,
    stats: LayoutCacheStats,
}

impl LayoutCache {
    /// Create an empty retained layout cache.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            stats: LayoutCacheStats {
                hits: 0,
                misses: 0,
                released: 0,
            },
        }
    }

    /// Resolve one component in the default geometry environment, reusing an
    /// exact retained layout when possible.
    pub fn layout(
        &mut self,
        id: LayoutId,
        component: &dyn Component,
        constraints: Constraints,
        cx: &mut LayoutCx,
    ) -> LayoutNode {
        self.layout_with_revision_and_environment(
            id,
            component,
            component.revision().layout,
            constraints,
            LayoutEnvironment::default(),
            cx,
        )
    }

    /// Resolve one component with an explicit caller-owned layout revision in
    /// the default geometry environment.
    pub fn layout_with_revision(
        &mut self,
        id: LayoutId,
        component: &dyn Component,
        layout_revision: u64,
        constraints: Constraints,
        cx: &mut LayoutCx,
    ) -> LayoutNode {
        self.layout_with_revision_and_environment(
            id,
            component,
            layout_revision,
            constraints,
            LayoutEnvironment::default(),
            cx,
        )
    }

    /// Resolve one component with explicit geometry-affecting environment
    /// inputs, reusing an exact retained layout when possible.
    pub fn layout_with_environment(
        &mut self,
        id: LayoutId,
        component: &dyn Component,
        constraints: Constraints,
        environment: LayoutEnvironment,
        cx: &mut LayoutCx,
    ) -> LayoutNode {
        self.layout_with_revision_and_environment(
            id,
            component,
            component.revision().layout,
            constraints,
            environment,
            cx,
        )
    }

    /// Resolve one component with explicit caller-owned revision and
    /// geometry-affecting environment inputs.
    pub fn layout_with_revision_and_environment(
        &mut self,
        id: LayoutId,
        component: &dyn Component,
        layout_revision: u64,
        constraints: Constraints,
        environment: LayoutEnvironment,
        cx: &mut LayoutCx,
    ) -> LayoutNode {
        let key = LayoutCacheKey {
            id,
            layout_revision,
            constraints,
            environment,
        };
        if let Some(node) = self.entries.get(&key) {
            self.stats.hits = self.stats.hits.saturating_add(1);
            return node.clone();
        }
        self.stats.misses = self.stats.misses.saturating_add(1);
        let node = component.layout(constraints, cx);
        self.entries.insert(key, node.clone());
        node
    }

    /// Borrow one exact retained layout from the default environment.
    #[must_use]
    pub fn get(
        &self,
        id: &LayoutId,
        layout_revision: u64,
        constraints: Constraints,
    ) -> Option<&LayoutNode> {
        self.get_with_environment(
            id,
            layout_revision,
            constraints,
            LayoutEnvironment::default(),
        )
    }

    /// Borrow one exact retained layout with explicit geometry-affecting
    /// environment inputs.
    #[must_use]
    pub fn get_with_environment(
        &self,
        id: &LayoutId,
        layout_revision: u64,
        constraints: Constraints,
        environment: LayoutEnvironment,
    ) -> Option<&LayoutNode> {
        self.entries.get(&LayoutCacheKey {
            id: id.clone(),
            layout_revision,
            constraints,
            environment,
        })
    }

    /// Retain only entries whose stable layout identities remain active.
    pub fn retain_ids(&mut self, active: &BTreeSet<LayoutId>) {
        let before = self.entries.len();
        self.entries.retain(|key, _| active.contains(&key.id));
        self.stats.released = self
            .stats
            .released
            .saturating_add(before.saturating_sub(self.entries.len()));
    }

    /// Remove every retained layout.
    pub fn clear(&mut self) {
        self.stats.released = self.stats.released.saturating_add(self.entries.len());
        self.entries.clear();
    }

    /// Number of retained exact measurements.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no layouts are retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Current structural counters.
    #[must_use]
    pub const fn stats(&self) -> LayoutCacheStats {
        self.stats
    }
}

mod element_object_sealed {
    pub trait Sealed {}

    impl Sealed for dyn super::Component + '_ {}
    impl Sealed for dyn super::Component + Send + '_ {}
    impl Sealed for dyn super::Component + Send + Sync + '_ {}
}

/// Trait-object type an [`Element`] erases its component into.
///
/// Implemented for `dyn Component` (the default, which accepts any component),
/// `dyn Component + Send` (which accepts only `Send` components and therefore
/// keeps retained trees `Send`) and `dyn Component + Send + Sync` (which
/// accepts only `Send + Sync` components and therefore keeps retained trees
/// `Send + Sync`, so they can be shared through `Arc`), for any object
/// lifetime. The trait is sealed.
pub trait ElementObject: Component + element_object_sealed::Sealed {
    /// Borrow the erased component through the unrestricted protocol object.
    fn as_dyn_component(&self) -> &dyn Component;
}

impl ElementObject for dyn Component + '_ {
    fn as_dyn_component(&self) -> &dyn Component {
        self
    }
}

impl ElementObject for dyn Component + Send + '_ {
    fn as_dyn_component(&self) -> &dyn Component {
        self
    }
}

impl ElementObject for dyn Component + Send + Sync + '_ {
    fn as_dyn_component(&self) -> &dyn Component {
        self
    }
}

/// Values that can be erased into the element trait object `C`.
///
/// Every [`Component`] erases into `dyn Component`; every `Send` component
/// additionally erases into `dyn Component + Send`, and every `Send + Sync`
/// component into `dyn Component + Send + Sync`. Generic containers accept
/// `impl IntoElementObject<C>` children, so the container's child element type
/// decides which components are admissible.
pub trait IntoElementObject<C: ?Sized + ElementObject> {
    /// Box `self` as the erased trait object.
    fn into_element_object(self) -> Box<C>;
}

impl<'o, T: Component + 'o> IntoElementObject<dyn Component + 'o> for T {
    fn into_element_object(self) -> Box<dyn Component + 'o> {
        Box::new(self)
    }
}

impl<'o, T: Component + Send + 'o> IntoElementObject<dyn Component + Send + 'o> for T {
    fn into_element_object(self) -> Box<dyn Component + Send + 'o> {
        Box::new(self)
    }
}

impl<'o, T: Component + Send + Sync + 'o> IntoElementObject<dyn Component + Send + Sync + 'o>
    for T
{
    fn into_element_object(self) -> Box<dyn Component + Send + Sync + 'o> {
        Box::new(self)
    }
}

/// Borrow-friendly type erasure for heterogeneous component trees.
///
/// The second parameter selects the erased trait object. The default,
/// `dyn Component + 'a`, accepts any component (including per-frame
/// components borrowing `Cell`/`RefCell` state) and is therefore not `Send`.
/// [`SendElement`] erases into `dyn Component + Send + 'a`, so an element, and
/// any composition container whose children are `SendElement`s, is `Send`
/// whenever its other fields are. [`SyncElement`] erases into
/// `dyn Component + Send + Sync + 'a` and keeps trees `Send + Sync` in the same
/// way. A [`SyncElement`] converts into a [`SendElement`] or an [`Element`],
/// and a [`SendElement`] into an [`Element`], with [`From`].
pub struct Element<'a, C: ?Sized = dyn Component + 'a> {
    component: Box<C>,
    lifetime: PhantomData<&'a ()>,
}

/// An [`Element`] that only admits `Send` components and is itself `Send`.
pub type SendElement<'a> = Element<'a, dyn Component + Send + 'a>;

/// An [`Element`] that only admits `Send + Sync` components and is itself
/// `Send + Sync`.
pub type SyncElement<'a> = Element<'a, dyn Component + Send + Sync + 'a>;

impl<'a> Element<'a> {
    /// Erase a concrete component.
    #[must_use]
    pub fn new(component: impl Component + 'a) -> Self {
        Self::erase(component)
    }
}

impl<C: ?Sized + ElementObject> Element<'_, C> {
    /// Erase a component into this element's trait object type.
    ///
    /// Use this to build non-default elements, for example
    /// `SendElement::erase(TextBlock::new("row"))`.
    #[must_use]
    pub fn erase(component: impl IntoElementObject<C>) -> Self {
        Self::from_box(component.into_element_object())
    }

    /// Wrap an already boxed trait object.
    #[must_use]
    pub const fn from_box(component: Box<C>) -> Self {
        Self {
            component,
            lifetime: PhantomData,
        }
    }

    /// Unwrap the boxed trait object.
    #[must_use]
    pub fn into_box(self) -> Box<C> {
        self.component
    }

    /// Borrow the erased component protocol.
    #[must_use]
    pub fn as_component(&self) -> &dyn Component {
        self.component.as_dyn_component()
    }

    /// Resolve this component under explicit constraints.
    pub fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.component.layout(constraints, cx)
    }

    /// Paint this component from a resolved layout.
    pub fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.component.paint(layout, cx);
    }

    /// Route one event through this erased component.
    pub fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.component.event(event, layout, cx)
    }

    /// Return caller-owned revisions.
    #[must_use]
    pub fn revision(&self) -> ComponentRevision {
        self.component.revision()
    }
}

impl<'a> From<SendElement<'a>> for Element<'a> {
    fn from(element: SendElement<'a>) -> Self {
        let component: Box<dyn Component + 'a> = element.component;
        Self::from_box(component)
    }
}

impl<'a> From<SyncElement<'a>> for SendElement<'a> {
    fn from(element: SyncElement<'a>) -> Self {
        let component: Box<dyn Component + Send + 'a> = element.component;
        Self::from_box(component)
    }
}

impl<'a> From<SyncElement<'a>> for Element<'a> {
    fn from(element: SyncElement<'a>) -> Self {
        let component: Box<dyn Component + 'a> = element.component;
        Self::from_box(component)
    }
}

impl<C: ?Sized + ElementObject> Component for Element<'_, C> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        Element::layout(self, constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        Element::paint(self, layout, cx);
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        Element::event(self, event, layout, cx)
    }

    fn revision(&self) -> ComponentRevision {
        Element::revision(self)
    }
}

/// Fold ordered child revisions into a parent revision so descendant changes
/// invalidate retained parent layout/paint state.
#[must_use]
pub fn combine_child_revisions(
    parent: ComponentRevision,
    children: impl IntoIterator<Item = ComponentRevision>,
) -> ComponentRevision {
    children
        .into_iter()
        .fold(parent, ComponentRevision::combine)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{
        Component, ComponentRevision, Constraints, Element, EventCx, EventOutcome, LayoutCache,
        LayoutCx, LayoutEnvironment, LayoutId, LayoutNode, LogicalSize,
    };
    use crate::event::Event;
    use crate::geometry::{Rect, Size};
    use crate::paint::PaintCx;

    #[test]
    fn event_protocol_consumes_authoritative_layout_without_remeasurement() {
        struct InteractiveLeaf;

        impl Component for InteractiveLeaf {
            fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
                cx.record_measurement();
                LayoutNode::leaf(
                    LayoutId::new("interactive"),
                    constraints.constrain(LogicalSize::new(1, 1)),
                )
                .with_metadata(super::LayoutMetadata::new().semantic("button"))
            }

            fn paint(&self, _layout: &LayoutNode, _cx: &mut PaintCx<'_, '_>) {}

            fn event(
                &self,
                event: &Event,
                layout: &LayoutNode,
                cx: &mut EventCx<'_>,
            ) -> EventOutcome {
                if matches!(event, Event::User(value) if value == "activate")
                    && cx.find_visible_rect(&layout.id) == Some(Rect::new(4, 3, 1, 1))
                {
                    EventOutcome::Handled
                } else {
                    EventOutcome::Ignored
                }
            }
        }

        let component = InteractiveLeaf;
        let mut layout_cx = LayoutCx::new();
        let layout = component.layout(Constraints::for_width(1), &mut layout_cx);
        let measured = layout_cx.measured_nodes();
        let mut event_cx = EventCx::with_clip(&layout, Rect::new(0, 0, 10, 10));
        let outcome = event_cx.with_transform(0, 0, 4, 3, Rect::new(0, 0, 10, 10), |cx| {
            component.event(&Event::User("activate".to_owned()), &layout, cx)
        });

        assert_eq!(outcome, EventOutcome::Handled);
        assert!(outcome.is_handled());
        assert_eq!(layout_cx.measured_nodes(), measured);
    }

    #[test]
    fn event_context_clips_translated_logical_geometry() {
        let child = LayoutNode::leaf(LayoutId::new("child"), LogicalSize::new(4, 3));
        let root = LayoutNode::with_children(
            LayoutId::new("root"),
            LogicalSize::new(8, 6),
            vec![super::ChildLayout::new(2, 4, child)],
        );
        let mut cx = EventCx::with_clip(&root, Rect::new(0, 0, 8, 2));
        let visible = cx.with_transform(2, 4, 2, 1, Rect::new(0, 0, 8, 2), |cx| {
            cx.find_visible_rect(&LayoutId::new("child"))
        });

        assert_eq!(visible, Some(Rect::new(2, 1, 4, 1)));
        assert_eq!(
            cx.find_rect(&LayoutId::new("child")),
            Some(Rect::new(2, 4, 4, 0))
        );
    }

    #[test]
    fn authoritative_tree_carries_metadata_and_supports_identity_lookup() {
        let child = LayoutNode::leaf(LayoutId::new("child"), LogicalSize::new(2, 1))
            .with_metadata(super::LayoutMetadata::new().semantic("button"));
        let root = LayoutNode::with_children(
            LayoutId::new("root"),
            LogicalSize::new(2, 1),
            vec![super::ChildLayout::new(0, 0, child)],
        );

        let found = root.find(&LayoutId::new("child")).unwrap();
        assert_eq!(found.metadata.semantics, ["button"]);
        assert_eq!(
            root.find_rect(&LayoutId::new("child")),
            Some(crate::geometry::Rect::new(0, 0, 2, 1))
        );
        assert!(root.find(&LayoutId::new("missing")).is_none());
    }

    #[test]
    fn individual_child_preserves_large_horizontal_offset() {
        let root = LayoutNode::with_children(
            LayoutId::new("root"),
            LogicalSize::new(2, 1),
            vec![super::ChildLayout::new(
                80_000,
                0,
                LayoutNode::leaf(LayoutId::new("target"), LogicalSize::new(2, 1)),
            )],
        );
        let rect = root.find_logical_rect(&LayoutId::new("target")).unwrap();
        assert_eq!(rect.x, 80_000);
        assert_eq!(
            super::translate_logical_rect(rect, -80_000, 0),
            crate::geometry::Rect::new(0, 0, 2, 1)
        );
    }

    #[test]
    fn wide_logical_rectangle_is_clipped_after_translation() {
        let rect = super::LogicalRect::new(0, 0, 80_002, 1);
        assert_eq!(
            super::translate_logical_rect(rect, -80_000, 0),
            crate::geometry::Rect::new(0, 0, 2, 1)
        );
        assert_eq!(super::translate_logical_rect(rect, -80_003, 0).width, 0);
    }

    #[test]
    fn logical_lookup_preserves_nested_horizontal_positions() {
        let target = LayoutNode::leaf(LayoutId::new("target"), LogicalSize::new(2, 1));
        let parent = LayoutNode::with_children(
            LayoutId::new("parent"),
            LogicalSize::new(2, 1),
            vec![super::ChildLayout::new(40_000, 0, target)],
        );
        let root = LayoutNode::with_children(
            LayoutId::new("root"),
            LogicalSize::new(2, 1),
            vec![super::ChildLayout::new(40_000, 0, parent)],
        );
        let rect = root.find_logical_rect(&LayoutId::new("target")).unwrap();
        assert_eq!(rect.x, 80_000);
        assert_eq!(
            super::translate_logical_rect(rect, -79_999, 0),
            crate::geometry::Rect::new(1, 0, 2, 1)
        );
    }

    #[test]
    fn logical_lookup_preserves_document_coordinates_above_terminal_limits() {
        let child = LayoutNode::leaf(LayoutId::new("child"), LogicalSize::new(2, 70_000));
        let root = LayoutNode::with_children(
            LayoutId::new("root"),
            LogicalSize::new(2, 80_000),
            vec![super::ChildLayout::new(0, 70_000, child)],
        );

        assert_eq!(
            root.find_logical_rect(&LayoutId::new("child")),
            Some(super::LogicalRect::new(0, 70_000, 2, 70_000))
        );
        assert_eq!(
            root.find_rect(&LayoutId::new("child")),
            Some(crate::geometry::Rect::new(0, u16::MAX, 2, u16::MAX))
        );
        assert_eq!(
            EventCx::new(&root).find_logical_rect(&LayoutId::new("child")),
            Some(super::LogicalRect::new(0, 70_000, 2, 70_000))
        );
    }

    #[test]
    fn keyed_child_identity_survives_reorder_in_authoritative_tree() {
        let first = crate::composition::Column::new()
            .child(crate::composition::TextBlock::new("a").id("a"))
            .child(crate::composition::TextBlock::new("b").id("b"));
        let reordered = crate::composition::Column::new()
            .child(crate::composition::TextBlock::new("b").id("b"))
            .child(crate::composition::TextBlock::new("a").id("a"));
        let constraints = Constraints::for_width(4);
        let first = first.layout(constraints, &mut LayoutCx::new());
        let reordered = reordered.layout(constraints, &mut LayoutCx::new());

        assert_eq!(first.children[0].node.id.as_str(), "a");
        assert_eq!(first.children[1].node.id.as_str(), "b");
        assert_eq!(reordered.children[0].node.id.as_str(), "b");
        assert_eq!(reordered.children[1].node.id.as_str(), "a");
    }

    #[test]
    fn deep_nested_layout_is_deterministic_and_zero_size_safe() {
        let mut component = Element::new(TestComponent {
            revision: ComponentRevision::default(),
        });
        for depth in 0..512 {
            component = Element::new(OneChild {
                id: LayoutId::new(format!("node-{depth}")),
                child: component,
            });
        }
        let constraints = Constraints::new(0, 0, 0, Some(0));
        let first = component.layout(constraints, &mut LayoutCx::new());
        let second = component.layout(constraints, &mut LayoutCx::new());

        assert_eq!(first, second);
        assert_eq!(first.size, LogicalSize::default());
        let mut depth = 0;
        let mut node = &first;
        while let Some(child) = node.children.first() {
            depth += 1;
            node = &child.node;
        }
        assert_eq!(depth, 512);
    }

    struct OneChild<'a> {
        id: LayoutId,
        child: Element<'a>,
    }

    impl Component for OneChild<'_> {
        fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
            cx.record_measurement();
            let child = self.child.layout(constraints, cx);
            LayoutNode::with_children(
                self.id.clone(),
                constraints.constrain(child.size),
                vec![super::ChildLayout::new(0, 0, child)],
            )
        }

        fn paint(&self, _layout: &LayoutNode, _cx: &mut PaintCx<'_, '_>) {}

        fn revision(&self) -> ComponentRevision {
            self.child.revision()
        }
    }

    #[test]
    fn constraints_normalize_inverted_ranges_and_clamp_sizes() {
        let constraints = Constraints::new(10, 4, 8, Some(3));

        assert_eq!(constraints.min_width(), 4);
        assert_eq!(constraints.min_height(), 3);
        assert_eq!(
            constraints.constrain(LogicalSize::new(20, 20)),
            LogicalSize::new(4, 3)
        );
    }

    #[test]
    fn unbounded_height_remains_logical() {
        let constraints = Constraints::for_width(80);

        assert_eq!(
            constraints.constrain(LogicalSize::new(80, 100_000)),
            LogicalSize::new(80, 100_000)
        );
    }

    #[test]
    fn tight_constraints_require_terminal_size() {
        let constraints = Constraints::tight(Size::new(12, 4));

        assert_eq!(
            constraints.constrain(LogicalSize::new(1, 1)),
            LogicalSize::new(12, 4)
        );
    }

    struct TestComponent {
        revision: ComponentRevision,
    }

    impl Component for TestComponent {
        fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
            cx.record_measurement();
            LayoutNode::leaf(
                LayoutId::new("resolved"),
                constraints.constrain(LogicalSize::new(4, 2)),
            )
        }

        fn paint(&self, _layout: &LayoutNode, _cx: &mut PaintCx<'_, '_>) {}

        fn revision(&self) -> ComponentRevision {
            self.revision
        }
    }

    #[test]
    fn retained_layout_reuses_exact_geometry_and_ignores_paint_revision() {
        let mut cache = LayoutCache::new();
        let mut cx = LayoutCx::new();
        let constraints = Constraints::for_width(8);
        let id = LayoutId::new("item");
        cache.layout(
            id.clone(),
            &TestComponent {
                revision: ComponentRevision::new(1, 1),
            },
            constraints,
            &mut cx,
        );
        cache.layout(
            id,
            &TestComponent {
                revision: ComponentRevision::new(1, 2),
            },
            constraints,
            &mut cx,
        );

        assert_eq!(cx.measured_nodes(), 1);
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 1);
    }

    #[test]
    fn explicit_caller_revision_invalidates_entries() {
        let mut cache = LayoutCache::new();
        let mut cx = LayoutCx::new();
        let constraints = Constraints::for_width(8);
        let component = TestComponent {
            revision: ComponentRevision::default(),
        };
        for revision in [1, 1, 2] {
            cache.layout_with_revision(
                LayoutId::new("item"),
                &component,
                revision,
                constraints,
                &mut cx,
            );
        }

        assert_eq!(cx.measured_nodes(), 2);
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 2);
    }

    #[test]
    fn geometry_capability_revision_invalidates_entries() {
        let mut cache = LayoutCache::new();
        let mut cx = LayoutCx::new();
        let constraints = Constraints::for_width(8);
        let component = TestComponent {
            revision: ComponentRevision::new(1, 0),
        };
        for capability_revision in [1, 1, 2] {
            cache.layout_with_environment(
                LayoutId::new("item"),
                &component,
                constraints,
                LayoutEnvironment::new(capability_revision),
                &mut cx,
            );
        }

        assert_eq!(cx.measured_nodes(), 2);
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 2);
    }

    #[test]
    fn layout_revision_width_and_removed_identity_invalidate_entries() {
        let mut cache = LayoutCache::new();
        let mut cx = LayoutCx::new();
        for (revision, width) in [(1, 8), (2, 8), (2, 10)] {
            cache.layout(
                LayoutId::new("item"),
                &TestComponent {
                    revision: ComponentRevision::new(revision, 0),
                },
                Constraints::for_width(width),
                &mut cx,
            );
        }
        assert_eq!(cx.measured_nodes(), 3);
        cache.retain_ids(&BTreeSet::new());
        assert!(cache.is_empty());
        assert_eq!(cache.stats().released, 3);
    }

    #[test]
    fn terminal_rect_saturates_only_at_render_boundary() {
        let node = LayoutNode::leaf(LayoutId::new("large"), LogicalSize::new(5, 100_000));

        assert_eq!(node.terminal_rect(2, 3).height, u16::MAX);
        assert_eq!(node.size.height, 100_000);
    }
}
