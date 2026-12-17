//! Items: what a plane draws at each detail level, and how emphasis colours them.
//!
//! A [`PlaneItem`] is a caller-described item: its stable [`ItemId`], its world rectangle, a
//! layer, its labels, a tone (the colour of its status stripe and point) and an
//! [`ItemEmphasis`] (its [`ItemRole`] relative to the selection, and whether it is hovered,
//! faded or folded). The caller supplies items through [`PlaneItems`], looked up by id, so a
//! frame only examines the items its [`PlaneIndex`](super::PlaneIndex) reports as visible.
//!
//! # Detail levels
//!
//! The item's on-screen size picks its [`DetailLevel`] through the plane's
//! [`DetailThresholds`](super::DetailThresholds):
//!
//! - **Card** (`Live`, `Reflowed`, and `Thumbnail` until pictures exist): a framed box at least
//!   4 × 3 cells, filled with its background, with a rounded border (heavy when selected,
//!   double when folded), a status stripe `▎` in its tone down the left edge inside the
//!   border, and the caller's interior lines ([`PlaneItems::card_lines`]) from the fourth
//!   column, one per row, as many as fit.
//! - **Pill** (`Label`): one row on the item's middle text row (its port line, where
//!   connectors' arrowheads point): a stripe `▎`, the name padded to the width, and a soft cap
//!   `▌`. Pills narrower than 4 cells are a bar of `▬` in the tone.
//! - **Point** (`Point`): the item's rectangle as filled sub-cell dots (at least one dot), on
//!   the raster connectors are drawn on, so the plane becomes a density map. The selected
//!   item gets a ring two dots out. Points get labels beside them
//!   ([`labels`](super::labels)).
//!
//! # Hover expansion
//!
//! The hovered item shows its whole name ([`PlaneItem::expanded_label`]): a card or pill too
//! narrow for it widens to fit (a card to the name plus 11 columns, a pill to the name plus 2),
//! never wider than the viewport, shifted left to stay inside the viewport's right edge and
//! never past its left edge.
//!
//! # Emphasis colours
//!
//! With palette `p` (see [`PlanePalette`]) and `mix(a, b, t)` blending `a` toward `b`:
//!
//! | Role | Card background | Card border | Pill background | Pill mark / name | Point |
//! | --- | --- | --- | --- | --- | --- |
//! | Selected | `mix(surface, selected, .10)` | `selected`, heavy | `selected` | `on_selected` / `on_selected`, bold | `selected` |
//! | Hovered | `mix(surface, text, .05)` | `text` | `mix(surface, text, .18)` | tone / `text` | `text` |
//! | Marked | `mix(surface, marked, .14)` | `marked` | `mix(surface, marked, .42)` | `marked` / `text` | `marked` |
//! | Upstream | `surface` | `mix(upstream, border, .45)` | `mix(surface, upstream, .18)` | tone / `text` | tone |
//! | Downstream | `surface` | `mix(downstream, border, .45)` | `mix(surface, downstream, .18)` | tone / `text` | tone |
//! | Other | `surface` | `border`, or the tone with [`ItemEmphasis::tone_border`] | `surface` | tone / `text` | tone |
//!
//! The selected pill's stripe is `on_selected`; every other stripe is the pill's mark colour
//! (a card's stripe is the tone). Faded items ([`ItemEmphasis::faded`]) blend every colour
//! toward the canvas ([`PlanePalette::fade_style`]). Points are drawn at sub-cell priority 20
//! (selected), 19 (hovered), 18 (marked) and 12 (the rest), above every connector.
//!
//! Ordinary card borders (role other, without `tone_border`) take [`PlaneCues::border`].
//!
//! ## Without blends
//!
//! Where these blends cannot happen (a [`Color::Default`] surface or canvas, as under a
//! terminal-default theme; see [`PlanePalette`]), the cues stay without colour: faded items take
//! [`PlaneCues::faded`]; a selected, hovered or marked card whose background cannot be tinted
//! takes [`PlaneCues::untinted`] on its border; and a hovered, marked, upstream or downstream
//! pill whose background cannot be tinted takes it on its name, which upstream and downstream
//! pills also draw in `upstream` and `downstream`.
//!
//! [`PlaneCues::border`]: super::PlaneCues::border
//! [`PlaneCues::faded`]: super::PlaneCues::faded
//! [`PlaneCues::untinted`]: super::PlaneCues::untinted
//!
//! Cards and pills are painted in layer order, and within a layer by role, least important
//! first (other, downstream, upstream, marked, hovered, selected), so the selection is on top.

use std::borrow::Cow;
use std::collections::BTreeMap;

use bmux_tui::geometry::Rect;
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::subcell::{SubcellInk, SubcellRaster};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::display_width;

