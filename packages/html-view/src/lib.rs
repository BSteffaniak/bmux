//! Paints a `bmux_html` [`LayoutSnapshot`] into a BMUX [`PaintCx`].
//!
//! The snapshot is the single geometry source: cells, borders, images, hit
//! regions, focus order, selection runs, and scrolling all derive from it, and
//! nothing is measured again here except fallback labels the view generates
//! itself (measured with BMUX cell geometry).
//!
//! * **Text** paints cluster by cluster at the snapshot's columns and widths.
//!   A wide grapheme that does not fit inside a clip entirely is not drawn.
//! * **Borders and rules** join through a junction-aware line canvas; corners
//!   with a radius become rounded glyphs where both edges are single lines.
//! * **Islands** become [`ImageContribution`]s when the host can show images
//!   and supplies pixels; otherwise the island's alt text, caption, or a
//!   labelled box is drawn.
//! * **Virtualization.** Only the row bands that intersect the visible clip
//!   are painted, each clipped to its own rows.
//!
//! Application state (scroll position, focus, raster pixels) is caller-owned:
//! see [`HtmlViewState`] and [`HtmlView::visible_islands`].

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod lines;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use bmux_html_models::{
    Band, BorderEdge, Borders, CellPixels, CellPoint, CellRect, IslandId, IslandSource,
    LayoutSnapshot, LineStyle, NodeId, PixelSize, RasterImage, RasterIsland, Rgba,
    ScrollGranularity, ScrollRequest, TextRun, TextRunKind, TextStyle,
};
use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::hit::{HitId, HitRegion};
use bmux_tui::image::{
    ImageBounds, ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload,
    ImagePixelFormat, ImagePlacement,
};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::selection::{SelectionCell, SelectionScope, SelectionTextRun};
use bmux_tui::style::{Color, Modifier, Style};

pub use lines::{LineCanvas, LineCell};

/// Whether page colors are painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PageColors {
    /// Paint the page's foreground and background colors.
    #[default]
    Author,
    /// Keep the host theme's colors; paint only text attributes and lines.
    Theme,
}

/// Selection registration for the view's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionOptions {
    /// The selection scope the view registers.
    pub scope: String,
    /// The enclosing scope, if any.
    pub parent: Option<String>,
    /// Caller-owned content revision (bump when the page changes).
    pub revision: u64,
}

/// Presentation options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlViewOptions {
    /// Stable caller-owned identity; prefixes hit ids and image keys.
    pub key: String,
    /// Whether the host can show images. Without graphics, islands show text.
    pub graphics: bool,
    /// A hint drawn inside island fallback boxes, such as how to open the page
    /// in a browser.
    pub fallback_hint: Option<String>,
    /// Whether page colors are painted.
    pub colors: PageColors,
    /// Selection registration, when the host supports selection.
    pub selection: Option<SelectionOptions>,
    /// Base style under everything the page paints. Its foreground colors
    /// text the page leaves uncolored; its background is the host canvas the
    /// view is painted over, which translucent page colors blend with. The
    /// view does not paint that background itself: cells keep whatever is
    /// beneath them (the host's canvas or a page box) unless the page colors
    /// them.
    pub base: Style,
    /// Style added to the focused element's text.
    pub focus: Style,
}

impl HtmlViewOptions {
    /// Options with defaults for the given key.
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            graphics: false,
            fallback_hint: None,
            colors: PageColors::Author,
            selection: None,
            base: Style::new(),
            focus: Style::new().add_modifier(Modifier::REVERSED),
        }
    }
}

/// Caller-owned view state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HtmlViewState {
    /// The document row at the top of the view.
    pub scroll_row: u32,
    /// The focused element.
    pub focus: Option<NodeId>,
}

impl HtmlViewState {
    /// The largest useful scroll position for a view `view_rows` tall.
    #[must_use]
    pub const fn max_scroll(snapshot: &LayoutSnapshot, view_rows: u32) -> u32 {
        snapshot.rows.saturating_sub(view_rows)
    }

    /// Scroll by `delta` rows, clamped to the document.
    pub fn scroll_by(&mut self, snapshot: &LayoutSnapshot, view_rows: u32, delta: i64) {
        let target = i64::from(self.scroll_row).saturating_add(delta);
        let max = i64::from(Self::max_scroll(snapshot, view_rows));
        self.scroll_row = u32::try_from(target.clamp(0, max)).unwrap_or(0);
    }

