//! The world: surfaces laid out by a camera and painted in depth order.

use std::borrow::Cow;
use std::hash::{Hash, Hasher};

use bmux_tui::component::{
    ChildLayout, Component, ComponentRevision, Constraints, LayoutCx, LayoutId, LayoutNode,
    LogicalSize,
};
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
#[cfg(feature = "raster3d")]
use bmux_tui::picture::{Picture, PictureError};
use bmux_tui::resample::{PictureMapping, ResampleOptions};

use super::camera::{Camera, Lens};
use super::surface::{Surface, SurfaceContent, SurfaceFrame, SurfaceId};
use super::view::{Culled, SurfaceView, view};

/// A world of surfaces, built each frame from the caller's state (like the plane's
/// `PlaneItems`). See the [module docs](super).
#[derive(Debug)]
pub struct World<'a> {
    prefix: Cow<'static, str>,
    surfaces: Vec<Surface<'a>>,
    cell_aspect: f64,
    options: ResampleOptions,
}

impl<'a> World<'a> {
    /// The default cell aspect: a terminal cell is about twice as tall as it is wide.
    pub const CELL_ASPECT: f64 = 2.0;

    /// An empty world whose surfaces' pictures are keyed under `prefix` (unique per world on
    /// screen, like a component's identity).
    #[must_use]
    pub fn new(prefix: impl Into<Cow<'static, str>>) -> Self {
        Self {
            prefix: prefix.into(),
            surfaces: Vec::new(),
            cell_aspect: Self::CELL_ASPECT,
            options: ResampleOptions::DEFAULT,
        }
    }

    /// Return this world with `surface` added (a surface with the id of an earlier one replaces
    /// it).
    #[must_use]
    pub fn with(mut self, surface: Surface<'a>) -> Self {
        self.push(surface);
        self
    }

    /// Add `surface` (replacing an earlier one with its id).
    pub fn push(&mut self, surface: Surface<'a>) {
        if let Some(existing) = self.surfaces.iter_mut().find(|s| s.id == surface.id) {
            *existing = surface;
        } else {
            self.surfaces.push(surface);
        }
    }

    /// Return this world on cells `aspect` times as tall as they are wide (default
    /// [`Self::CELL_ASPECT`]).
    #[must_use]
    pub const fn cell_aspect(mut self, aspect: f64) -> Self {
        self.cell_aspect = aspect;
        self
    }

    /// Return this world resampling surfaces with `options`.
    #[must_use]
    pub const fn resample(mut self, options: ResampleOptions) -> Self {
        self.options = options;
        self
    }

    /// The cell aspect surfaces are placed and drawn with.
    #[must_use]
    pub const fn aspect(&self) -> f64 {
        self.cell_aspect
    }

    /// The surfaces, in the order they were added.
    #[must_use]
    pub fn surfaces(&self) -> &[Surface<'a>] {
        &self.surfaces
    }