use super::camera::DetailLevel;
use super::connectors::WorldToScreen;
use super::geometry::{ItemId, WorldRect};
use super::input::ExpandedItem;
use super::live::ItemContent;
use super::overview::OverviewEmphasis;
use super::styles::{PlanePalette, blend, tint};

/// How an item relates to the selection. Ordered from the most to the least important.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ItemRole {
    /// The selected item.
    Selected,
    /// The item under the pointer (when not selected).
    Hovered,
    /// A marked item (part of a multi-selection).
    Marked,
    /// Upstream of the selection.
    Upstream,
    /// Downstream of the selection.
    Downstream,
    /// Anything else.
    #[default]
    Other,
}

impl ItemRole {
    /// The overview emphasis of an item with this role.
    #[must_use]
    pub const fn overview_emphasis(self) -> OverviewEmphasis {
        match self {
            Self::Selected => OverviewEmphasis::Selected,
            Self::Marked => OverviewEmphasis::Marked,
            Self::Upstream | Self::Downstream => OverviewEmphasis::Related,
            Self::Hovered | Self::Other => OverviewEmphasis::Normal,
        }
    }
}

/// How an item stands out: its role and its flags.
// The flags are independent facts the caller sets, not states of one machine.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ItemEmphasis {
    /// Its relation to the selection.
    pub role: ItemRole,
    /// Under the pointer: it shows its whole name (see the [module docs](self#hover-expansion)).
    /// A selected item can be hovered too.
    pub hovered: bool,
    /// Drawn faded toward the canvas (for example outside a traced lineage).
    pub faded: bool,
    /// Stands for several items (a folded zone): its card has a double border.
    pub folded: bool,
    /// An ordinary card's border takes the item's tone instead of the border colour (an item
    /// whose state should show at a glance, such as a running one).
    pub tone_border: bool,
}

impl ItemEmphasis {
    /// Emphasis with `role` and no flags.
    #[must_use]
    pub const fn new(role: ItemRole) -> Self {
        Self {
            role,
            hovered: false,
            faded: false,
            folded: false,
            tone_border: false,
        }
    }
}

/// An item as the plane draws it. See the [module docs](self).
#[derive(Debug, Clone, PartialEq)]
pub struct PlaneItem<'a> {
    /// Its identity.
    pub id: ItemId,
    /// Its rectangle in world coordinates (as indexed).
    pub rect: WorldRect,
    /// Cards and pills of lower layers are painted first.
    pub layer: i32,
    /// The name shown on cards and pills.
    pub label: Cow<'a, str>,
    /// The whole name shown while hovered; `None` shows [`Self::label`].
    pub expanded_label: Option<Cow<'a, str>>,
    /// The label beside the item's point; `None` shows [`Self::label`].
    pub point_label: Option<Cow<'a, str>>,
    /// The colour of its status stripe, pill mark and point.
    pub tone: Color,
    /// How it stands out.
    pub emphasis: ItemEmphasis,
    /// How connected it is (connectors in and out): better connected points are labelled
    /// first.
    pub degree: usize,
}

impl<'a> PlaneItem<'a> {
    /// An item `id` at `rect` named `label`, in the default tone, without emphasis.
    #[must_use]
    pub fn new(id: ItemId, rect: WorldRect, label: impl Into<Cow<'a, str>>) -> Self {
        Self {
            id,
            rect,
            layer: 0,
            label: label.into(),
            expanded_label: None,
            point_label: None,
            tone: Color::Default,
            emphasis: ItemEmphasis::default(),
            degree: 0,
        }
    }

    /// The name cards and pills show: the expanded label while hovered, else the label.
    #[must_use]
    pub fn name(&self) -> &str {
        if self.emphasis.hovered {
            self.expanded_label.as_deref().unwrap_or(&self.label)
        } else {
            &self.label
        }
    }
}

/// The interior of a card, as [`PlaneItems::card_lines`] receives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardInterior {
    /// Columns available to each line.
    pub width: u16,
    /// Rows available (lines past these are not drawn).
    pub rows: u16,
    /// The card's background: give spans this background so the card stays one colour.
    pub background: Color,
    /// The item's emphasis: fade content styles with [`PlanePalette::fade_style`] when faded,
    /// so they fade on a canvas whose colours do not blend too.
    pub emphasis: ItemEmphasis,
}

/// The caller's items, looked up by id.
pub trait PlaneItems {
    /// The item `id`, or `None` when the caller does not know it (then it is not drawn).
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>>;

    /// The lines inside `id`'s card, most important first (rows past [`CardInterior::rows`]
    /// are dropped). The default has none: a card is its frame and stripe.
    fn card_lines(&self, id: ItemId, interior: &CardInterior) -> Vec<Line> {
        let _ = (id, interior);
        Vec::new()
    }

