//! Live items: arbitrary components painted inside plane items, with a smart detail ladder.
//!
//! An item whose [`PlaneItems::content`] returns an [`ItemContent`] embeds a bmux
//! [`Component`] (or a paint closure, [`ItemContent::paint`]). The plane paints it *live*, at
//! full detail, inside the item's projected rectangle, and routes pointer and keyboard input
//! into it ([`LiveInput`]). As the camera zooms out the item steps down a ladder of detail
//! levels, so almost every component needs no custom renderer:
//!
//! | Level | Drawn as | Interactive |
//! | --- | --- | --- |
//! | `Live` (zoom within [`DetailThresholds::live`] of 1) | the component painted at the size it gets | yes |
//! | `Reflowed` (content at least [`ContentThresholds::reflowed`], or the item's [`ItemContent::readable`]) | the component repainted at its smaller (or larger) on-screen size: components paint into whatever rectangle they get | yes |
//! | `Thumbnail` (content at least [`ContentThresholds::thumbnail`]) | a picture of the component's paint at its natural size, drawn scaled through a [`ThumbnailRenderer`], or the item's own [`ItemContent::thumbnail`] painter | no |
//! | `Label` | the item's pill (one row with its name), or the item's own [`ItemContent::summary`] painter | no |
//! | `Point` | a sub-cell dot, as any item | no |
//!
//! [`DetailThresholds::content_level`] chooses the level. Items without content keep the card,
//! pill and point drawing (and bdag parity) unchanged.
//!
//! # Frames
//!
//! Content is framed by default ([`ItemContent::framed`]): the item's rectangle is filled with
//! its card background and drawn with a one-cell border coloured by its emphasis exactly as a
//! card's (heavy when selected or focused, double when folded; a focused item's border takes
//! [`PlanePalette::selected`]), with a title in the top border: a `●` in the item's tone and its
//! name. The content rectangle is the inside of the border, so its on-screen size is the item's
//! less two cells each way; unframed content fills the item. Components paint under an inherited
//! style carrying the card background, so cells they leave without a background keep it.
//!
//! # Thumbnails
//!
//! A thumbnail is the component recorded into a [`Picture`] at its natural size (the content
//! rectangle at zoom 1) and drawn through a uniform-per-axis scale and a translation onto the
//! content rectangle by the plane's [`ThumbnailRenderer`]. The default, [`ProjectedPictures`],
//! calls [`PaintCx::draw_picture_projected`], which resamples the picture's cells through the
//! scale. A renderer that refuses a projection makes the plane draw the item at the `Label` level
//! instead (it asks [`ThumbnailRenderer::supports`] before painting anything, so no picture is
//! recorded in vain).
//!
//! Thumbnails are painted from pictures. When the content declares its revision
//! ([`ItemContent::content_revision`]: its component's, or one given with
//! [`ItemContent::revision`]), the picture at the natural size is recorded once per item,
//! content revision, natural size and style through the framework's picture cache
//! ([`PaintCx::record_component_retained`]) and drawn through whatever scale each zoom gives;
//! and when the renderer declares its own ([`ThumbnailRenderer::revision`], as
//! [`ProjectedPictures`] does), the scaled drawing is itself a cached picture, replayed exactly
//! while the plane pans at one zoom (whole-cell moves). Live and reflowed bodies are drawn from
//! their pictures too, at any layout size (a body that ignored its tight constraints is drawn
//! clipped to the item, as painted). Nothing here keeps a picture: the cache is the frame's.
//! [`LiveInput`] routes nothing to thumbnails; the metadata a renderer draws with a picture (the
//! resampler's transformed hit regions) is the renderer's.
//!
//! # Interaction
//!
//! Live and reflowed items are laid out once per paint, at their content rectangle's size, and
//! painted from that layout in a child context translated to the content rectangle and clipped
//! to it and the viewport; the plane reports each one in [`PlanePaint::live`] as a [`LiveItem`]
//! (its layout, origin and visible cells). [`LiveInput::route`] routes events through exactly
//! that layout, transform and clip, so painting and input use one layout. Items off screen are
//! not painted, are not reported and receive nothing. Before the component paints, the item
//! registers its `{prefix}.item.{id}` hit region over its whole rectangle, so the component's
//! own hit regions lie above it. Items painted after it (the selection, a hovered card or pill
//! widened over its neighbours, any overlapping item) cover it: their hit regions lie above the
//! component's, and the plane reports the covered cells ([`LiveItem::covered`]) so
//! [`LiveInput`] routes nothing there; those cells belong to the item on top.
//!
//! Application state stays caller-owned: the component borrows it (a table's
//! `RefCell<TableState>`, a text view's scroll state), and [`LiveInput`] holds only the focused
//! item and the item holding a pointer capture. See [`LiveInput`] for which events go where.
//!
//! [`PlaneItems::content`]: super::PlaneItems::content
//! [`DetailThresholds::live`]: super::DetailThresholds::live
//! [`DetailThresholds::content_level`]: super::DetailThresholds::content_level
//! [`ContentThresholds::reflowed`]: super::ContentThresholds::reflowed
//! [`ContentThresholds::thumbnail`]: super::ContentThresholds::thumbnail
//! [`PlanePalette::selected`]: super::PlanePalette::selected
//! [`PlanePaint::live`]: super::PlanePaint::live