    /// Scroll by what the document did not consume
    /// (`DispatchOutcome::unconsumed_scroll`): lines are rows, a page is the view less two
    /// rows (at least one), and `Document` goes to the start or the end. Columns are
    /// ignored (the view does not scroll sideways).
    pub fn scroll_request(
        &mut self,
        snapshot: &LayoutSnapshot,
        view_rows: u32,
        request: ScrollRequest,
    ) {
        let rows = i64::from(request.delta_rows);
        let delta = match request.granularity {
            ScrollGranularity::Line => rows,
            ScrollGranularity::Page => {
                rows.saturating_mul(i64::from(view_rows.saturating_sub(2).max(1)))
            }
            ScrollGranularity::Document => rows.signum().saturating_mul(i64::from(snapshot.rows)),
        };
        self.scroll_by(snapshot, view_rows, delta);
    }

    /// Scroll the least amount that shows `rect` (its top when taller than
    /// the view).
    pub fn scroll_to(&mut self, snapshot: &LayoutSnapshot, view_rows: u32, rect: CellRect) {
        if rect.row < self.scroll_row || rect.height > view_rows {
            self.scroll_row = rect.row;
        } else if rect.bottom() > self.scroll_row + view_rows {
            self.scroll_row = rect.bottom() - view_rows;
        }
        self.scroll_row = self.scroll_row.min(Self::max_scroll(snapshot, view_rows));
    }

    /// Move focus to the next (or previous) focus target in tab order and
    /// scroll it into view. Returns the new focus.
    pub fn focus_next(
        &mut self,
        snapshot: &LayoutSnapshot,
        view_rows: u32,
        backwards: bool,
    ) -> Option<NodeId> {
        // `snapshot.focusables` is in sequential focus order; negative `tabindex` values are
        // focusable by click only.
        let targets: Vec<_> = snapshot
            .focusables
            .iter()
            .filter(|target| target.tab_index >= 0)
            .collect();
        if targets.is_empty() {
            self.focus = None;
            return None;
        }
        let current = self
            .focus
            .and_then(|node| targets.iter().position(|target| target.node == node));
        let next = match (current, backwards) {
            (None, false) => 0,
            (None, true) => targets.len() - 1,
            (Some(index), false) => (index + 1) % targets.len(),
            (Some(index), true) => (index + targets.len() - 1) % targets.len(),
        };
        let target = targets[next];
        self.focus = Some(target.node);
        self.scroll_to(snapshot, view_rows, target.rect);
        self.focus
    }

    /// The document cell under a point local to the view.
    #[must_use]
    pub fn document_point(&self, local: Point) -> CellPoint {
        CellPoint::new(
            u32::from(local.x),
            self.scroll_row.saturating_add(u32::from(local.y)),
        )
    }
}

/// Rows one wheel notch scrolls a document by.
pub const WHEEL_ROWS: i32 = 3;

/// The document input a terminal mouse event at document cell `point` stands for.
///
/// Presses, drags and releases become pointer actions of their button (a drag
/// is a move with the button held), a move without a button hovers, and wheel
/// notches scroll [`WHEEL_ROWS`] rows (or columns).
///
/// A press followed by a release on the same element clicks it, so hosts
/// forward both rather than synthesizing clicks.
#[must_use]
pub fn pointer_input(
    mouse: &bmux_tui::event::MouseEvent,
    point: CellPoint,
) -> Option<bmux_html_models::InputEvent> {
    use bmux_html_models::{InputEvent, Modifiers, PointerAction, PointerButton};
    use bmux_tui::event::{MouseButton, MouseEventKind};
    let modifiers = Modifiers {
        shift: mouse.modifiers.shift,
        ctrl: mouse.modifiers.ctrl,
        alt: mouse.modifiers.alt,
        meta: false,
    };
    let button = |button: MouseButton| match button {
        MouseButton::Left => PointerButton::Primary,
        MouseButton::Right => PointerButton::Secondary,
        MouseButton::Middle | MouseButton::Other(_) => PointerButton::Auxiliary,
    };
    let pointer = |action, pressed| InputEvent::Pointer {
        action,
        point,
        button: pressed,
        modifiers,
    };
    let wheel = |delta_cols, delta_rows| InputEvent::Wheel {
        point,
        delta_cols,
        delta_rows,
        modifiers,
    };
    Some(match mouse.kind {
        MouseEventKind::Down(pressed) => pointer(PointerAction::Down, button(pressed)),
        MouseEventKind::Up(pressed) => pointer(PointerAction::Up, button(pressed)),
        MouseEventKind::Drag(pressed) => pointer(PointerAction::Move, button(pressed)),
        MouseEventKind::Move => pointer(PointerAction::Move, PointerButton::Primary),
        MouseEventKind::ScrollUp => wheel(0, -WHEEL_ROWS),
        MouseEventKind::ScrollDown => wheel(0, WHEEL_ROWS),
        MouseEventKind::ScrollLeft => wheel(-WHEEL_ROWS, 0),
        MouseEventKind::ScrollRight => wheel(WHEEL_ROWS, 0),
    })
}