    /// The live content of `id`: a component (or a paint closure) the plane paints inside the
    /// item at full detail, with the smart detail ladder of [`live`](super::live). `None` (the
    /// default) draws the item as a card, pill or point.
    ///
    /// Called for every visible item each frame, and again for the item an event is routed to
    /// ([`LiveInput::route`](super::live::LiveInput::route)), so build content cheaply from
    /// borrowed caller state, as a virtual list's item source does.
    fn content(&self, id: ItemId) -> Option<ItemContent<'_>> {
        let _ = id;
        None
    }

    /// How the overview draws `id`: by default its role's
    /// [`ItemRole::overview_emphasis`] ([`OverviewEmphasis::Normal`] when the caller does not
    /// know it). The overview asks for every item each frame it is shown, so a caller with many
    /// items answers this without building the whole item.
    fn overview_emphasis(&self, id: ItemId) -> OverviewEmphasis {
        self.item(id)
            .map(|item| item.emphasis.role.overview_emphasis())
            .unwrap_or_default()
    }

    /// The colour a shaded overview ([`Plane::overview_shading`](super::Plane::overview_shading))
    /// blends `id`'s pixels toward: by default its tone. Asked for every item each frame a
    /// shaded overview is shown (and never for a dotted one), so a caller with many items
    /// answers this without building the whole item.
    fn overview_tone(&self, id: ItemId) -> Option<Color> {
        self.item(id).map(|item| item.tone)
    }
}

impl PlaneItems for BTreeMap<ItemId, PlaneItem<'_>> {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        self.get(&id).cloned()
    }
}

/// Where an [`ItemPainter`] reports what it drew: the cells each item covers (where its hit
/// region belongs) and the items it drew wider than their world rectangles.
pub trait ItemSink {
    /// `id` was drawn over `rect`, its cells inside the viewport, covering whatever was drawn
    /// there before (register its hit region here).
    fn drawn(&mut self, cx: &mut PaintCx<'_, '_>, id: ItemId, rect: Rect);

    /// `item` was drawn wider than its world rectangle (the hovered card or pill widened to its
    /// whole name), over `item.rect` inside the viewport; reported before the item's
    /// [`Self::drawn`], which covers the same cells.
    fn expanded(&mut self, item: ExpandedItem);
}

/// The plane's own [`ItemSink`], registering `{prefix}.item.{id}` hit regions.
///
/// Every drawn item registers that id with [`HitRole::Action`] over its cells, a widened item
/// over its widened cells (unless hit regions are off, as while the plane is dragged), and the
/// sink keeps every item's cells in paint order (for telling which live content a later item
/// covers) and the items a pointer must test before the index ([`Self::expanded`]).
#[derive(Debug, Clone, Default)]
pub struct ItemHits<'a> {
    prefix: &'a str,
    hits: bool,
    /// The items a hit test must try before the index, in paint order (the last one containing
    /// a cell is on top there): every item drawn wider than its world rectangle, and every item
    /// drawn after one of these over some of its cells, each with all the cells it was drawn
    /// over. Empty when nothing was widened. Give it to
    /// [`PlaneInputContext::expanded`](super::PlaneInputContext::expanded).
    pub expanded: Vec<ExpandedItem>,
    /// The cells of every item drawn so far, in paint order.
    pub painted: Vec<Rect>,
}

impl<'a> ItemHits<'a> {
    /// A sink registering hit ids under `prefix` when `hits` is on.
    #[must_use]
    pub const fn new(prefix: &'a str, hits: bool) -> Self {
        Self {
            prefix,
            hits,
            expanded: Vec::new(),
            painted: Vec::new(),
        }
    }

    /// Return this sink keeping painted cells in `painted` (cleared first), reusing its storage.
    #[must_use]
    pub fn with_painted(mut self, mut painted: Vec<Rect>) -> Self {
        painted.clear();
        self.painted = painted;
        self
    }
}

impl ItemSink for ItemHits<'_> {
    fn drawn(&mut self, cx: &mut PaintCx<'_, '_>, id: ItemId, rect: Rect) {
        self.painted.push(rect);
        if self.hits {
            cx.push_hit(
                HitRegion::new(format!("{}.item.{}", self.prefix, id.0), rect)
                    .role(HitRole::Action),
            );
        }
        // Drawn over an item tested before the index: on top there, so tested after it.
        if self
            .expanded
            .iter()
            .any(|e| e.id != id && !e.rect.intersection(rect).is_empty())
        {
            self.expanded.push(ExpandedItem::new(id, rect));
        }
    }

    fn expanded(&mut self, item: ExpandedItem) {
        self.expanded.push(item);
    }
}

/// Paints items as cards, pills and points through a projection, in a plane's look (see the
/// [module docs](self)); what it draws is reported to an [`ItemSink`].
#[derive(Debug, Clone, Copy)]
pub struct ItemPainter<'a, P: WorldToScreen + ?Sized> {
    /// World to screen.
    pub projection: &'a P,
    /// The colours.
    pub palette: &'a PlanePalette,
    /// The viewport: hover expansion keeps items inside it, and reported cells are clipped to it.
    pub viewport: Rect,
}