use bmux_tui::buffer::Buffer;
use std::hash::{Hash, Hasher};

use bmux_tui::component::{
    ChildLayout, Component, ComponentRevision, Constraints, Element, EventCx, LayoutCx, LayoutId,
    LayoutNode, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::paint::PaintCx;
use bmux_tui::picture::{Picture, PictureRecording, PictureReplayError, ReplayPath};
use bmux_tui::projection::Projection;
use bmux_tui::style::{Color, Style};

use super::camera::{DetailLevel, ScreenSize};
use super::geometry::ItemId;
use super::items::{ItemEmphasis, PlaneItems};
use super::paint::PlanePaint;
use super::styles::PlanePalette;

/// What a custom summary or thumbnail painter receives besides its painting context, whose
/// origin is the top-left cell of the area it paints and whose clip is that area (and the
/// viewport).
#[derive(Debug, Clone, Copy)]
pub struct ContentFrame<'p> {
    /// The area's size in cells.
    pub size: Size,
    /// The level being drawn (`Thumbnail` or `Label`).
    pub level: DetailLevel,
    /// The item's emphasis (fade content with [`PlanePalette::fade_style`] when faded).
    pub emphasis: ItemEmphasis,
    /// The background under the area: the card background inside a frame, else the surface.
    pub background: Color,
    /// The plane's palette.
    pub palette: &'p PlanePalette,
}

/// A custom painter for one detail level of an item's content.
pub type ContentPainter<'a> = Box<dyn Fn(&mut PaintCx<'_, '_>, &ContentFrame<'_>) + 'a>;

/// The live content of an item. See the [module docs](self).
pub struct ItemContent<'a> {
    pub(crate) body: Element<'a>,
    pub(crate) revision: Option<ComponentRevision>,
    pub(crate) framed: bool,
    pub(crate) readable: Option<ScreenSize>,
    pub(crate) interactive: bool,
    pub(crate) summary: Option<ContentPainter<'a>>,
    pub(crate) thumbnail: Option<ContentPainter<'a>>,
}

impl std::fmt::Debug for ItemContent<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ItemContent")
            .field("revision", &self.revision)
            .field("framed", &self.framed)
            .field("readable", &self.readable)
            .field("interactive", &self.interactive)
            .field("summary", &self.summary.is_some())
            .field("thumbnail", &self.thumbnail.is_some())
            .finish_non_exhaustive()
    }
}

impl<'a> ItemContent<'a> {
    /// Content that is `component`: framed, interactive, readable from the plane's
    /// [`ContentThresholds::reflowed`](super::ContentThresholds::reflowed), with the default
    /// thumbnail and label.
    #[must_use]
    pub fn component(component: impl Component + 'a) -> Self {
        Self::element(Element::new(component))
    }

    /// Content that is `element` (see [`Self::component`]).
    #[must_use]
    pub const fn element(element: Element<'a>) -> Self {
        Self {
            body: element,
            revision: None,
            framed: true,
            readable: None,
            interactive: true,
            summary: None,
            thumbnail: None,
        }
    }

    /// Content painted by `paint` into a rectangle of the given size (at its local origin), as a
    /// component without input (see [`Self::component`]).
    #[must_use]
    pub fn paint(paint: impl Fn(&mut PaintCx<'_, '_>, Size) + 'a) -> Self {
        Self::component(PaintFn(paint))
    }