    /// The surface `id`.
    #[must_use]
    pub fn surface(&self, id: SurfaceId) -> Option<&Surface<'a>> {
        self.surfaces.iter().find(|s| s.id == id)
    }

    /// The surface `placed` shows, by its identity: the surface at its index when that is
    /// still it (the layout was made from this world), else the surface with its identity (a
    /// layout made from an earlier world whose surfaces were added, removed or reordered).
    #[must_use]
    pub fn placed_surface(&self, placed: &PlacedSurface) -> Option<&Surface<'a>> {
        self.surfaces
            .get(placed.index)
            .filter(|s| s.id == placed.id)
            .or_else(|| self.surface(placed.id))
    }

    /// Where `camera` shows every surface in `viewport` (terminal cells): each surface's view,
    /// the cells it is drawn in and the mapping of each draw, in painter's order, and why the
    /// others are not drawn. Pure: painting and input both use it, so they cannot disagree.
    #[must_use]
    pub fn layout(&self, camera: &Camera, viewport: Rect) -> WorldLayout {
        let mut layout = WorldLayout {
            viewport,
            camera: camera.sanitized(),
            placed: Vec::new(),
            culled: Vec::new(),
        };
        let Some(lens) = Lens::new(camera, viewport.size(), self.cell_aspect) else {
            layout.culled = self
                .surfaces
                .iter()
                .map(|s| (s.id, Culled::Camera))
                .collect();
            return layout;
        };
        let origin = [i64::from(viewport.x), i64::from(viewport.y)];
        for (index, surface) in self.surfaces.iter().enumerate() {
            let seen = view(
                &lens,
                &surface.placement,
                surface.size,
                self.cell_aspect,
                surface.two_sided,
            );
            let view = match seen {
                Ok(view) => view,
                Err(culled) => {
                    layout.culled.push((surface.id, culled));
                    continue;
                }
            };
            let clips = view.clips(viewport.size(), lens.camera.near, lens.camera.far);
            if clips.is_empty() {
                layout.culled.push((surface.id, Culled::Outside));
                continue;
            }
            let bounds = Rect::new(0, 0, surface.size.width, surface.size.height);
            let draws = clips
                .iter()
                .map(|clip| {
                    let terminal = Rect::new(
                        viewport.x.saturating_add(clip.x),
                        viewport.y.saturating_add(clip.y),
                        clip.width,
                        clip.height,
                    );
                    PictureMapping::new(bounds, *view.projection(), origin, terminal)
                })
                .collect();
            layout.placed.push(PlacedSurface {
                id: surface.id,
                index,
                layer: surface.layer,
                interactive: surface.interactive,
                view,
                clips,
                draws,
            });
        }
        // Painter's order: by layer, farthest first, then by identity, the same on every run.
        layout.placed.sort_by(|a, b| {
            a.layer
                .cmp(&b.layer)
                .then_with(|| b.view.center_depth().total_cmp(&a.view.center_depth()))
                .then_with(|| a.id.cmp(&b.id))
        });
        layout.culled.sort_by_key(|(id, _)| *id);
        layout
    }

    /// Paint the world as `layout` (this world's [`Self::layout`]) places it, in `cx`'s
    /// coordinates, which must be those the layout's viewport is in (the terminal's, for
    /// routing input with [`super::WorldInput`]). The viewport is not cleared: paint a
    /// background first.
    ///
    /// Each surface is the picture of its content drawn over its fill at its size, recorded
    /// through the frame's picture cache (once per content revision, when declared) and drawn
    /// through its projection in each of its clips; the whole world is itself drawn from the
    /// picture cache while the layout and every surface's revision are unchanged.
    pub fn paint(&self, cx: &mut PaintCx<'_, '_>, layout: &WorldLayout) {
        let scene = Scene {
            world: self,
            layout,
            id: LayoutId::new(format!("{}.world", self.prefix)),
        };
        let viewport = layout.viewport;
        let node = LayoutNode::leaf(scene.id.clone(), LogicalSize::terminal(viewport.size()));
        cx.paint_retained_at(&scene, i32::from(viewport.x), i64::from(viewport.y), &node);
    }
}

impl World<'_> {
    /// The identity a surface's picture is recorded under.
    fn source_id(&self, id: SurfaceId) -> LayoutId {
        LayoutId::new(format!("{}.surface.{}", self.prefix, id.0))
    }

    /// Record the picture of the surface `placed` shows (its content over its fill, at its
    /// size) through the frame's picture cache, exactly as [`Self::paint`] records it for a
    /// resampled draw: under the same identity, so both share one cache entry.
    ///
    /// # Errors
    /// [`PictureError`] when the recording does not fit the default budget; `Ok(None)` when
    /// `placed` is not one of this world's surfaces.
    #[cfg(feature = "raster3d")]
    pub(crate) fn record_surface(
        &self,
        cx: &mut PaintCx<'_, '_>,
        placed: &PlacedSurface,
    ) -> Result<Option<Picture>, PictureError> {
        let Some(surface) = self.placed_surface(placed) else {
            return Ok(None);
        };
        let source = Source {
            id: self.source_id(surface.id),
            surface,
            view: &placed.view,
        };
        cx.record_component_retained(&source, surface.size)
            .map(Some)
    }
}

