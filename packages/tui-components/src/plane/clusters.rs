//! Cluster summaries: a folded group of items drawn as one item that says how many it holds
//! and how they are doing.
//!
//! A [`ClusterSummary`] describes a fold: its name, its member count, an optional rolled-up
//! status text, the ink its stripe, point and border take (the rolled-up status colour), and
//! an optional breakdown (how many members are in each status, with each status's colour).
//! [`ClusterItems`] wraps the caller's [`PlaneItems`] and draws every item with a summary as
//! one:
//!
//! - its name gains the count (`name ×12`) on cards, pills and point labels;
//! - its tone is the summary's ink, its card border takes the tone
//!   ([`ItemEmphasis::tone_border`](super::ItemEmphasis::tone_border)) and is double, as every
//!   folded item's is ([`ItemEmphasis::folded`](super::ItemEmphasis::folded));
//! - its card interior shows the count, the status text, and the breakdown as a bar of cells
//!   in each status's colour, each status getting columns in proportion to its count (largest
//!   remainders first, at least one column for every status present while there is room).
//!
//! A summary is an ordinary item of the plane: it is placed, indexed, culled, hit tested and
//! selected as any other (its hit region is `{prefix}.item.{id}`, over the cells its card or
//! pill covers), so clicking it gives the usual
//! [`PlaneOutcome`](super::PlaneOutcome)s, and the caller maps it back to its members (an
//! arranged plane's [`fold`](super::ArrangedPlane::fold), for example) to unfold it.

use std::borrow::Cow;
use std::collections::BTreeMap;

use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::display_width;

use super::geometry::ItemId;
use super::items::{CardInterior, PlaneItem, PlaneItems, ellipsize};
use super::live::ItemContent;
use super::overview::OverviewEmphasis;
use super::styles::PlanePalette;

/// What a folded group of items shows. See the [module docs](self).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterSummary<'a> {
    /// The group's name.
    pub name: Cow<'a, str>,
    /// How many items it holds.
    pub count: usize,
    /// Its rolled-up status, in words (`"3 running"`), shown on its card.
    pub status: Option<Cow<'a, str>>,
    /// Its rolled-up status colour: the item's tone (stripe, point and border).
    pub ink: Color,
    /// How many members are in each status, with that status's colour, in the order to draw.
    pub breakdown: Vec<(usize, Color)>,
}

impl<'a> ClusterSummary<'a> {
    /// A summary of `count` items named `name`, in the default ink, without status.
    #[must_use]
    pub fn new(name: impl Into<Cow<'a, str>>, count: usize) -> Self {
        Self {
            name: name.into(),
            count,
            status: None,
            ink: Color::Default,
            breakdown: Vec::new(),
        }
    }

    /// The same summary with a rolled-up status text.
    #[must_use]
    pub fn status(mut self, status: impl Into<Cow<'a, str>>) -> Self {
        self.status = Some(status.into());
        self
    }

    /// The same summary in `ink`.
    #[must_use]
    pub const fn ink(mut self, ink: Color) -> Self {
        self.ink = ink;
        self
    }

    /// The same summary with a per-status breakdown (`(count, colour)` in drawing order).
    #[must_use]
    pub fn breakdown(mut self, breakdown: Vec<(usize, Color)>) -> Self {
        self.breakdown = breakdown;
        self
    }