    /// Return this content declaring `revision` as its paint's: it paints the same while
    /// `revision`, the size it is given and the plane's styles are unchanged (a closure's
    /// content, say, which declares no revision of its own). By default the content's revision
    /// is its component's ([`Component::revision`]). A declared revision lets its live body and
    /// its thumbnail be recorded once and drawn from the framework's picture cache (see
    /// [Thumbnails](self#thumbnails)).
    #[must_use]
    pub const fn revision(mut self, revision: ComponentRevision) -> Self {
        self.revision = Some(revision);
        self
    }

    /// The revision of what the content paints: the one given with [`Self::revision`], else its
    /// component's.
    #[must_use]
    pub fn content_revision(&self) -> ComponentRevision {
        self.revision
            .unwrap_or_else(|| self.body.as_component().revision())
    }

    /// Return this content framed (the default) or filling the item.
    #[must_use]
    pub const fn framed(mut self, framed: bool) -> Self {
        self.framed = framed;
        self
    }

    /// Return this content reflowed only while its rectangle is at least `size`; smaller, it
    /// becomes a thumbnail or a label.
    #[must_use]
    pub const fn readable(mut self, size: ScreenSize) -> Self {
        self.readable = Some(size);
        self
    }

    /// Return this content receiving input while live (the default) or never.
    #[must_use]
    pub const fn interactive(mut self, interactive: bool) -> Self {
        self.interactive = interactive;
        self
    }

    /// Return this content drawn at the `Label` level by `paint` instead of the item's pill. It
    /// paints the pill's row (one row, at least one column).
    #[must_use]
    pub fn summary(mut self, paint: impl Fn(&mut PaintCx<'_, '_>, &ContentFrame<'_>) + 'a) -> Self {
        self.summary = Some(Box::new(paint));
        self
    }

    /// Return this content drawn at the `Thumbnail` level by `paint` (inside its frame) instead
    /// of a scaled picture of the component.
    #[must_use]
    pub fn thumbnail(
        mut self,
        paint: impl Fn(&mut PaintCx<'_, '_>, &ContentFrame<'_>) + 'a,
    ) -> Self {
        self.thumbnail = Some(Box::new(paint));
        self
    }

    /// The component.
    #[must_use]
    pub fn body(&self) -> &dyn Component {
        self.body.as_component()
    }
}

/// A paint closure as a component filling the rectangle it is given.
struct PaintFn<F>(F);

impl<F: Fn(&mut PaintCx<'_, '_>, Size)> Component for PaintFn<F> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let size = constraints.constrain(LogicalSize::new(
            constraints.max_width(),
            constraints.max_height().unwrap_or(0),
        ));
        LayoutNode::leaf(LayoutId::new("plane.content"), size)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        (self.0)(cx, layout.terminal_rect(0, 0).size());
    }
}

/// Draws pictures through scaling projections: the seam between a plane's thumbnails and the
/// cell resampler.
pub trait ThumbnailRenderer {
    /// Whether [`Self::draw`] can draw through `projection`. The plane asks before painting a
    /// thumbnail and draws the item's label instead when it cannot.
    fn supports(&self, projection: &Projection) -> bool;

    /// Draw `picture` through `projection` (its local coordinates to `cx`'s).
    ///
    /// # Errors
    /// Returns the replay error when the picture cannot be drawn through `projection`.
    fn draw(
        &self,
        cx: &mut PaintCx<'_, '_>,
        picture: &Picture,
        projection: &Projection,
    ) -> Result<ReplayPath, PictureReplayError>;

    /// The revision of what [`Self::draw`] draws for a picture and a projection: declared (with
    /// [`ComponentRevision::new`]) when the same picture and projection always draw the same,
    /// so the plane may draw a thumbnail from the framework's picture cache while it pans. The
    /// default is undeclared: every thumbnail is drawn.
    fn revision(&self) -> ComponentRevision {
        ComponentRevision::default()
    }
}

/// The default [`ThumbnailRenderer`]: [`PaintCx::draw_picture_projected`].
///
/// [`ThumbnailRenderer::supports`] asks the framework by drawing an empty picture through the
/// projection into a one-cell scratch frame, so thumbnails appear as soon as the framework
/// draws pictures through scaling projections, without a change here.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProjectedPictures;

impl ThumbnailRenderer for ProjectedPictures {
    fn supports(&self, projection: &Projection) -> bool {
        let Ok(empty) = PictureRecording::new(Rect::default()).record(|_| {}) else {
            return false;
        };
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame)
            .draw_picture_projected(&empty, projection)
            .is_ok()
    }

    fn draw(
        &self,
        cx: &mut PaintCx<'_, '_>,
        picture: &Picture,
        projection: &Projection,
    ) -> Result<ReplayPath, PictureReplayError> {
        cx.draw_picture_projected(picture, projection)
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(0, 0)
    }
}