/// Where a camera shows a world's surfaces: see [`World::layout`].
#[derive(Debug, Clone, PartialEq)]
pub struct WorldLayout {
    viewport: Rect,
    camera: Camera,
    placed: Vec<PlacedSurface>,
    culled: Vec<(SurfaceId, Culled)>,
}

impl WorldLayout {
    /// The viewport (terminal cells).
    #[must_use]
    pub const fn viewport(&self) -> Rect {
        self.viewport
    }

    /// The camera, sanitized.
    #[must_use]
    pub const fn camera(&self) -> &Camera {
        &self.camera
    }

    /// The drawn surfaces in painter's order (later ones are drawn over earlier ones).
    #[must_use]
    pub fn placed(&self) -> &[PlacedSurface] {
        &self.placed
    }

    /// The surfaces not drawn, by identity, with why.
    #[must_use]
    pub fn culled(&self) -> &[(SurfaceId, Culled)] {
        &self.culled
    }

    /// The drawn surface `id`.
    #[must_use]
    pub fn surface(&self, id: SurfaceId) -> Option<&PlacedSurface> {
        self.placed.iter().find(|p| p.id == id)
    }

    /// The front-most surface whose draw shows terminal cell `point` (the last in painter's
    /// order), with the local cell it shows there.
    #[must_use]
    pub fn surface_at(&self, point: Point) -> Option<(&PlacedSurface, Point)> {
        self.placed
            .iter()
            .rev()
            .find_map(|placed| placed.to_local(point).map(|local| (placed, local)))
    }
}

/// A drawn surface in a [`WorldLayout`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedSurface {
    /// The surface.
    pub id: SurfaceId,
    /// Its position in [`World::surfaces`] of the world laid out (a hint only: look the
    /// surface up with [`World::placed_surface`], which goes by [`Self::id`]).
    pub index: usize,
    /// Its painter's layer.
    pub layer: i32,
    /// Whether it takes input.
    pub interactive: bool,
    /// How the camera sees it.
    pub view: SurfaceView,
    /// The viewport-local rectangles it is drawn in (one, the visible part of the viewport,
    /// unless it crosses the near or far plane).
    pub clips: Vec<Rect>,
    /// The mapping of each draw (one per clip), in terminal cells.
    pub draws: Vec<PictureMapping>,
}

impl PlacedSurface {
    /// The local cell the terminal cell `point` shows of this surface, when one of its draws
    /// shows it: the cell's centre sample, which is what was painted there wherever the
    /// surface is magnified (a minified cell is painted from the majority of its samples, so at
    /// minified edges the two can differ, as for F5's hit regions).
    #[must_use]
    pub fn to_local(&self, point: Point) -> Option<Point> {
        self.draws.iter().find_map(|draw| draw.to_local(point))
    }

    /// The draw showing `point`, else the first draw (for a captured pointer outside).
    #[must_use]
    pub fn mapping_at(&self, point: Point) -> Option<&PictureMapping> {
        self.draws
            .iter()
            .find(|draw| draw.to_local(point).is_some())
            .or_else(|| self.draws.first())
    }
}

/// The whole world as one component, painted through the picture cache under a revision of its
/// layout and every surface's content.
struct Scene<'w, 'a> {
    world: &'w World<'a>,
    layout: &'w WorldLayout,
    id: LayoutId,
}

