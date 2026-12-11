//! Label placement: labels that never cover each other, nor what is already legible.
//!
//! An [`Occupancy`] grid over the viewport records which cells carry something legible: items
//! (blocked with [`Occupancy::block`]) and placed labels. A label [`Occupancy::claim`]s its
//! cells before it is drawn, under a [`Claim`] that says what it may cover; a successful claim
//! also takes one cell of margin on each side, so neighbouring labels never touch. Zone labels
//! ([`zones`](super::zones)) and point labels share one grid per frame: zone labels first.
//!
//! # Point labels
//!
//! [`LabelPolicy`] places labels beside items drawn as points, most important first: by role
//! (selected, hovered, marked, upstream, downstream, other), then by degree (better connected
//! first), then index order. Ordinary items are labelled only from
//! [`LabelPolicy::other_min_zoom`] and at most [`LabelPolicy::max_other`] of them; emphasised
//! items always try. A label is the item's point label cut to [`LabelPolicy::max_chars`]
//! columns, drawn as a space and the text one cell right of the item. The hovered item's label
//! is its whole name (cut to the viewport less [`LabelPolicy::expanded_margin`]); it covers
//! anything in its way ([`Claim::Force`]) and, at the viewport's right edge, moves left of
//! the item (or as far right as fits). Other labels take only free cells ([`Claim::Free`])
//! and are skipped when they do not fit.
//!
//! | Role | Label style |
//! | --- | --- |
//! | Selected | `on_selected` on `selected`, bold |
//! | Hovered | `text` on `surface` |
//! | Marked | `marked`, bold |
//! | Upstream, Downstream | `text` |
//! | Other | `muted` with [`PlaneCues::muted`], faded when the item is ([`PlanePalette::fade_style`]) |
//!
//! [`PlaneCues::muted`]: super::PlaneCues::muted

use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::display_width;

use super::connectors::WorldToScreen;
use super::items::{ItemRole, PlaneItem, ellipsize, floor_cell};
use super::styles::PlanePalette;

/// A cell covered by an item.
const ITEM: u8 = 1;
/// A cell covered by a label (or its margin).
const LABEL: u8 = 2;

/// What a label may cover when it claims cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Claim {
    /// Only free cells.
    Free,
    /// Free cells or items (titles over a dense map), never other labels.
    OverItems,
    /// Anything (the hovered item's label).
    Force,
}

/// Which cells of an area already carry something legible. See the [module docs](self).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occupancy {
    origin: (i64, i64),
    width: usize,
    height: usize,
    /// 0 free, [`ITEM`] or [`LABEL`].
    taken: Vec<u8>,
}

impl Occupancy {
    /// A free grid over `area` (screen cells).
    #[must_use]
    pub fn new(area: Rect) -> Self {
        let (width, height) = (usize::from(area.width), usize::from(area.height));
        Self {
            origin: (i64::from(area.x), i64::from(area.y)),
            width,
            height,
            taken: vec![0; width * height],
        }
    }

    /// Make this a free grid over `area`, keeping its storage (a grid reused frame after frame
    /// allocates only when it grows).
    pub fn reset(&mut self, area: Rect) {
        let (width, height) = (usize::from(area.width), usize::from(area.height));
        self.origin = (i64::from(area.x), i64::from(area.y));
        self.width = width;
        self.height = height;
        self.taken.clear();
        self.taken.resize(width * height, 0);
    }

    /// Mark the screen rectangle `x0..x1 × y0..y1` (fractional cells, widened outward to whole
    /// cells) as covered by an item.
    pub fn block(&mut self, x0: f64, y0: f64, x1: f64, y1: f64) {
        let (x0, y0, x1, y1) = (
            floor_cell(x0) - self.origin.0,
            floor_cell(y0) - self.origin.1,
            ceil_cell(x1) - self.origin.0,
            ceil_cell(y1) - self.origin.1,
        );
        let (w, h) = (self.width_i64(), self.height_i64());
        for y in y0.max(0)..y1.min(h) {
            for x in x0.max(0)..x1.min(w) {
                let i = self.index(x, y);
                self.taken[i] = ITEM;
            }
        }
    }

    /// Claim `len` cells at `(x, y)` relative to the area's top-left cell, plus a one-cell
    /// margin on each side. Fails, claiming nothing, when the cells are not all on the area or
    /// one of them is covered by something `claim` may not cover.
    pub fn claim(&mut self, x: i64, y: i64, len: usize, claim: Claim) -> bool {
        let (width, height) = (self.width_i64(), self.height_i64());
        let len = i64::try_from(len).unwrap_or(i64::MAX);
        if y < 0 || y >= height || x < 0 || x.saturating_add(len) > width {
            return false;
        }
        let blocked = |t: u8| match claim {
            Claim::Free => t != 0,
            Claim::OverItems => t == LABEL,
            Claim::Force => false,
        };
        if (x..x + len).any(|column| blocked(self.taken[self.index(column, y)])) {
            return false;
        }
        for column in (x - 1).max(0)..(x + len + 1).min(width) {
            let index = self.index(column, y);
            self.taken[index] = LABEL;
        }
        true
    }