impl<'a, P: WorldToScreen + ?Sized> ItemPainter<'a, P> {
    /// A painter projecting through `projection` into `viewport` in `palette`.
    #[must_use]
    pub const fn new(projection: &'a P, palette: &'a PlanePalette, viewport: Rect) -> Self {
        Self {
            projection,
            palette,
            viewport,
        }
    }
}

impl<P: WorldToScreen + ?Sized> ItemPainter<'_, P> {
    fn fade(&self, style: Style, emphasis: ItemEmphasis) -> Style {
        self.palette.fade_style(style, emphasis.faded)
    }

    /// An item's columns `x0..x0 + w`, widened to `needed` when it is hovered, kept inside the
    /// viewport.
    fn span(&self, item: &PlaneItem<'_>, x0: i32, w: i32, needed: i32) -> (i32, i32) {
        if !item.emphasis.hovered || needed <= w {
            return (x0, w);
        }
        let v = self.viewport;
        let (left, right) = (i32::from(v.x), i32::from(v.right()));
        let w = needed.min(right - left);
        (x0.min(right - w).max(left), w)
    }

    /// The cells `from..to` (corners in screen cells) inside the viewport, or `None` when none
    /// are.
    fn visible_cells(&self, from: (i64, i64), to: (i64, i64)) -> Option<Rect> {
        let rect = ScreenRect {
            x: from.0,
            y: from.1,
            width: to.0 - from.0,
            height: to.1 - from.1,
        }
        .visible(self.viewport);
        (!rect.is_empty()).then_some(rect)
    }

    /// Report that `id` was drawn widened over `x0..x0 + w`, rows `y0..y1`.
    fn note_expanded<S: ItemSink + ?Sized>(
        &self,
        sink: &mut S,
        id: ItemId,
        (x0, w): (i64, i64),
        (y0, y1): (i64, i64),
    ) {
        if let Some(rect) = self.visible_cells((x0, y0), (x0 + w, y1)) {
            sink.expanded(ExpandedItem::new(id, rect));
        }
    }

    /// Report a drawn item's cells, clipped to the viewport (where its hit region goes).
    fn pointer<S: ItemSink + ?Sized>(
        &self,
        cx: &mut PaintCx<'_, '_>,
        sink: &mut S,
        id: ItemId,
        from: (i64, i64),
        to: (i64, i64),
    ) {
        if let Some(rect) = self.visible_cells(from, to) {
            sink.drawn(cx, id, rect);
        }
    }

    /// A card's background, border colour and border cue (see the [module docs](self)).
    fn card_colours(&self, item: &PlaneItem<'_>) -> (Color, Color, Modifier) {
        let p = self.palette;
        let e = item.emphasis;
        let tinted = match e.role {
            ItemRole::Selected => tint(p.surface, p.selected, 0.10),
            ItemRole::Hovered => tint(p.surface, p.text, 0.05),
            ItemRole::Marked => tint(p.surface, p.marked, 0.14),
            _ => Some(p.surface),
        };
        let bg = tinted.unwrap_or(p.surface);
        let (border, mut border_cue) = match e.role {
            ItemRole::Selected => (p.selected, Modifier::EMPTY),
            ItemRole::Hovered => (p.text, Modifier::EMPTY),
            ItemRole::Marked => (p.marked, Modifier::EMPTY),
            ItemRole::Upstream => (blend(p.upstream, p.border, 0.45), Modifier::EMPTY),
            ItemRole::Downstream => (blend(p.downstream, p.border, 0.45), Modifier::EMPTY),
            ItemRole::Other if e.tone_border => (item.tone, Modifier::EMPTY),
            ItemRole::Other => (p.border, p.cues.border),
        };
        if tinted.is_none() {
            border_cue = border_cue.union(p.cues.untinted);
        }
        (bg, border, border_cue)
    }

    /// The columns and rows of screen cells `[x0, x1) x [y0, y1)` inside the viewport (either
    /// range empty when they do not meet it).
    fn visible(
        &self,
        x0: i64,
        y0: i64,
        x1: i64,
        y1: i64,
    ) -> (std::ops::Range<i64>, std::ops::Range<i64>) {
        let v = self.viewport;
        let span = |from: i64, to: i64, lo: u16, hi: u16| {
            let start = from.max(i64::from(lo));
            start..to.min(i64::from(hi)).max(start)
        };
        (span(x0, x1, v.x, v.right()), span(y0, y1, v.y, v.bottom()))
    }

    /// The cells `item`'s world rectangle covers on screen (edges rounded to cell boundaries).
    pub(crate) fn screen_rect(&self, item: &PlaneItem<'_>) -> ScreenRect {
        card_cells(self.projection, &item.rect)
    }

    /// The row a pill of `item` is drawn on, as a screen rectangle one row tall (at least one
    /// column wide).
    pub(crate) fn pill_row(&self, item: &PlaneItem<'_>) -> ScreenRect {
        pill_cells(self.projection, &item.rect)
    }

    /// Report `item` drawn over `rect`.
    pub(crate) fn pointer_over<S: ItemSink + ?Sized>(
        &self,
        cx: &mut PaintCx<'_, '_>,
        sink: &mut S,
        item: &PlaneItem<'_>,
        rect: ScreenRect,
    ) {
        self.pointer(
            cx,
            sink,
            item.id,
            (rect.x, rect.y),
            (rect.x + rect.width, rect.y + rect.height),
        );
    }

    /// Paint the frame of an item with live content and return its content rectangle, its
    /// background and, framed, the style its interior was filled with, or `None` when the item
    /// is too small for any content (see [`live`](super::live#frames)). Unframed content fills
    /// the whole item, over whatever is under it.
    // Geometry reads best with short names: x0/y0/x1/y1, w/h.
    #[allow(clippy::many_single_char_names)]
    pub(crate) fn frame<S: ItemSink + ?Sized>(
        &self,
        cx: &mut PaintCx<'_, '_>,
        sink: &mut S,
        item: &PlaneItem<'_>,
        framed: bool,
        focused: bool,
    ) -> Option<(ScreenRect, Color, Option<Style>)> {
        let r = self.screen_rect(item);
        let p = self.palette;
        let e = item.emphasis;
        let inset = i64::from(framed);
        if r.width - 2 * inset < 1 || r.height - 2 * inset < 1 {
            return None;
        }
        self.pointer_over(cx, sink, item, r);
        let (bg, border, border_cue) = self.card_colours(item);
        if !framed {
            return Some((r, bg, None));
        }
        let (x0, y0) = (screen_i32(r.x), r.y);
        let (x1, y1) = (screen_i32(r.x + r.width), r.y + r.height);
        let w = x1 - x0;
        let style_bg = self.fade(Style::new().bg(bg), e);
        let bg = style_bg.bg.unwrap_or(bg);
        // Only the cells in the viewport are touched, so an item magnified far past the screen
        // costs what is visible of it.
        let (columns, rows) = self.visible(i64::from(x0), y0, i64::from(x1), y1);
        if !columns.is_empty() {
            let left = screen_i32(columns.start);
            let width = u16::try_from(columns.end - columns.start).unwrap_or(u16::MAX);
            for y in rows {
                cx.replace_blanks(left, y, width, style_bg);
            }
        }
        let border = if focused { p.selected } else { border };
        let line = self
            .fade(Style::new().fg(border), e)
            .bg(bg)
            .add_modifier(border_cue);
        let (h_, v_, tl, tr, bl, br) = if focused || e.role == ItemRole::Selected {
            ("━", "┃", "┏", "┓", "┗", "┛")
        } else if e.folded {
            ("═", "║", "╔", "╗", "╚", "╝")
        } else {
            ("─", "│", "╭", "╮", "╰", "╯")
        };
        let (edge_columns, edge_rows) =
            self.visible(i64::from(x0) + 1, y0 + 1, i64::from(x1) - 1, y1 - 1);
        for x in edge_columns.map(screen_i32) {
            cx.set_cell(x, y0, h_, line);
            cx.set_cell(x, y1 - 1, h_, line);
        }
        for y in edge_rows {
            cx.set_cell(x0, y, v_, line);
            cx.set_cell(x1 - 1, y, v_, line);
        }
        cx.set_cell(x0, y0, tl, line);
        cx.set_cell(x1 - 1, y0, tr, line);
        cx.set_cell(x0, y1 - 1, bl, line);
        cx.set_cell(x1 - 1, y1 - 1, br, line);
        // The title in the top border: a mark in the item's tone, then its name.
        let room = usize::try_from(w - 4).unwrap_or(0);
        if room >= 3 {
            let mut title = self.fade(Style::new().fg(p.text), e).bg(bg);
            if focused || e.role == ItemRole::Selected {
                title = title.add_modifier(Modifier::BOLD);
            }
            let name = ellipsize(item.name(), room - 3);
            let spans = vec![
                Span::styled(" ", title),
                Span::styled("●", self.fade(Style::new().fg(item.tone), e).bg(bg)),
                Span::styled(format!(" {name} "), title),
            ];
            let width = u16::try_from(display_width(&name) + 4).unwrap_or(0);
            cx.write_line(
                LocalRect::new(x0 + 1, y0, width, 1),
                &Line::from_spans(spans),
            );
        }
        Some((
            ScreenRect {
                x: r.x + 1,
                y: r.y + 1,
                width: r.width - 2,
                height: r.height - 2,
            },
            bg,
            Some(style_bg),
        ))
    }

    /// Paint `item` as a card (when it covers at least 4 x 3 cells); `lines` produces its
    /// interior. Its cells, and its widened cells when hovered, are reported to `sink`.
    // Geometry reads best with short names: x0/y0/x1/y1, w/h.
    #[allow(clippy::many_single_char_names)]
    pub fn card<S: ItemSink + ?Sized>(
        &self,
        cx: &mut PaintCx<'_, '_>,
        sink: &mut S,
        item: &PlaneItem<'_>,
        lines: impl FnOnce(&CardInterior) -> Vec<Line>,
    ) {
        let n = item.rect;
        let e = item.emphasis;
        let (sx, sy) = self.projection.to_screen(n.x, n.y);
        let (ex, ey) = self.projection.to_screen(n.x + n.width, n.y + n.height);
        let (x0, y0, x1, y1) = (cell(sx), cell(sy), cell(ex), cell(ey));
        let (w, h) = (x1 - x0, y1 - y0);
        if w < 4 || h < 3 {
            return;
        }
        // A hovered card grows to fit its whole name (with its marks).
        let (x0, x1, w) = {
            let (x0i, wi) = (screen_i32(x0), screen_i32(w));
            let needed = i32::try_from(display_width(item.name())).unwrap_or(i32::MAX - 12) + 11;
            let (x0w, ww) = self.span(item, x0i, wi, needed);
            if ww > wi {
                self.note_expanded(sink, item.id, (i64::from(x0w), i64::from(ww)), (y0, y1));
            }
            (i64::from(x0w), i64::from(x0w + ww), i64::from(ww))
        };
        self.pointer(cx, sink, item.id, (x0, y0), (x1, y1));
        let (bg, border, border_cue) = self.card_colours(item);
        let (x0i, x1i) = (screen_i32(x0), screen_i32(x1));
        let style_bg = self.fade(Style::new().bg(bg), e);
        let bg = style_bg.bg.unwrap_or(bg);
        // Only the cells in the viewport are touched, so a card magnified far past the screen
        // costs what is visible of it.
        let (columns, rows) = self.visible(x0, y0, x1, y1);
        if !columns.is_empty() {
            let left = screen_i32(columns.start);
            let width = u16::try_from(columns.end - columns.start).unwrap_or(u16::MAX);
            for y in rows {
                cx.fill(LocalRect::new(left, y, width, 1), " ", style_bg);
            }
        }
        let line = self
            .fade(Style::new().fg(border), e)
            .bg(bg)
            .add_modifier(border_cue);
        let (h_, v_, tl, tr, bl, br) = if e.role == ItemRole::Selected {
            ("━", "┃", "┏", "┓", "┗", "┛")
        } else if e.folded {
            // Folded items read as "more inside".
            ("═", "║", "╔", "╗", "╚", "╝")
        } else {
            ("─", "│", "╭", "╮", "╰", "╯")
        };
        let (edge_columns, edge_rows) = self.visible(x0 + 1, y0 + 1, x1 - 1, y1 - 1);
        for x in edge_columns.map(screen_i32) {
            cx.set_cell(x, y0, h_, line);
            cx.set_cell(x, y1 - 1, h_, line);
        }
        for y in edge_rows.clone() {
            cx.set_cell(x0i, y, v_, line);
            cx.set_cell(x1i - 1, y, v_, line);
        }
        cx.set_cell(x0i, y0, tl, line);
        cx.set_cell(x1i - 1, y0, tr, line);
        cx.set_cell(x0i, y1 - 1, bl, line);
        cx.set_cell(x1i - 1, y1 - 1, br, line);
        // A status stripe down the left edge inside the border.
        let stripe = self.fade(Style::new().fg(item.tone), e).bg(bg);
        for y in edge_rows {
            cx.set_cell(x0i + 1, y, "▎", stripe);
        }
        let inner_w = u16::try_from((w - 5).max(1)).unwrap_or(u16::MAX);
        let rows = u16::try_from(h - 2).unwrap_or(u16::MAX);
        let interior = CardInterior {
            width: inner_w,
            rows,
            background: bg,
            emphasis: e,
        };
        for (r, l) in lines(&interior).iter().take(usize::from(rows)).enumerate() {
            let y = y0 + 1 + i64::try_from(r).unwrap_or(0);
            cx.write_line(LocalRect::new(x0i + 3, y, inner_w, 1), l);
        }
    }

    /// Paint `item` as a one-row pill on its middle text row. Its cells, and its widened cells
    /// when hovered, are reported to `sink`.
    // Geometry reads best with short names: x0/x1/y, w.
    #[allow(clippy::many_single_char_names)]
    pub fn pill<S: ItemSink + ?Sized>(
        &self,
        cx: &mut PaintCx<'_, '_>,
        sink: &mut S,
        item: &PlaneItem<'_>,
    ) {
        let n = item.rect;
        let p = self.palette;
        let e = item.emphasis;
        let (sx, sy) = self.projection.to_screen(n.x, n.y + n.height / 2.0);
        let (ex, _) = self.projection.to_screen(n.x + n.width, n.y);
        let (x0, x1, y) = (screen_i32(cell(sx)), screen_i32(cell(ex)), floor_cell(sy));
        let w = (x1 - x0).max(1);
        // A hovered pill of four or more columns grows to fit its whole name.
        let (x0w, ww) = if w < 4 {
            (x0, w)
        } else {
            self.span(
                item,
                x0,
                w,
                i32::try_from(display_width(item.name())).unwrap_or(i32::MAX - 2) + 2,
            )
        };
        if ww > w {
            self.note_expanded(sink, item.id, (i64::from(x0w), i64::from(ww)), (y, y + 1));
        }
        self.pointer(
            cx,
            sink,
            item.id,
            (i64::from(x0w), y),
            (i64::from(x0w + ww), y + 1),
        );
        let tone = item.tone;
        let (tinted, fg, name_fg) = match e.role {
            ItemRole::Selected => (Some(p.selected), p.on_selected, p.on_selected),
            ItemRole::Hovered => (tint(p.surface, p.text, 0.18), tone, p.text),
            ItemRole::Marked => (tint(p.surface, p.marked, 0.42), p.marked, p.text),
            ItemRole::Upstream => (tint(p.surface, p.upstream, 0.18), tone, p.text),
            ItemRole::Downstream => (tint(p.surface, p.downstream, 0.18), tone, p.text),
            ItemRole::Other => (Some(p.surface), tone, p.text),
        };
        // Without a tint, the name carries the role: in its colour when it has one.
        let (bg, name_fg, name_cue) = match (tinted, e.role) {
            (Some(bg), _) => (bg, name_fg, Modifier::EMPTY),
            (None, ItemRole::Upstream) => (p.surface, p.upstream, p.cues.untinted),
            (None, ItemRole::Downstream) => (p.surface, p.downstream, p.cues.untinted),
            (None, _) => (p.surface, name_fg, p.cues.untinted),
        };
        let fg_style = self.fade(Style::new().fg(fg), e);
        if w < 4 {
            for x in x0..x0 + w {
                cx.set_cell(x, y, "▬", fg_style);
            }
            return;
        }
        let bg_style = self.fade(Style::new().bg(bg), e);
        let faded_bg = bg_style.bg.unwrap_or(bg);
        let name = item.name();
        let (x0, w) = (x0w, ww);
        // A status stripe on the left, the name, and a soft cap on the right.
        let stripe = if e.role == ItemRole::Selected {
            self.fade(Style::new().fg(p.on_selected), e)
        } else {
            fg_style
        };
        cx.replace_cell(x0, y, "▎", stripe.bg(faded_bg));
        cx.set_cell(x0 + w - 1, y, "▌", self.fade(Style::new().fg(bg), e));
        let text_w = usize::try_from(w - 2).unwrap_or(0);
        let mut name_style = self
            .fade(Style::new().fg(name_fg), e)
            .bg(faded_bg)
            .add_modifier(bg_style.modifiers)
            .add_modifier(name_cue);
        if e.role == ItemRole::Selected {
            name_style = name_style.add_modifier(Modifier::BOLD);
        }
        cx.write_line(
            LocalRect::new(x0 + 1, y, u16::try_from(text_w).unwrap_or(0), 1),
            &Line::from_spans(vec![Span::styled(
                pad(&ellipsize(name, text_w), text_w),
                name_style,
            )]),
        );
    }

    /// Draw `item` as a point on `raster`, whose top-left cell is at screen `origin` (points
    /// register no hit region: hit test them with
    /// [`PlaneState::item_at`](super::PlaneState::item_at)).
    pub fn point(&self, raster: &mut SubcellRaster, origin: (u16, u16), item: &PlaneItem<'_>) {
        let n = item.rect;
        let p = self.palette;
        let e = item.emphasis;
        let (across, down) = raster.mode().dots_per_cell();
        let (across, down) = (f64::from(across), f64::from(down));
        let (sx, sy) = self.projection.to_screen(n.x, n.y);
        let (ex, ey) = self.projection.to_screen(n.x + n.width, n.y + n.height);
        let (ox, oy) = (f64::from(origin.0), f64::from(origin.1));
        let (px0, py0, px1, py1) = (
            floor_cell((sx - ox) * across),
            floor_cell((sy - oy) * down),
            floor_cell((ex - ox) * across),
            floor_cell((ey - oy) * down),
        );
        let (priority, style) = match e.role {
            ItemRole::Selected => (20, Style::new().fg(p.selected)),
            ItemRole::Hovered => (19, Style::new().fg(p.text)),
            ItemRole::Marked => (18, Style::new().fg(p.marked)),
            _ => (12, self.fade(Style::new().fg(item.tone), e)),
        };
        let ink = SubcellInk::new(style).priority(priority);
        let (px1, py1) = (px1.max(px0 + 1), py1.max(py0 + 1));
        raster.fill_rect(px0, py0, px1, py1, ink);
        if e.role == ItemRole::Selected {
            // A ring so the selection stands out in a dense map.
            for d in [-2, -1, px1 - px0, px1 - px0 + 1] {
                raster.fill_rect(px0 + d, py0 - 1, px0 + d + 1, py1 + 1, ink);
            }
            raster.fill_rect(px0 - 2, py0 - 2, px1 + 2, py0 - 1, ink);
            raster.fill_rect(px0 - 2, py1 + 1, px1 + 2, py1 + 2, ink);
        }
    }
}