    /// The name with the count: `name ×count`.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{} ×{}", self.name, self.count)
    }

    /// `item` drawn as this summary: labelled with the count, toned and bordered in the ink,
    /// folded.
    #[must_use]
    pub fn apply<'b>(&self, mut item: PlaneItem<'b>) -> PlaneItem<'b> {
        let label = self.label();
        item.expanded_label = None;
        item.point_label = Some(Cow::Owned(label.clone()));
        item.label = Cow::Owned(label);
        item.tone = self.ink;
        item.emphasis.folded = true;
        item.emphasis.tone_border = true;
        item
    }

    /// Columns of a `width`-column bar per breakdown entry: proportional to the counts, largest
    /// remainders first (ties to the earlier entry), at least one for each nonzero entry while
    /// there are columns to give.
    #[must_use]
    pub fn bar_widths(&self, width: usize) -> Vec<usize> {
        let total: usize = self.breakdown.iter().map(|(n, _)| n).sum();
        let mut widths = vec![0; self.breakdown.len()];
        if total == 0 || width == 0 {
            return widths;
        }
        let mut remainders: Vec<(usize, usize)> = Vec::with_capacity(widths.len());
        for (i, (n, _)) in self.breakdown.iter().enumerate() {
            let exact = n * width;
            widths[i] = exact / total;
            remainders.push((exact % total, i));
        }
        let mut left = width - widths.iter().sum::<usize>();
        // Every present status shows, taking from the widest when needed.
        for i in 0..widths.len() {
            if self.breakdown[i].0 > 0 && widths[i] == 0 {
                if left > 0 {
                    widths[i] = 1;
                    left -= 1;
                } else if let Some(widest) = (0..widths.len())
                    .filter(|j| widths[*j] > 1)
                    .max_by_key(|j| (widths[*j], usize::MAX - j))
                {
                    widths[widest] -= 1;
                    widths[i] = 1;
                }
            }
        }
        remainders.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        for (_, i) in remainders {
            if left == 0 {
                break;
            }
            widths[i] += 1;
            left -= 1;
        }
        widths
    }

    /// The card interior: the count, the status text, then the breakdown bar, as many as fit
    /// `interior.rows`, each within `interior.width` columns.
    #[must_use]
    pub fn lines(&self, interior: &CardInterior, style: &ClusterStyle) -> Vec<Line> {
        let width = usize::from(interior.width);
        let bg = |s: Style| s.bg(interior.background);
        let mut lines = Vec::with_capacity(3);
        let count = format!("{} items", self.count);
        lines.push(Line::from_spans(vec![Span::styled(
            ellipsize(&count, width),
            bg(style.count),
        )]));
        if let Some(status) = &self.status {
            lines.push(Line::from_spans(vec![Span::styled(
                ellipsize(status, width),
                bg(style.status.fg(self.ink)),
            )]));
        }
        if !self.breakdown.is_empty() {
            let glyph = style.bar;
            let step = display_width(glyph).max(1);
            let spans: Vec<Span> = self
                .bar_widths(width / step)
                .into_iter()
                .zip(&self.breakdown)
                .filter(|(w, _)| *w > 0)
                .map(|(w, (_, color))| Span::styled(glyph.repeat(w), bg(Style::new().fg(*color))))
                .collect();
            if !spans.is_empty() {
                lines.push(Line::from_spans(spans));
            }
        }
        lines.truncate(usize::from(interior.rows));
        lines
    }
}

/// How a summary's card interior is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClusterStyle {
    /// The count line.
    pub count: Style,
    /// The status line (its foreground becomes the summary's ink).
    pub status: Style,
    /// The breakdown bar's glyph, repeated per column (one cell wide).
    pub bar: &'static str,
}

impl ClusterStyle {
    /// The count in the palette's text colour, bold; the status plain; a bar of `▆`.
    #[must_use]
    pub const fn from_palette(palette: &PlanePalette) -> Self {
        Self {
            count: Style::new().fg(palette.text).add_modifier(Modifier::BOLD),
            status: Style::new(),
            bar: "▆",
        }
    }
}

/// A caller's items with some drawn as cluster summaries. See the [module docs](self).
#[derive(Debug, Clone, Copy)]
pub struct ClusterItems<'a, 's, I: ?Sized> {
    items: &'a I,
    clusters: &'a BTreeMap<ItemId, ClusterSummary<'s>>,
    style: ClusterStyle,
}

impl<'a, 's, I: PlaneItems + ?Sized> ClusterItems<'a, 's, I> {
    /// `items`, with those in `clusters` drawn as their summaries in `style`.
    #[must_use]
    pub const fn new(
        items: &'a I,
        clusters: &'a BTreeMap<ItemId, ClusterSummary<'s>>,
        style: ClusterStyle,
    ) -> Self {
        Self {
            items,
            clusters,
            style,
        }
    }
}