    /// Whether cell `(x, y)` (relative to the area) is free.
    #[must_use]
    pub fn is_free(&self, x: i64, y: i64) -> bool {
        x >= 0
            && y >= 0
            && x < self.width_i64()
            && y < self.height_i64()
            && self.taken[self.index(x, y)] == 0
    }

    fn width_i64(&self) -> i64 {
        i64::try_from(self.width).unwrap_or(i64::MAX)
    }

    fn height_i64(&self) -> i64 {
        i64::try_from(self.height).unwrap_or(i64::MAX)
    }

    /// The index of in-bounds cell `(x, y)`.
    fn index(&self, x: i64, y: i64) -> usize {
        usize::try_from(y).unwrap_or(0) * self.width + usize::try_from(x).unwrap_or(0)
    }
}

/// When and how point labels are placed. See the [module docs](self#point-labels).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabelPolicy {
    /// Smallest zoom at which ordinary (role [`ItemRole::Other`]) items are labelled.
    pub other_min_zoom: f64,
    /// Most ordinary items labelled (emphasised items count toward it but are never cut).
    pub max_other: usize,
    /// Longest label, in columns, before it is cut with `…`.
    pub max_chars: usize,
    /// The hovered item's whole name is cut to the viewport's width less this.
    pub expanded_margin: u16,
}

impl LabelPolicy {
    /// From zoom 0.06, at most 80 ordinary labels of up to 28 columns (bdag's).
    pub const DEFAULT: Self = Self {
        other_min_zoom: 0.06,
        max_other: 80,
        max_chars: 28,
        expanded_margin: 3,
    };