/// The content of an item at its natural size, under an identity of the item's: what a
/// thumbnail records ([`PaintCx::record_component_retained`]), keyed by the item rather than by
/// its component (closures' content shares one identity), with the content's revision.
struct ContentSource<'c, 'a> {
    id: LayoutId,
    content: &'c ItemContent<'a>,
}

impl Component for ContentSource<'_, '_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let body = self.content.body.layout(constraints, cx);
        LayoutNode::with_children(
            self.id.clone(),
            body.size,
            vec![ChildLayout::new(0, 0, body)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        paint_body(self.content, layout, cx);
    }

    fn revision(&self) -> ComponentRevision {
        self.content.content_revision()
    }
}

/// Paint `content`'s component from the layout it holds as `layout`'s only child (a
/// [`ContentSource`] or a [`ClippedBody`]): the wrapper's cache entry covers it.
fn paint_body(content: &ItemContent<'_>, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
    if let Some(body) = layout.children.first() {
        content.body.paint(&body.node, cx);
    }
}

/// An item's thumbnail as a component the size of its content rectangle on screen: the
/// interior's fill (framed), then the content's picture at its natural size drawn through the
/// scale onto it. Painted through the framework's picture cache, so the picture of the content
/// is recorded once per key and the scaled drawing is replayed exactly while the plane pans at
/// one zoom (whole-cell moves).
pub(crate) struct Thumbnail<'c, 'a> {
    /// The item's identity for the cache (`{prefix}.item.{id}.thumbnail`).
    pub(crate) id: LayoutId,
    pub(crate) content: &'c ItemContent<'a>,
    /// The content rectangle's size at zoom 1.
    pub(crate) natural: Size,
    /// The style the frame filled the interior with (framed content).
    pub(crate) fill: Option<Style>,
    pub(crate) renderer: &'c dyn ThumbnailRenderer,
}

impl Thumbnail<'_, '_> {
    /// The projection from the natural size onto `size` cells at the origin, or `None` when
    /// either is empty.
    pub(crate) fn projection(natural: Size, size: Size) -> Option<Projection> {
        if natural.width == 0 || natural.height == 0 || size.width == 0 || size.height == 0 {
            return None;
        }
        Projection::scale_xy(
            f64::from(size.width) / f64::from(natural.width),
            f64::from(size.height) / f64::from(natural.height),
        )
        .ok()
    }
}

impl Component for Thumbnail<'_, '_> {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            self.id.clone(),
            constraints.constrain(LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or(0),
            )),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let size = layout.terminal_rect(0, 0).size();
        if let Some(style) = self.fill {
            // The frame filled these cells alike: filled again here, the thumbnail covers them
            // itself, so its picture replays over anything.
            for y in 0..size.height {
                cx.replace_blanks(0, i64::from(y), size.width, style);
            }
        }
        let Some(projection) = Self::projection(self.natural, size) else {
            return;
        };
        let source = ContentSource {
            id: LayoutId::new(format!("{}.content", self.id.as_str())),
            content: self.content,
        };
        let Ok(picture) = cx.record_component_retained(&source, self.natural) else {
            return;
        };
        // A picture the renderer cannot draw leaves the framed background: the plane asked
        // whether it could, so this is only a budget or range failure.
        let _ = self.renderer.draw(cx, &picture, &projection);
    }

    fn revision(&self) -> ComponentRevision {
        let mut hasher = std::hash::DefaultHasher::new();
        (self.natural.width, self.natural.height, self.fill).hash(&mut hasher);
        let own = hasher.finish();
        self.content
            .content_revision()
            .combine(self.renderer.revision())
            .combine(ComponentRevision::new(own, own))
    }
}

/// A live body laid out to a size other than its content rectangle's (it ignored its tight
/// constraints), or one whose revision the content declares ([`ItemContent::revision`]),
/// painted clipped to the rectangle under the content's revision: one node the rectangle's size
/// holding the body's layout, so the framework's picture cache keys it by the item and both
/// sizes.
pub(crate) struct ClippedBody<'c, 'a> {
    pub(crate) content: &'c ItemContent<'a>,
}