/// The cells a card of world rectangle `n` covers on screen (edges rounded to cell
/// boundaries).
pub(crate) fn card_cells<P: WorldToScreen + ?Sized>(projection: &P, n: &WorldRect) -> ScreenRect {
    let (sx, sy) = projection.to_screen(n.x, n.y);
    let (ex, ey) = projection.to_screen(n.x + n.width, n.y + n.height);
    let (x0, y0) = (cell(sx), cell(sy));
    ScreenRect {
        x: x0,
        y: y0,
        width: cell(ex) - x0,
        height: cell(ey) - y0,
    }
}

/// The row a pill of world rectangle `n` is drawn on, one row tall (at least one column wide).
pub(crate) fn pill_cells<P: WorldToScreen + ?Sized>(projection: &P, n: &WorldRect) -> ScreenRect {
    let (sx, sy) = projection.to_screen(n.x, n.y + n.height / 2.0);
    let (ex, _) = projection.to_screen(n.x + n.width, n.y);
    let (x0, x1) = (cell(sx), cell(ex));
    ScreenRect {
        x: x0,
        y: floor_cell(sy),
        width: (x1 - x0).max(1),
        height: 1,
    }
}

/// A rectangle of screen cells that may lie partly or wholly off the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ScreenRect {
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}

impl ScreenRect {
    /// Its size, saturating to the paint context's cell counts (empty when negative).
    pub fn size(self) -> bmux_tui::geometry::Size {
        let clamp = |v: i64| u16::try_from(v.max(0)).unwrap_or(u16::MAX);
        bmux_tui::geometry::Size::new(clamp(self.width), clamp(self.height))
    }

