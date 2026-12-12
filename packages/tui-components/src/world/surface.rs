//! Surfaces: components placed in the world.

use bmux_tui::component::{Component, ComponentRevision, Element};
use bmux_tui::geometry::Size;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::Style;

use super::space::{Vec3, direction};
use super::view::SurfaceView;

/// A surface's stable, caller-owned identity (as the plane's `ItemId`): it keys the surface's
/// picture, its focus and its pointer capture.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct SurfaceId(pub u64);

/// Where a surface sits in the world.
///
/// Its centre, its unit right and up directions (the surface faces along `right × up`) and the
/// world width of one of its columns. A row is
/// `column · cell_aspect` tall (see [`super::World::cell_aspect`]), so a surface is never
/// distorted.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Placement {
    /// The surface's centre.
    pub center: Vec3,
    /// The direction of its columns (unit).
    pub right: Vec3,
    /// The direction from its bottom row to its top row (unit, perpendicular to `right`).
    pub up: Vec3,
    /// The world width of one column.
    pub column: f64,
}

impl Placement {
    /// A surface at `center` facing `+z` (toward the default camera), columns `column` wide.
    #[must_use]
    pub const fn facing_viewer(center: Vec3, column: f64) -> Self {
        Self {
            center,
            right: Vec3::X,
            up: Vec3::Y,
            column,
        }
    }

    /// A surface at `center` turned by `yaw` (about `y`, from facing `+z` toward `+x`), then
    /// `pitch` (tilting its face up) and `roll` (about its normal, counter-clockwise as seen
    /// from the front), all in radians, columns `column` wide.
    #[must_use]
    pub fn turned(center: Vec3, yaw: f64, pitch: f64, roll: f64, column: f64) -> Self {
        let normal = direction(yaw, pitch);
        let right = Vec3::new(libm::cos(yaw), 0.0, -libm::sin(yaw));
        let up = normal.cross(right);
        let (sin, cos) = (libm::sin(roll), libm::cos(roll));
        Self {
            center,
            right: right.scale(cos).add_scaled(up, sin),
            up: up.scale(cos).add_scaled(right, -sin),
            column,
        }
    }

    /// A surface at `center` with columns along `right` and rows up along `up` (made unit and
    /// perpendicular to `right`), or `None` when they are parallel or not finite.
    #[must_use]
    pub fn new(center: Vec3, right: Vec3, up: Vec3, column: f64) -> Option<Self> {
        let right = right.normalized()?;
        let up = up.add_scaled(right, -up.dot(right)).normalized()?;
        Some(Self {
            center,
            right,
            up,
            column,
        })
    }

    /// The direction the surface faces: `right × up`.
    #[must_use]
    pub const fn normal(&self) -> Vec3 {
        self.right.cross(self.up)
    }

    /// The world vectors of one local column and one local row (down the surface) of a surface
    /// whose cells are `cell_aspect` times as tall as wide.
    #[must_use]
    pub const fn steps(&self, cell_aspect: f64) -> (Vec3, Vec3) {
        (
            self.right.scale(self.column),
            self.up.scale(-(self.column * cell_aspect)),
        )
    }

    /// The world point of the local point `(u, v)` (columns, rows from the top-left corner) of
    /// a surface of `size` cells.
    #[must_use]
    pub fn point(&self, size: Size, cell_aspect: f64, u: f64, v: f64) -> Vec3 {
        let (column, row) = self.steps(cell_aspect);
        let (half_w, half_h) = (f64::from(size.width) / 2.0, f64::from(size.height) / 2.0);
        self.center
            .add_scaled(column, u - half_w)
            .add_scaled(row, v - half_h)
    }
}

/// What a closure surface receives besides its painting context (whose origin is the
/// surface's top-left cell and whose clip is the surface).
#[derive(Debug, Clone, Copy)]
pub struct SurfaceFrame<'v> {
    /// The surface's size in cells.
    pub size: Size,
    /// How the surface is seen: [`SurfaceView::scale_at`] tells how large each region of it
    /// is drawn, for detail chosen per region.
    pub view: &'v SurfaceView,
}

/// A closure surface's paint.
pub type SurfacePaint<'a> = Box<dyn Fn(&mut PaintCx<'_, '_>, &SurfaceFrame<'_>) + 'a>;

/// What a surface shows.
pub enum SurfaceContent<'a> {
    /// Any component, laid out to the surface's size; it receives input.
    Component(Element<'a>),
    /// A paint closure told how the surface is seen; it receives no input (the routing reports
    /// the local position, for the caller to act on).
    Paint(SurfacePaint<'a>),
}

/// A component placed in the world. See the [module docs](super).
pub struct Surface<'a> {
    pub(crate) id: SurfaceId,
    pub(crate) placement: Placement,
    pub(crate) size: Size,
    pub(crate) content: SurfaceContent<'a>,
    pub(crate) revision: Option<ComponentRevision>,
    pub(crate) layer: i32,
    pub(crate) two_sided: bool,
    pub(crate) interactive: bool,
    pub(crate) fill: Style,
}