/// What a view hit region stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewHit {
    /// A link (index into the snapshot's links).
    Link(u32),
    /// A focus target.
    Focus(NodeId),
}

/// An island the host should rasterize to show it at its current size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IslandRequest {
    /// The island.
    pub id: IslandId,
    /// The pixel size of its cells.
    pub pixels: PixelSize,
}

/// A snapshot painted at a scroll position.
#[derive(Clone, Copy)]
pub struct HtmlView<'a> {
    snapshot: &'a LayoutSnapshot,
    state: &'a HtmlViewState,
    options: &'a HtmlViewOptions,
    rasters: Option<&'a BTreeMap<IslandId, RasterImage>>,
}

impl std::fmt::Debug for HtmlView<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HtmlView")
            .field("rows", &self.snapshot.rows)
            .field("state", self.state)
            .finish_non_exhaustive()
    }
}

const fn overlaps(a: &Range<u32>, b: &Range<u32>) -> bool {
    a.start < b.end && b.start < a.end
}

fn col_i32(col: u32) -> i32 {
    i32::try_from(col).unwrap_or(i32::MAX)
}

fn u32_of(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

impl<'a> HtmlView<'a> {
    /// Create a view.
    #[must_use]
    pub const fn new(
        snapshot: &'a LayoutSnapshot,
        state: &'a HtmlViewState,
        options: &'a HtmlViewOptions,
    ) -> Self {
        Self {
            snapshot,
            state,
            options,
            rasters: None,
        }
    }

    /// Supply rasterized island pixels (see [`Self::visible_islands`]).
    #[must_use]
    pub const fn with_rasters(mut self, rasters: &'a BTreeMap<IslandId, RasterImage>) -> Self {
        self.rasters = Some(rasters);
        self
    }

    /// Islands intersecting the `view_rows` rows below the scroll position,
    /// with the pixel size to rasterize each at.
    #[must_use]
    pub fn visible_islands(
        snapshot: &LayoutSnapshot,
        state: &HtmlViewState,
        view_rows: u32,
        cell_px: CellPixels,
    ) -> Vec<IslandRequest> {
        let rows = state.scroll_row..state.scroll_row.saturating_add(view_rows);
        let mut seen = BTreeSet::new();
        let mut requests = Vec::new();
        for band in snapshot.bands_in(rows.clone()) {
            for &index in &band.islands {
                let Some(island) = snapshot.islands.get(index as usize) else {
                    continue;
                };
                if island.source == IslandSource::Lazy
                    && overlaps(&island.rect.rows(), &rows)
                    && !island.rect.is_empty()
                    && seen.insert(island.id)
                {
                    requests.push(IslandRequest {
                        id: island.id,
                        pixels: PixelSize::new(
                            island.rect.width * u32::from(cell_px.width),
                            island.rect.height * u32::from(cell_px.height),
                        ),
                    });
                }
            }
        }
        requests
    }

    /// Resolve a hit region id a view with options key `key` registered.
    #[must_use]
    pub fn resolve_hit(key: &str, id: &HitId) -> Option<ViewHit> {
        let rest = id.as_str().strip_prefix(key)?.strip_prefix(':')?;
        if let Some(link) = rest.strip_prefix("link:") {
            return link.parse().ok().map(ViewHit::Link);
        }
        rest.strip_prefix("focus:")?
            .parse()
            .ok()
            .map(|node| ViewHit::Focus(NodeId(node)))
    }

    fn link_hit_id(&self, link: u32) -> HitId {
        HitId::new(format!("{}:link:{link}", self.options.key))
    }

    fn focus_hit_id(&self, node: NodeId) -> HitId {
        HitId::new(format!("{}:focus:{}", self.options.key, node.0))
    }

    fn color(&self, color: Option<Rgba>) -> Option<Color> {
        self.blended(color, false)
    }

    /// A page color as a terminal color. Colors the page left translucent
    /// over the host's background blend with the base style's background when
    /// it is a known color; otherwise faint background tints are left out
    /// rather than painted at full strength.
    fn blended(&self, color: Option<Rgba>, background: bool) -> Option<Color> {
        if self.options.colors == PageColors::Theme {
            return None;
        }
        let color = color?;
        if color.a == u8::MAX {
            return Some(Color::Rgb(color.r, color.g, color.b));
        }
        if let Some(Color::Rgb(r, g, b)) = self.options.base.bg {
            let alpha = u16::from(color.a);
            let mix = |top: u8, bottom: u8| {
                u8::try_from((u16::from(top) * alpha + u16::from(bottom) * (255 - alpha)) / 255)
                    .unwrap_or(u8::MAX)
            };
            return Some(Color::Rgb(
                mix(color.r, r),
                mix(color.g, g),
                mix(color.b, b),
            ));
        }
        (!background || color.a >= 128).then_some(Color::Rgb(color.r, color.g, color.b))
    }

    fn text_style(&self, style: &TextStyle, background: Option<Rgba>) -> Style {
        let mut out = Style::new();
        if let Some(color) = self.color(style.color) {
            out = out.fg(color);
        }
        if let Some(color) = self.blended(background, true) {
            out = out.bg(color);
        }
        for (on, modifier) in [
            (style.bold, Modifier::BOLD),
            (style.italic, Modifier::ITALIC),
            (style.underline, Modifier::UNDERLINE),
            (style.strikethrough, Modifier::CROSSED_OUT),
        ] {
            if on {
                out = out.add_modifier(modifier);
            }
        }
        out
    }

    /// The visible document rows: the caller's clip mapped through the scroll
    /// position, bounded by the layout height and the document.
    fn visible_rows(&self, cx: &PaintCx<'_, '_>, height: u64) -> Range<u32> {
        let area = cx.area();
        let top = area.y.max(0);
        let bottom =
            (area.y + i64::from(area.height)).min(i64::try_from(height).unwrap_or(i64::MAX));
        if bottom <= top {
            return 0..0;
        }
        let to_row = |local: i64| {
            u32::try_from(i64::from(self.state.scroll_row).saturating_add(local))
                .unwrap_or(u32::MAX)
        };
        let end = to_row(bottom).min(self.snapshot.rows);
        let start = to_row(top).min(end);
        start..end
    }

    fn local_y(&self, row: u32) -> i64 {
        i64::from(row) - i64::from(self.state.scroll_row)
    }

    fn local(&self, rect: CellRect) -> LocalRect {
        LocalRect::new(
            col_i32(rect.col),
            self.local_y(rect.row),
            u16::try_from(rect.width).unwrap_or(u16::MAX),
            u16::try_from(rect.height).unwrap_or(u16::MAX),
        )
    }

    /// A document rectangle intersected with `rows` and `width` as a
    /// view-local terminal rectangle.
    fn local_rect(&self, rect: CellRect, rows: &Range<u32>, width: u64) -> Option<Rect> {
        let visible = rect.intersection(&CellRect::new(
            0,
            rows.start,
            u32_of(width),
            rows.end.saturating_sub(rows.start),
        ));
        if visible.is_empty() {
            return None;
        }
        Some(Rect::new(
            u16::try_from(visible.col).ok()?,
            u16::try_from(self.local_y(visible.row)).ok()?,
            u16::try_from(visible.width).unwrap_or(u16::MAX),
            u16::try_from(visible.height).unwrap_or(u16::MAX),
        ))
    }

    fn paint_lines(
        &self,
        cx: &mut PaintCx<'_, '_>,
        canvas: &LineCanvas,
        rows: &Range<u32>,
        style: Style,
    ) {
        let mut glyph = [0u8; 4];
        for cell in canvas.cells() {
            if !rows.contains(&cell.row) {
                continue;
            }
            let mut cell_style = style;
            if let Some(color) = self.color(cell.color) {
                cell_style = cell_style.fg(color);
            }
            cx.set_cell(
                col_i32(cell.col),
                self.local_y(cell.row),
                cell.glyph.encode_utf8(&mut glyph),
                cell_style,
            );
        }
    }

    /// Paint the items of `band` that fall in `rows` (the band's visible rows).
    fn paint_band(&self, cx: &mut PaintCx<'_, '_>, band: &Band, rows: &Range<u32>, width: u64) {
        let snapshot = self.snapshot;
        let band_rect = CellRect::new(0, rows.start, u32_of(width), rows.end - rows.start);
        if self.options.colors == PageColors::Author {
            for &index in &band.boxes {
                let Some(item) = snapshot.boxes.get(index as usize) else {
                    continue;
                };
                let Some(background) = self.blended(item.style.background, true) else {
                    continue;
                };
                let mut rect = item.rect.intersection(&band_rect);
                if let Some(clip) = item.clip {
                    rect = rect.intersection(&clip);
                }
                if !rect.is_empty() {
                    cx.fill(self.local(rect), " ", Style::new().bg(background));
                }
            }
        }
        let mut canvas = LineCanvas::default();
        for &index in &band.boxes {
            if let Some(item) = snapshot.boxes.get(index as usize)
                && item.style.borders.any_visible()
            {
                canvas.add_box(item.rect, &item.style.borders, item.clip.as_ref());
            }
        }
        for &index in &band.rules {
            if let Some(rule) = snapshot.rules.get(index as usize) {
                canvas.add_rule(rule);
            }
        }
        self.paint_lines(cx, &canvas, rows, Style::new());
        for &index in &band.runs {
            if let Some(run) = snapshot.runs.get(index as usize) {
                self.paint_run(cx, run);
            }
        }
    }

    /// Paint each island touching `rows` once, over all of those rows: an island spanning
    /// several bands is one image placement, not one per band.
    fn paint_islands(&self, cx: &mut PaintCx<'_, '_>, rows: &Range<u32>, width: u64) {
        let snapshot = self.snapshot;
        let shown = CellRect::new(0, rows.start, u32_of(width), rows.end - rows.start);
        let mut painted = BTreeSet::new();
        for band in snapshot.bands_in(rows.clone()) {
            for &index in &band.islands {
                if !painted.insert(index) {
                    continue;
                }
                if let Some(island) = snapshot.islands.get(index as usize) {
                    let mut rect = island.rect.intersection(&shown);
                    if let Some(clip) = island.clip {
                        rect = rect.intersection(&clip);
                    }
                    if !rect.is_empty() {
                        self.paint_island(cx, island, rect);
                    }
                }
            }
        }
    }

    fn paint_run(&self, cx: &mut PaintCx<'_, '_>, run: &TextRun) {
        let mut style = self.text_style(&run.style, run.background);
        let focus_node = run
            .link
            .and_then(|link| self.snapshot.links.get(link as usize))
            .map_or(run.node, |region| {
                if let Some(key) = cx.link(&region.href, None) {
                    style = style.link(key);
                }
                region.node
            });
        if self.state.focus == Some(focus_node) {
            style = style.patch(self.options.focus);
        }
        let row = self.local_y(run.origin.row);
        for cluster in &run.clusters {
            if cluster.width == 0 {
                continue;
            }
            let col = run.origin.col + cluster.offset;
            if let Some(clip) = run.clip {
                // A grapheme is drawn only when all of its cells are inside the clip.
                let cells = CellRect::new(col, run.origin.row, u32::from(cluster.width), 1);
                if cells.intersection(&clip) != cells {
                    continue;
                }
            }
            cx.set_cell(col_i32(col), row, run.cluster_text(cluster), style);
        }
    }

    fn paint_island(&self, cx: &mut PaintCx<'_, '_>, island: &RasterIsland, visible: CellRect) {
        let pixels = self
            .rasters
            .filter(|_| self.options.graphics)
            .and_then(|rasters| rasters.get(&island.id));
        if let Some(image) = pixels
            && let Some(destination) =
                self.local_rect(visible, &visible.rows(), u64::from(visible.right()))
        {
            let allocation = ImageBounds {
                x: col_i32(island.rect.col),
                y: i32::try_from(self.local_y(island.rect.row)).unwrap_or(i32::MIN),
                width: u16::try_from(island.rect.width).unwrap_or(u16::MAX),
                height: u16::try_from(island.rect.height).unwrap_or(u16::MAX),
            };
            cx.push_image(ImageContribution::Present(ImagePlacement {
                key: ImageKey::new(format!("{}:island:{}", self.options.key, island.id.0)),
                payload: ImagePayload::Pixels {
                    bytes: Arc::clone(&image.rgba),
                    width: image.size.width,
                    height: image.size.height,
                    format: ImagePixelFormat::Rgba8,
                },
                destination,
                fit: ImageFit::Contain,
                allocation: Some(allocation),
                clip: destination,
                lifecycle: ImageLifecycle::Frame,
                z: 0,
            }));
            return;
        }
        self.paint_fallback(cx, island, visible);
    }

    /// Alt text, caption, or a labelled box in place of pixels.
    fn paint_fallback(&self, cx: &mut PaintCx<'_, '_>, island: &RasterIsland, visible: CellRect) {
        let rect = island.rect;
        let label = format!("[{}]", island.fallback_label());
        let style = Style::new().add_modifier(Modifier::DIM);
        if rect.width >= 4 && rect.height >= 3 {
            let edge = BorderEdge {
                line: LineStyle::Dashed,
                color: None,
            };
            let mut canvas = LineCanvas::default();
            canvas.add_box(
                rect,
                &Borders {
                    top: edge,
                    right: edge,
                    bottom: edge,
                    left: edge,
                    rounded: [false; 4],
                },
                Some(&visible),
            );
            self.paint_lines(cx, &canvas, &visible.rows(), style);
            let inner = CellRect::new(rect.col + 1, rect.row + 1, rect.width - 2, rect.height - 2);
            self.paint_label(cx, &label, inner, visible, style);
            if let Some(hint) = &self.options.fallback_hint
                && inner.height >= 2
            {
                let below = CellRect::new(inner.col, inner.row + 1, inner.width, inner.height - 1);
                self.paint_label(cx, hint, below, visible, style);
            }
        } else {
            self.paint_label(cx, &label, rect, visible, style);
        }
    }

    /// One line of generated text in `rect`'s first row, truncated with an
    /// ellipsis when it does not fit.
    fn paint_label(
        &self,
        cx: &mut PaintCx<'_, '_>,
        text: &str,
        rect: CellRect,
        visible: CellRect,
        style: Style,
    ) {
        if rect.width == 0 || rect.height == 0 || !visible.rows().contains(&rect.row) {
            return;
        }
        let available = rect.width;
        let total = u32::try_from(bmux_cell_geometry::display_width(text)).unwrap_or(u32::MAX);
        let truncated = total > available;
        let limit = if truncated { available - 1 } else { available };
        let mut col = rect.col;
        let row = self.local_y(rect.row);
        for grapheme in bmux_cell_geometry::graphemes(text) {
            let width = u32::try_from(bmux_cell_geometry::grapheme_width(grapheme)).unwrap_or(2);
            if width == 0 {
                continue;
            }
            if col + width > rect.col + limit {
                break;
            }
            if visible.contains(CellPoint::new(col, rect.row)) && col + width <= visible.right() {
                cx.set_cell(col_i32(col), row, grapheme, style);
            }
            col += width;
        }
        if truncated && visible.contains(CellPoint::new(col, rect.row)) {
            cx.set_cell(col_i32(col), row, "…", style);
        }
    }

    fn paint_interaction(&self, cx: &mut PaintCx<'_, '_>, rows: &Range<u32>, width: u64) {
        let snapshot = self.snapshot;
        let mut links = BTreeSet::new();
        for band in snapshot.bands_in(rows.clone()) {
            for &index in &band.runs {
                if let Some(link) = snapshot.runs.get(index as usize).and_then(|run| run.link) {
                    links.insert(link);
                }
            }
            for &index in &band.islands {
                if let Some(link) = snapshot
                    .islands
                    .get(index as usize)
                    .and_then(|island| island.link)
                {
                    links.insert(link);
                }
            }
        }
        for link in links {
            let Some(region) = snapshot.links.get(link as usize) else {
                continue;
            };
            for rect in &region.rects {
                if let Some(area) = self.local_rect(*rect, rows, width) {
                    cx.push_hit(HitRegion::new(self.link_hit_id(link), area).hoverable(true));
                }
            }
        }
        for (order, focusable) in snapshot.focusables.iter().enumerate() {
            if !overlaps(&focusable.rect.rows(), rows) {
                continue;
            }
            if let Some(area) = self.local_rect(focusable.rect, rows, width) {
                cx.push_hit(
                    HitRegion::new(self.focus_hit_id(focusable.node), area)
                        .pointer_events(false)
                        .focusable(true)
                        .tab_order(i32::try_from(order).unwrap_or(i32::MAX)),
                );
            }
        }
    }

    fn paint_selection(&self, cx: &mut PaintCx<'_, '_>, rows: &Range<u32>, width: u64) {
        let Some(selection) = &self.options.selection else {
            return;
        };
        let full = CellRect::new(0, rows.start, u32_of(width), rows.end - rows.start);
        let Some(area) = self.local_rect(full, rows, width) else {
            return;
        };
        let mut scope = SelectionScope::new(selection.scope.clone(), area);
        if let Some(parent) = &selection.parent {
            scope = scope.parent(parent.clone());
        }
        cx.push_selection_scope(scope);
        for band in self.snapshot.bands_in(rows.clone()) {
            for &index in &band.runs {
                let Some(run) = self.snapshot.runs.get(index as usize) else {
                    continue;
                };
                if run.kind != TextRunKind::Content || !rows.contains(&run.origin.row) {
                    continue;
                }
                let (Ok(x), Ok(y)) = (
                    u16::try_from(run.origin.col),
                    u16::try_from(self.local_y(run.origin.row)),
                ) else {
                    continue;
                };
                let cells: Arc<[SelectionCell]> = run
                    .clusters
                    .iter()
                    .filter(|cluster| cluster.width > 0)
                    .map(|cluster| {
                        let start = run.source.start as usize + cluster.text.start as usize;
                        let end = run.source.start as usize + cluster.text.end as usize;
                        SelectionCell::new(
                            u16::try_from(cluster.offset).unwrap_or(u16::MAX),
                            u16::from(cluster.width),
                            start..end,
                        )
                    })
                    .collect();
                let mut text_run = SelectionTextRun::new(
                    selection.scope.clone(),
                    format!("{}:{}", self.options.key, run.context.0),
                    Point::new(x, y),
                    u64::from(index),
                    cells,
                );
                text_run.revision = selection.revision;
                cx.push_selection_text_run(text_run);
            }
        }
    }
}

impl Component for HtmlView<'_> {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        let remaining = u64::from(self.snapshot.rows.saturating_sub(self.state.scroll_row));
        LayoutNode::leaf(
            LayoutId::new("html-view"),
            constraints.constrain(LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or(remaining),
            )),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = layout.size.width;
        if width == 0 || layout.size.height == 0 {
            return;
        }
        // Backgrounds come from the page's own boxes over the host's canvas,
        // which is already under the view. An inherited background (the base
        // style's or an enclosing host's) would repaint that canvas under
        // every text and line cell, hiding the page boxes those cells sit in.
        // Without one, unset colors keep the cell beneath (see
        // `PaintCx::set_cell`).
        let inherited = Style {
            bg: None,
            ..cx.inherited_style().patch(self.options.base)
        };
        cx.with_inherited_style(inherited, |cx| {
            if let Some(error) = &self.snapshot.error {
                let line = CellRect::new(0, self.state.scroll_row, u32_of(width), 1);
                self.paint_label(
                    cx,
                    &format!("page failed: {}", error.message),
                    line,
                    line,
                    Style::new().fg(Color::Red),
                );
                return;
            }
            let rows = self.visible_rows(cx, layout.size.height);
            if rows.is_empty() {
                return;
            }
            let clip_width = u16::try_from(width).unwrap_or(u16::MAX);
            for band in self.snapshot.bands_in(rows.clone()) {
                let start = band.rows.start.max(rows.start);
                let end = band.rows.end.min(rows.end);
                if start >= end {
                    continue;
                }
                let clip = LocalRect::new(
                    0,
                    self.local_y(start),
                    clip_width,
                    u16::try_from(end - start).unwrap_or(u16::MAX),
                );
                cx.with_child(0, 0, clip, |cx| {
                    self.paint_band(cx, band, &(start..end), width);
                });
            }
            let shown = LocalRect::new(
                0,
                self.local_y(rows.start),
                clip_width,
                u16::try_from(rows.end - rows.start).unwrap_or(u16::MAX),
            );
            cx.with_child(0, 0, shown, |cx| self.paint_islands(cx, &rows, width));
            self.paint_interaction(cx, &rows, width);
            self.paint_selection(cx, &rows, width);
        });
    }
}