    /// The part of it inside `clip`, as terminal cells (empty when none is).
    pub fn visible(self, clip: Rect) -> Rect {
        let left = self.x.max(i64::from(clip.x));
        let top = self.y.max(i64::from(clip.y));
        let right = (self.x + self.width).min(i64::from(clip.right()));
        let bottom = (self.y + self.height).min(i64::from(clip.bottom()));
        match (
            u16::try_from(left),
            u16::try_from(top),
            u16::try_from(right - left),
            u16::try_from(bottom - top),
        ) {
            (Ok(x), Ok(y), Ok(w), Ok(h)) if w > 0 && h > 0 => Rect::new(x, y, w, h),
            _ => Rect::default(),
        }
    }
}

/// Whether `level` is drawn as a card (thumbnails are cards until pictures exist).
pub(crate) const fn is_card(level: DetailLevel) -> bool {
    matches!(
        level,
        DetailLevel::Live | DetailLevel::Reflowed | DetailLevel::Thumbnail
    )
}

/// Round to the nearest cell boundary (half up).
pub(crate) const fn cell(v: f64) -> i64 {
    floor_cell(v + 0.5)
}

/// The cell holding screen coordinate `v`.
pub(crate) const fn floor_cell(v: f64) -> i64 {
    // `as` saturates far-off coordinates, which painting then clips.
    #[allow(clippy::cast_possible_truncation)]
    let cell = v.floor() as i64;
    cell
}

/// A screen coordinate as the paint context's column type, saturating.
pub(crate) fn screen_i32(v: i64) -> i32 {
    i32::try_from(v).unwrap_or(if v < 0 { i32::MIN } else { i32::MAX })
}

/// Truncate `text` to `width` columns, ending in `…` when cut (character by character).
#[must_use]
pub(crate) fn ellipsize(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = display_width(c.encode_utf8(&mut [0u8; 4]));
        if used + w > width - 1 {
            break;
        }
        used += w;
        out.push(c);
    }
    out.push('…');
    out
}

/// [`ellipsize`] `text` to `width` and pad it with spaces to exactly `width` columns.
#[must_use]
pub(crate) fn pad(text: &str, width: usize) -> String {
    let cut = ellipsize(text, width);
    let fill = width.saturating_sub(display_width(&cut));
    format!("{cut}{}", " ".repeat(fill))
}