impl std::fmt::Debug for Surface<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Surface")
            .field("id", &self.id)
            .field("placement", &self.placement)
            .field("size", &self.size)
            .field(
                "content",
                &match self.content {
                    SurfaceContent::Component(_) => "component",
                    SurfaceContent::Paint(_) => "paint",
                },
            )
            .field("revision", &self.revision)
            .field("layer", &self.layer)
            .field("two_sided", &self.two_sided)
            .field("interactive", &self.interactive)
            .field("fill", &self.fill)
            .finish()
    }
}

impl<'a> Surface<'a> {
    /// `component` on a surface of `size` cells at `placement`: one-sided, interactive, layer
    /// 0, over blank cells.
    #[must_use]
    pub fn component(
        id: SurfaceId,
        placement: Placement,
        size: Size,
        component: impl Component + 'a,
    ) -> Self {
        Self::element(id, placement, size, Element::new(component))
    }

    /// `element` on a surface (see [`Self::component`]).
    #[must_use]
    pub const fn element(
        id: SurfaceId,
        placement: Placement,
        size: Size,
        element: Element<'a>,
    ) -> Self {
        Self::with_content(id, placement, size, SurfaceContent::Component(element))
    }

    /// A surface painted by `paint`, which is told how the surface is seen (see
    /// [`SurfaceFrame`]). Its paint depends on the view when it reads it, so it is recorded
    /// every frame unless it declares a revision ([`Self::revision`]) that covers what it
    /// reads.
    #[must_use]
    pub fn paint(
        id: SurfaceId,
        placement: Placement,
        size: Size,
        paint: impl Fn(&mut PaintCx<'_, '_>, &SurfaceFrame<'_>) + 'a,
    ) -> Self {
        Self::with_content(id, placement, size, SurfaceContent::Paint(Box::new(paint)))
    }

    const fn with_content(
        id: SurfaceId,
        placement: Placement,
        size: Size,
        content: SurfaceContent<'a>,
    ) -> Self {
        Self {
            id,
            placement,
            size,
            content,
            revision: None,
            layer: 0,
            two_sided: false,
            interactive: true,
            fill: Style::new(),
        }
    }

    /// Return this surface declaring `revision` as its paint's: it paints the same while
    /// `revision` and its size are unchanged (a closure's, which declares none of its own). By
    /// default a component surface's revision is its component's, and a closure's is
    /// undeclared (painted every frame). A declared revision lets the surface's picture be
    /// recorded once and redrawn from the picture cache however the camera moves.
    #[must_use]
    pub const fn revision(mut self, revision: ComponentRevision) -> Self {
        self.revision = Some(revision);
        self
    }

    /// Return this surface in painter's `layer` (lower layers are drawn first, whatever their
    /// depth; default 0).
    #[must_use]
    pub const fn layer(mut self, layer: i32) -> Self {
        self.layer = layer;
        self
    }

    /// Return this surface drawn from behind too (mirrored, as a sheet of glass), instead of
    /// culled when it faces away (the default).
    #[must_use]
    pub const fn two_sided(mut self, two_sided: bool) -> Self {
        self.two_sided = two_sided;
        self
    }

    /// Return this surface taking input (the default) or never.
    #[must_use]
    pub const fn interactive(mut self, interactive: bool) -> Self {
        self.interactive = interactive;
        self
    }

    /// Return this surface drawn over cells of `style` (default: blanks), so every cell of it
    /// is opaque.
    #[must_use]
    pub const fn fill(mut self, style: Style) -> Self {
        self.fill = style;
        self
    }

    /// The surface's identity.
    #[must_use]
    pub const fn id(&self) -> SurfaceId {
        self.id
    }

    /// Where the surface is.
    #[must_use]
    pub const fn placement(&self) -> &Placement {
        &self.placement
    }

    /// The surface's size in cells.
    #[must_use]
    pub const fn size(&self) -> Size {
        self.size
    }

    /// Whether the surface takes input.
    #[must_use]
    pub const fn is_interactive(&self) -> bool {
        self.interactive
    }

    /// The revision of what the surface paints: the declared one, else its component's (a
    /// closure's is undeclared).
    #[must_use]
    pub fn content_revision(&self) -> ComponentRevision {
        self.revision.unwrap_or_else(|| match &self.content {
            SurfaceContent::Component(element) => element.revision(),
            SurfaceContent::Paint(_) => ComponentRevision::default(),
        })
    }

    /// The component, for a component surface.
    #[must_use]
    pub fn component_ref(&self) -> Option<&dyn Component> {
        match &self.content {
            SurfaceContent::Component(element) => Some(element.as_component()),
            SurfaceContent::Paint(_) => None,
        }
    }
}