impl ClippedBody<'_, '_> {
    /// The node for the body laid out to `body` inside a rectangle of `size`, identified as
    /// `id`.
    pub(crate) fn node(id: LayoutId, size: Size, body: LayoutNode) -> LayoutNode {
        LayoutNode::with_children(
            id,
            LogicalSize::terminal(size),
            vec![ChildLayout::new(0, 0, body)],
        )
    }
}

impl Component for ClippedBody<'_, '_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let body = self.content.body.layout(constraints, cx);
        LayoutNode::with_children(
            LayoutId::new("plane.body"),
            constraints.constrain(body.size),
            vec![ChildLayout::new(0, 0, body)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        paint_body(self.content, layout, cx);
    }

    fn revision(&self) -> ComponentRevision {
        self.content.content_revision()
    }
}

/// A live item as the last paint laid it out (layout write-back, [`PlanePaint::live`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveItem {
    /// The item.
    pub id: ItemId,
    /// `Live` or `Reflowed`.
    pub level: DetailLevel,
    /// The screen column of the content rectangle's left edge (it may be off screen).
    pub x: i32,
    /// The screen row of the content rectangle's top edge (it may be off screen).
    pub y: i64,
    /// The content rectangle's size: what the component was laid out to.
    pub size: Size,
    /// The visible part of the content rectangle (inside the viewport); never empty.
    pub clip: Rect,
    /// Whether the content takes input ([`ItemContent::interactive`]).
    pub interactive: bool,
    /// The parts of [`Self::clip`] that items painted after this one cover (the selection,
    /// a hovered card or pill widened over it, any overlapping item): those cells show the
    /// other item, so they are not this content's and route nothing to it.
    pub covered: Vec<Rect>,
    /// The component's layout, as painted.
    pub layout: LayoutNode,
}

impl LiveItem {
    /// Whether screen cell `point` shows this item's content: it is visible and no item
    /// painted later covers it.
    #[must_use]
    pub fn contains(&self, point: Point) -> bool {
        self.clip.contains(point) && !self.covered.iter().any(|rect| rect.contains(point))
    }

    /// An event context for this item: its layout, translated to its content rectangle and
    /// clipped to its visible cells, as it was painted.
    pub fn with_event_cx<R>(&self, f: impl FnOnce(&mut EventCx<'_>) -> R) -> R {
        let mut cx = EventCx::with_clip(&self.layout, self.clip);
        cx.with_transform(0, 0, self.x, self.y, self.clip, f)
    }
}

/// The result of [`LiveInput::route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveRouting {
    /// The live item the event was offered to, if any.
    pub item: Option<ItemId>,
    /// What its component did; [`EventOutcome::Ignored`] (also when no item took the event)
    /// means route the event on, to the plane's controller.
    pub outcome: EventOutcome,
    /// Whether the focused item changed (redraw: the focused frame changed).
    pub focus_changed: bool,
}

impl LiveRouting {
    const IGNORED: Self = Self {
        item: None,
        outcome: EventOutcome::Ignored,
        focus_changed: false,
    };

    /// Whether a live item consumed the event.
    #[must_use]
    pub const fn consumed(&self) -> bool {
        !matches!(self.outcome, EventOutcome::Ignored)
    }

    /// Whether the plane should be drawn again.
    #[must_use]
    pub const fn needs_redraw(&self) -> bool {
        self.focus_changed || matches!(self.outcome, EventOutcome::Redraw)
    }
}

/// Caller-owned input state of a plane's live items: the focused item and the item holding a
/// pointer capture. Transient, like the plane controller's gesture.
///
/// Route each event through [`Self::route`] before the plane's
/// [`PlaneController`](super::PlaneController), unless the controller has a press in progress
/// ([`PlaneController::is_pressed`](super::PlaneController::is_pressed)), and hand it to the
/// controller when the routing is not [consumed](LiveRouting::consumed):
///
/// | Event | Goes to |
/// | --- | --- |
/// | Left, middle or right press | the live, interactive item whose content shows at the pointer: visible, not covered by an item painted after it (the selection, a widened hovered card or pill: [`LiveItem::covered`]), and not under the overview or the zoom control: it becomes the focused item, and holds the pointer capture when its component consumes the press. A press elsewhere clears the focus. |
/// | Drag, release | the capturing item wherever the pointer is (a release ends the capture), else the item under the pointer |
/// | Pointer move | the item under the pointer |
/// | Wheel | the item under the pointer when it is the focused item (otherwise the plane zooms and pans) |
/// | Key, paste | the focused item, while it is live; a focused item no longer live loses the focus |
/// | Anything else | nobody |
///
/// Applications bind their own key to leave a focused item (bdag-like plane navigation resumes
/// once [`Self::blur`] clears it); keys the component ignores come back as not consumed.
/// Components that style or gate input on having the keyboard keep that in their own state
/// (a table's `TableState::set_focused`, a scroll view's `interaction.focused`): set it when
/// [`LiveRouting::focus_changed`] reports a change, as the `plane_showcase` example does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveInput {
    focused: Option<ItemId>,
    captured: Option<ItemId>,
}