impl Component for Scene<'_, '_> {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            self.id.clone(),
            constraints.constrain(LogicalSize::terminal(self.layout.viewport.size())),
        )
    }

    fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        for placed in &self.layout.placed {
            let Some(surface) = self.world.placed_surface(placed) else {
                continue;
            };
            let source = Source {
                id: self.world.source_id(surface.id),
                surface,
                view: &placed.view,
            };
            if let Some([dx, dy]) = placed.view.projection().translation()
                && let Ok(dx) = i32::try_from(dx)
            {
                // Seen head-on at scale one: painted where it lands (exactly what drawing its
                // picture there draws), as a child with its own cache entry, so the world's
                // picture holds no nested picture and stays cacheable.
                // Laid out without the frame's clock (reading it would keep the world's
                // picture from being reused); a surface's size does not depend on time.
                let node = source.layout(Constraints::tight(surface.size), &mut LayoutCx::new());
                for clip in &placed.clips {
                    cx.with_child(0, 0, LocalRect::terminal(*clip), |cx| {
                        cx.paint_retained_at(&source, dx, dy, &node);
                    });
                }
                continue;
            }
            let Ok(picture) = cx.record_component_retained(&source, surface.size) else {
                continue;
            };
            for clip in &placed.clips {
                cx.with_child(0, 0, LocalRect::terminal(*clip), |cx| {
                    // In range by construction: the projection lands in the viewport.
                    let _ = cx.draw_picture_resampled(
                        &picture,
                        placed.view.projection(),
                        self.world.options,
                    );
                });
            }
        }
    }

    fn revision(&self) -> ComponentRevision {
        let mut hasher = std::hash::DefaultHasher::new();
        let viewport = self.layout.viewport;
        (viewport.x, viewport.y, viewport.width, viewport.height).hash(&mut hasher);
        format!("{:?}", self.world.options).hash(&mut hasher);
        let mut revision = ComponentRevision::new(0, 0);
        for placed in &self.layout.placed {
            placed.id.hash(&mut hasher);
            for value in placed.view.projection().matrix() {
                value.to_bits().hash(&mut hasher);
            }
            for clip in &placed.clips {
                (clip.x, clip.y, clip.width, clip.height).hash(&mut hasher);
            }
            let Some(surface) = self.world.placed_surface(placed) else {
                continue;
            };
            (surface.size.width, surface.size.height).hash(&mut hasher);
            format!("{:?}", surface.fill).hash(&mut hasher);
            revision = revision.combine(surface.content_revision());
        }
        let own = hasher.finish();
        revision.combine(ComponentRevision::new(own, own))
    }
}

/// A surface's content over its fill, at its size: what its picture records, keyed by the
/// surface (closures' content shares no identity of its own), under the content's revision.
struct Source<'s, 'a> {
    id: LayoutId,
    surface: &'s Surface<'a>,
    view: &'s SurfaceView,
}

impl Component for Source<'_, '_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let size = constraints.constrain(LogicalSize::terminal(self.surface.size));
        match &self.surface.content {
            SurfaceContent::Component(element) => {
                let body = element.layout(constraints, cx);
                LayoutNode::with_children(self.id.clone(), size, vec![ChildLayout::new(0, 0, body)])
            }
            SurfaceContent::Paint(_) => LayoutNode::leaf(self.id.clone(), size),
        }
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let size = layout.terminal_rect(0, 0).size();
        // Every cell opaque, so the surface's cells decide what is under the pointer.
        for y in 0..size.height {
            cx.replace_blanks(0, i64::from(y), size.width, self.surface.fill);
        }
        cx.with_style(self.surface.fill, |cx| match &self.surface.content {
            SurfaceContent::Component(element) => {
                if let Some(body) = layout.children.first() {
                    element.paint(&body.node, cx);
                }
            }
            SurfaceContent::Paint(paint) => paint(
                cx,
                &SurfaceFrame {
                    size: Size::new(size.width, size.height),
                    view: self.view,
                },
            ),
        });
    }

    fn revision(&self) -> ComponentRevision {
        let mut hasher = std::hash::DefaultHasher::new();
        format!("{:?}", self.surface.fill).hash(&mut hasher);
        let own = hasher.finish();
        self.surface
            .content_revision()
            .combine(ComponentRevision::new(own, own))
    }
}