impl<I: PlaneItems + ?Sized> PlaneItems for ClusterItems<'_, '_, I> {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        let item = self.items.item(id)?;
        Some(match self.clusters.get(&id) {
            Some(summary) => summary.apply(item),
            None => item,
        })
    }

    fn card_lines(&self, id: ItemId, interior: &CardInterior) -> Vec<Line> {
        self.clusters.get(&id).map_or_else(
            || self.items.card_lines(id, interior),
            |summary| summary.lines(interior, &self.style),
        )
    }

    fn content(&self, id: ItemId) -> Option<ItemContent<'_>> {
        if self.clusters.contains_key(&id) {
            None
        } else {
            self.items.content(id)
        }
    }

    fn overview_emphasis(&self, id: ItemId) -> OverviewEmphasis {
        self.items.overview_emphasis(id)
    }

    fn overview_tone(&self, id: ItemId) -> Option<Color> {
        self.clusters
            .get(&id)
            .map_or_else(|| self.items.overview_tone(id), |summary| Some(summary.ink))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bmux_tui::buffer::Buffer;
    use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::{Point, Rect};
    use bmux_tui::paint::PaintCx;
    use bmux_tui::style::Color;

    use super::{ClusterItems, ClusterStyle, ClusterSummary};
    use crate::plane::{
        CardInterior, ItemEmphasis, ItemId, Plane, PlaneCamera, PlaneController, PlaneIndex,
        PlaneInputContext, PlaneItem, PlaneItems, PlaneOptions, PlaneOutcome, PlaneState,
        PlaneStyles, WorldRect,
    };
    use crate::theme::ComponentTheme;

    fn summary() -> ClusterSummary<'static> {
        ClusterSummary::new("shards", 12)
            .status("3 running")
            .ink(Color::Rgb(40, 160, 220))
            .breakdown(vec![
                (8, Color::Rgb(0, 200, 0)),
                (3, Color::Rgb(40, 160, 220)),
                (1, Color::Rgb(220, 0, 0)),
            ])
    }

    #[test]
    fn bars_share_columns_by_count_and_show_every_status() {
        let s = summary();
        assert_eq!(s.bar_widths(12), [8, 3, 1]);
        assert_eq!(s.bar_widths(6), [4, 1, 1]);
        assert_eq!(s.bar_widths(3), [1, 1, 1]);
        assert_eq!(s.bar_widths(2).iter().sum::<usize>(), 2);
        assert_eq!(s.bar_widths(0), [0, 0, 0]);
        let empty = ClusterSummary::new("none", 0).breakdown(vec![(0, Color::Default)]);
        assert_eq!(empty.bar_widths(5), [0]);
    }

    #[test]
    fn summaries_label_tone_and_fill_cards() {
        let s = summary();
        let item = s.apply(PlaneItem::new(
            ItemId(1),
            WorldRect::new(0.0, 0.0, 30.0, 6.0),
            "x",
        ));
        assert_eq!(item.label, "shards ×12");
        assert_eq!(item.tone, Color::Rgb(40, 160, 220));
        assert!(item.emphasis.folded && item.emphasis.tone_border);
        let interior = CardInterior {
            width: 12,
            rows: 3,
            background: Color::Rgb(9, 9, 9),
            emphasis: ItemEmphasis::default(),
        };
        let lines = s.lines(
            &interior,
            &ClusterStyle::from_palette(&PlaneStyles::default().palette),
        );
        let text: Vec<String> = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| -> &str { s.content.as_ref() })
                    .collect::<String>()
            })
            .collect();
        assert_eq!(text, ["12 items", "3 running", "▆▆▆▆▆▆▆▆▆▆▆▆"]);
        let two_rows = CardInterior {
            rows: 2,
            ..interior
        };
        assert_eq!(
            s.lines(
                &two_rows,
                &ClusterStyle::from_palette(&PlaneStyles::default().palette)
            )
            .len(),
            2
        );
    }

    #[test]
    fn a_summary_paints_and_hit_tests_as_its_item() {
        let mut items: BTreeMap<ItemId, PlaneItem<'_>> = BTreeMap::new();
        let rect = WorldRect::new(0.0, 0.0, 30.0, 6.0);
        items.insert(ItemId(7), PlaneItem::new(ItemId(7), rect, "group"));
        let index = PlaneIndex::from_items([(ItemId(7), rect)]);
        let clusters = BTreeMap::from([(ItemId(7), summary())]);
        let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
        let shown = ClusterItems::new(
            &items,
            &clusters,
            ClusterStyle::from_palette(&styles.palette),
        );
        assert_eq!(shown.item(ItemId(7)).unwrap().label, "shards ×12");
        let viewport = Rect::new(0, 0, 40, 10);
        let mut state = PlaneState::default();
        state.set_viewport(viewport);
        state.set_camera(PlaneCamera::new(15.0, 3.0, 1.0));
        let mut buffer = Buffer::empty(viewport);
        let hits: Vec<(String, Rect)> = {
            let mut frame = Frame::new(&mut buffer);
            Plane::new(&shown, &index, styles)
                .options(PlaneOptions {
                    overview: None,
                    zoom_control: None,
                    ..PlaneOptions::DEFAULT
                })
                .paint(&mut PaintCx::new(&mut frame), &mut state, viewport);
            frame
                .hits()
                .regions()
                .iter()
                .map(|r| (r.id.as_str().to_owned(), r.area))
                .collect()
        };
        let text: String = (0..viewport.height)
            .flat_map(|y| (0..viewport.width).map(move |x| (x, y)))
            .filter_map(|(x, y)| buffer.get(Point::new(x, y)))
            .map(|c| c.symbol.as_str().to_owned())
            .collect();
        assert!(text.contains("12 items") && text.contains("╔"), "{text}");
        let (_, area) = hits
            .iter()
            .find(|(id, _)| id == "plane.item.7")
            .expect("the summary registers its item's hit region");
        let mut controller = PlaneController::default();
        let context = PlaneInputContext::new(&index);
        let at = Point::new(area.x + 2, area.y + 1);
        let now = std::time::Instant::now();
        controller.handle_mouse(
            &MouseEvent::new(MouseEventKind::Down(MouseButton::Left), at),
            &mut state,
            &context,
            now,
        );
        let up = controller.handle_mouse(
            &MouseEvent::new(MouseEventKind::Up(MouseButton::Left), at),
            &mut state,
            &context,
            now,
        );
        assert!(matches!(
            up.outcome,
            PlaneOutcome::Click {
                item: ItemId(7),
                ..
            }
        ));
    }
}