    /// Label `items` (drawn as points, in index order) in `area`, claiming cells of
    /// `occupancy` (which covers `area`), and paint the labels.
    // Each argument is a distinct input of the frame.
    #[allow(clippy::too_many_arguments)]
    pub fn place<P: WorldToScreen + ?Sized>(
        &self,
        cx: &mut PaintCx<'_, '_>,
        area: Rect,
        projection: &P,
        zoom: f64,
        items: &[PlaneItem<'_>],
        palette: &PlanePalette,
        occupancy: &mut Occupancy,
    ) {
        let mut scratch = LabelScratch::default();
        let frame = LabelFrame {
            area,
            zoom,
            palette,
        };
        self.place_by(
            cx,
            &frame,
            projection,
            items.len(),
            |k| &items[k],
            occupancy,
            &mut scratch,
        );
    }

    /// [`Self::place`] for `count` items (drawn as points, in index order) that `item` lends by
    /// position, so a caller labels items it holds in its own records without collecting them,
    /// reusing `scratch` frame after frame.
    // Each argument is a distinct input of the frame.
    #[allow(clippy::too_many_arguments)]
    pub fn place_by<'i, 'p, P: WorldToScreen + ?Sized>(
        &self,
        cx: &mut PaintCx<'_, '_>,
        frame: &LabelFrame<'_>,
        projection: &P,
        count: usize,
        item: impl Fn(usize) -> &'p PlaneItem<'i>,
        occupancy: &mut Occupancy,
        scratch: &mut LabelScratch,
    ) where
        'i: 'p,
    {
        let LabelFrame {
            area,
            zoom,
            palette,
        } = *frame;
        // (role, degree, position) packed most significant first into one key: role in the top
        // byte (its discriminant, which follows its order: asserted below), then the degree
        // inverted (better connected first), then the position.
        let candidates = &mut scratch.candidates;
        candidates.clear();
        for k in 0..count {
            let entry = item(k);
            let role = entry.emphasis.role;
            if role == ItemRole::Other && zoom < self.other_min_zoom {
                continue;
            }
            candidates.push((
                (u128::from(role as u8) << 120)
                    | (u128::from(u64::MAX - u64::try_from(entry.degree).unwrap_or(u64::MAX))
                        << 56)
                    | u128::from(u64::try_from(k).unwrap_or(u64::MAX) & ((1 << 56) - 1)),
                role,
                k,
            ));
        }
        candidates.sort_unstable_by_key(|(key, _, _)| *key);
        let mut placed = 0;
        for &(_, role, k) in candidates.iter() {
            if placed >= self.max_other && role == ItemRole::Other {
                break;
            }
            let item = item(k);
            let n = item.rect;
            let (sx, _) = projection.to_screen(n.x, n.y);
            let (ex, cy) = projection.to_screen(n.x + n.width, n.y + n.height / 2.0);
            let expands = item.emphasis.hovered;
            let text = if expands {
                ellipsize(
                    item.name(),
                    usize::from(area.width.saturating_sub(self.expanded_margin)),
                )
            } else {
                ellipsize(
                    item.point_label.as_deref().unwrap_or(&item.label),
                    self.max_chars,
                )
            };
            let len = display_width(&text) + 1;
            let (right_of, left_of, ly) = (
                ceil_cell(ex) - i64::from(area.x),
                floor_cell(sx) - i64::from(area.x),
                floor_cell(cy) - i64::from(area.y),
            );
            // One cell right of the item; the hovered item's label always shows, left of the
            // item (or as far right as fits) at the area's right edge.
            let (room, len_i) = (
                i64::from(area.width),
                i64::try_from(len + 1).unwrap_or(i64::MAX),
            );
            let lx = if expands && right_of + len_i > room {
                if left_of - len_i >= 0 {
                    left_of - len_i
                } else {
                    (room - len_i).max(0)
                }
            } else {
                right_of
            };
            let claim = if expands { Claim::Force } else { Claim::Free };
            if !occupancy.claim(lx, ly, len + 1, claim) {
                continue;
            }
            placed += 1;
            let style = match role {
                ItemRole::Selected => Style::new()
                    .fg(palette.on_selected)
                    .bg(palette.selected)
                    .add_modifier(Modifier::BOLD),
                ItemRole::Hovered => Style::new().fg(palette.text).bg(palette.surface),
                ItemRole::Marked => Style::new().fg(palette.marked).add_modifier(Modifier::BOLD),
                ItemRole::Upstream | ItemRole::Downstream => Style::new().fg(palette.text),
                ItemRole::Other => palette.fade_style(
                    Style::new()
                        .fg(palette.muted)
                        .add_modifier(palette.cues.muted),
                    item.emphasis.faded,
                ),
            };
            // Claimed, so on the area.
            let x = i64::from(area.x) + lx;
            let y = i64::from(area.y) + ly;
            put_str(cx, x, y, len + 1, &format!(" {text}"), style);
        }
    }
}

// `LabelPolicy::place_by` sorts candidates by `role as u8` in place of the derived order of
// `ItemRole`: every role, in declaration (and so `Ord`) order, has a larger discriminant than
// the one before. The match makes adding a role fail to compile until it is listed here.
const _: () = {
    const fn next(role: ItemRole) -> Option<ItemRole> {
        match role {
            ItemRole::Selected => Some(ItemRole::Hovered),
            ItemRole::Hovered => Some(ItemRole::Marked),
            ItemRole::Marked => Some(ItemRole::Upstream),
            ItemRole::Upstream => Some(ItemRole::Downstream),
            ItemRole::Downstream => Some(ItemRole::Other),
            ItemRole::Other => None,
        }
    }
    let mut role = ItemRole::Selected;
    while let Some(after) = next(role) {
        assert!((role as u8) < (after as u8));
        role = after;
    }
};

/// What [`LabelPolicy::place_by`] labels in: the area (screen cells), the zoom and the colours.
#[derive(Debug, Clone, Copy)]
pub struct LabelFrame<'a> {
    /// The area labels must lie in.
    pub area: Rect,
    /// The camera's zoom (ordinary items are labelled from [`LabelPolicy::other_min_zoom`]).
    pub zoom: f64,
    /// The colours.
    pub palette: &'a PlanePalette,
}

/// Buffers [`LabelPolicy::place_by`] reuses frame after frame.
#[derive(Debug, Clone, Default)]
pub struct LabelScratch {
    candidates: Vec<(u128, ItemRole, usize)>,
}

impl Default for LabelPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Write `text` in `style` at screen `(x, y)`, clipped to `width` columns.
pub(crate) fn put_str(
    cx: &mut PaintCx<'_, '_>,
    x: i64,
    y: i64,
    width: usize,
    text: &str,
    style: Style,
) {
    let width = u16::try_from(width).unwrap_or(u16::MAX);
    if width > 0 {
        cx.write_line(
            LocalRect::new(super::items::screen_i32(x), y, width, 1),
            &Line::from_spans(vec![Span::styled(text.to_owned(), style)]),
        );
    }
}

/// The smallest cell boundary at or after screen coordinate `v`.
pub(crate) const fn ceil_cell(v: f64) -> i64 {
    // `as` saturates far-off coordinates, which painting then clips.
    #[allow(clippy::cast_possible_truncation)]
    let cell = v.ceil() as i64;
    cell
}