impl LiveInput {
    /// The focused live item: keys go to it.
    #[must_use]
    pub const fn focused(&self) -> Option<ItemId> {
        self.focused
    }

    /// The item holding the pointer capture.
    #[must_use]
    pub const fn captured(&self) -> Option<ItemId> {
        self.captured
    }

    /// Focus `item` (`None` clears the focus); returns whether the focus changed.
    pub fn focus(&mut self, item: Option<ItemId>) -> bool {
        let changed = self.focused != item;
        self.focused = item;
        changed
    }

    /// Clear the focus and the capture; returns whether the focus changed.
    pub fn blur(&mut self) -> bool {
        self.captured = None;
        self.focus(None)
    }

    /// Route `event` to the live item it is for (see the [type docs](Self)), through the
    /// layouts `paint` (the last paint's write-back) reports, building each component again
    /// from `items`.
    pub fn route<S: PlaneItems + ?Sized>(
        &mut self,
        event: &Event,
        items: &S,
        paint: &PlanePaint,
    ) -> LiveRouting {
        match event {
            Event::Mouse(mouse) => {
                self.route_mouse(event, mouse.kind, mouse.position, items, paint)
            }
            Event::Key(_) | Event::Paste(_) => {
                let Some(id) = self.focused else {
                    return LiveRouting::IGNORED;
                };
                let Some(live) = paint.live.iter().find(|l| l.id == id && l.interactive) else {
                    self.focused = None;
                    self.captured = None;
                    return LiveRouting {
                        focus_changed: true,
                        ..LiveRouting::IGNORED
                    };
                };
                LiveRouting {
                    item: Some(id),
                    outcome: forward(items, live, event),
                    focus_changed: false,
                }
            }
            _ => LiveRouting::IGNORED,
        }
    }

    fn route_mouse<S: PlaneItems + ?Sized>(
        &mut self,
        event: &Event,
        kind: MouseEventKind,
        point: Point,
        items: &S,
        drawn: &PlanePaint,
    ) -> LiveRouting {
        let releasing = matches!(kind, MouseEventKind::Up(_));
        if let Some(id) = self.captured
            && matches!(kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_))
        {
            if releasing {
                self.captured = None;
            }
            let Some(live) = drawn.live.iter().find(|l| l.id == id) else {
                self.captured = None;
                return LiveRouting::IGNORED;
            };
            return LiveRouting {
                item: Some(id),
                outcome: forward(items, live, event),
                focus_changed: false,
            };
        }
        let on_controls = drawn.overview.is_some_and(|o| o.contains(point.x, point.y))
            || drawn.zoom_control.is_some_and(|z| z.rect().contains(point));
        let target = if on_controls {
            None
        } else {
            drawn
                .live
                .iter()
                .rev()
                .find(|l| l.interactive && l.contains(point))
        };
        let pressing = matches!(kind, MouseEventKind::Down(_));
        let Some(live) = target else {
            let focus_changed = pressing && self.focus(None);
            return LiveRouting {
                focus_changed,
                ..LiveRouting::IGNORED
            };
        };
        let wheel = matches!(
            kind,
            MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        );
        if wheel && self.focused != Some(live.id) {
            return LiveRouting::IGNORED;
        }
        let focus_changed = pressing && self.focus(Some(live.id));
        let outcome = forward(items, live, event);
        if pressing && outcome != EventOutcome::Ignored {
            self.captured = Some(live.id);
        }
        LiveRouting {
            item: Some(live.id),
            outcome,
            focus_changed,
        }
    }
}

/// Offer `event` to `live`'s component, built again from `items`, through its painted layout.
fn forward<S: PlaneItems + ?Sized>(items: &S, live: &LiveItem, event: &Event) -> EventOutcome {
    let Some(content) = items.content(live.id) else {
        return EventOutcome::Ignored;
    };
    live.with_event_cx(|cx| content.body.event(event, &live.layout, cx))
}
