//! The cell projection: a display list snapped onto the terminal cell grid as a
//! [`LayoutSnapshot`].
//!
//! Boxes snap to cells (borders take one cell; thin filled boxes become lines; table cell
//! borders become [`Rule`]s that join into one grid), text is split into grapheme clusters
//! with cell widths, controls and islands land in their content boxes, and links, focus
//! targets and anchors take the painted geometry.

use std::collections::{BTreeMap, BTreeSet};

use bmux_html_models::{
    Anchor, BorderEdge, Borders, CellPoint, CellRect, ComputedStyle, FocusRole, Focusable,
    LayoutBox, LayoutSnapshot, LineStyle, LinkRegion, NodeId, RasterIsland, Rule, RuleAxis,
    TextCluster, TextRun, TextRunKind, TextStyle,
};
use bmux_layout::geom::Rect;
use bmux_layout::snap::{CellSize, SnappedFragment, snap_rect, snap_to_cells};
use bmux_layout::tree::FragmentTree;

use crate::list::{
    BoxItem, BoxRole, ControlItem, ControlText, DisplayItem, DisplayList, IslandItem, TextItem,
};

/// The projected snapshot and the cell rectangles of every painted node (for hit tests and
/// node rectangles).
#[derive(Debug, Clone, Default)]
pub struct Projected {
    /// The snapshot (without viewport, title, extent or bands).
    pub snapshot: LayoutSnapshot,
    /// Node rectangles in paint order.
    pub rects: Vec<(NodeId, CellRect)>,
}

fn to_cells(rect: bmux_layout::snap::CellRect) -> CellRect {
    let col = rect.col.max(0);
    let row = rect.row.max(0);
    let right = rect.col_end().max(col);
    let bottom = rect.row_end().max(row);
    #[allow(clippy::cast_sign_loss)]
    // Clamped to non-negative values first.
    let cells = CellRect::new(
        col as u32,
        row as u32,
        (right - col) as u32,
        (bottom - row) as u32,
    );
    cells
}

/// Project `list` (built from `tree`) onto cells of `cell` CSS px.
#[must_use]
pub fn project(list: &DisplayList, tree: &FragmentTree, cell: CellSize) -> Projected {
    let snapped = snap_to_cells(tree, cell);
    let mut projector = Projector {
        list,
        link_map: vec![None; list.links.len()],
        snapped: &snapped,
        cell,
        snapshot: LayoutSnapshot::default(),
        rects: Vec::new(),
        anchored: BTreeSet::new(),
        gridded: BTreeSet::new(),
        tables: Vec::new(),
        ellipsized: BTreeMap::new(),
    };
    for item in &list.items {
        match item {
            DisplayItem::Box(item) => projector.element(item),
            DisplayItem::Text(item) => projector.text(item),
            DisplayItem::Control(item) => projector.control(item),
            DisplayItem::Island(item) => projector.island(item),
            // The host draws focus itself; authored outlines take no cells.
            DisplayItem::Outline(_) => {}
        }
    }
    projector.finish();
    Projected {
        snapshot: projector.snapshot,
        rects: projector.rects,
    }
}

struct Projector<'a> {
    list: &'a DisplayList,
    /// Snapshot link indices of the list's links, created as painted geometry uses them.
    link_map: Vec<Option<u32>>,
    snapped: &'a [SnappedFragment],
    cell: CellSize,
    snapshot: LayoutSnapshot,
    rects: Vec<(NodeId, CellRect)>,
    anchored: BTreeSet<NodeId>,
    /// Tables whose cells drew grid lines.
    gridded: BTreeSet<NodeId>,
    /// Tables in paint order with their border rect, clip and borders.
    tables: Vec<(NodeId, CellRect, Option<CellRect>, Borders)>,
    /// Clipping blocks that end clipped lines in an ellipsis: their clip and runs.
    ellipsized: BTreeMap<NodeId, (CellRect, Vec<usize>)>,
}

impl Projector<'_> {
    /// The snapshot link of a list link, created on first use.
    fn link(&mut self, link: Option<u32>) -> Option<u32> {
        let index = link? as usize;
        if let Some(mapped) = self.link_map.get(index).copied().flatten() {
            return Some(mapped);
        }
        let source = self.list.links.get(index)?;
        self.snapshot.links.push(LinkRegion {
            node: source.node,
            href: source.href.clone(),
            rects: Vec::new(),
        });
        let mapped = u32::try_from(self.snapshot.links.len() - 1).ok()?;
        self.link_map[index] = Some(mapped);
        Some(mapped)
    }

    /// Whether a snapped rectangle lies entirely left of or above the canvas.
    const fn off_canvas(rect: bmux_layout::snap::CellRect) -> bool {
        rect.col_end() <= 0 || rect.row_end() <= 0
    }

    fn cells(&self, rect: Rect) -> CellRect {
        to_cells(snap_rect(rect, self.cell))
    }

    fn clip(&self, fragment: usize) -> Option<CellRect> {
        self.snapped
            .get(fragment)
            .and_then(|s| s.clip)
            .map(to_cells)
    }

    fn element(&mut self, item: &BoxItem) {
        // Boxes entirely off the canvas (left of or above it) are not painted.
        let snapped = snap_rect(item.rect, self.cell);
        if snapped.col_end() <= 0 || snapped.row_end() <= 0 {
            return;
        }
        let rect = self.cells(item.rect);
        let clip = self.clip(item.fragment);
        let node = item.node;
        let real = !item.generated;
        let hidden = !item.visible;
        if real {
            self.rects.push((node, rect));
            if let Some(name) = &item.anchor
                && self.anchored.insert(node)
            {
                self.snapshot.anchors.push(Anchor {
                    name: name.clone(),
                    node,
                    rect,
                });
            }
            if let Some((role, tab_index)) = item.focus {
                self.snapshot.focusables.push(Focusable {
                    node,
                    rect,
                    role,
                    tab_index,
                });
            }
        }
        let computed = item.style;
        match item.role {
            BoxRole::Table { borders } if real && !hidden => {
                self.tables.push((node, rect, clip, borders));
            }
            BoxRole::TableCell { table } => {
                let before = self.snapshot.rules.len();
                self.cell_rules(rect, &computed.borders, item.border_widths, clip);
                if self.snapshot.rules.len() > before
                    && let Some(table) = table
                {
                    self.gridded.insert(table);
                }
                if computed.background.is_some() && !hidden {
                    self.push_box(
                        node,
                        rect,
                        ComputedStyle {
                            borders: Borders::default(),
                            ..computed
                        },
                        clip,
                    );
                }
                return;
            }
            _ => {}
        }
        if hidden || (computed.background.is_none() && !computed.borders.any_visible()) {
            return;
        }
        let mut computed = computed;
        // Only edges that occupy layout space are drawn.
        let [top, right, bottom, left] = item.border_widths;
        if top <= 0.0 {
            computed.borders.top = BorderEdge::default();
        }
        if right <= 0.0 {
            computed.borders.right = BorderEdge::default();
        }
        if bottom <= 0.0 {
            computed.borders.bottom = BorderEdge::default();
        }
        if left <= 0.0 {
            computed.borders.left = BorderEdge::default();
        }
        let bar = item
            .bar
            .and_then(|heavy| bar_line(rect, &computed, heavy))
            .or_else(|| self.thin_bar(item.rect, &computed, rect));
        if let Some((line_rect, borders)) = bar {
            let line = ComputedStyle {
                background: None,
                borders,
                ..computed
            };
            self.push_box(node, line_rect, line, clip);
        } else if computed.background.is_some() || computed.borders.any_visible() {
            let rect = self.legend_row(item, rect).map_or(rect, |row| {
                CellRect::new(rect.col, row, rect.width, rect.bottom() - row)
            });
            self.push_box(node, rect, computed, clip);
        }
    }

    fn push_box(
        &mut self,
        node: NodeId,
        rect: CellRect,
        style: ComputedStyle,
        clip: Option<CellRect>,
    ) {
        self.snapshot.boxes.push(LayoutBox {
            node,
            rect,
            style,
            clip,
        });
    }

    /// A table cell's border as rules: the cell grid joins where rules touch, and cells drop
    /// the border they share with a previous neighbour.
    fn cell_rules(
        &mut self,
        rect: CellRect,
        borders: &Borders,
        widths: [f32; 4],
        clip: Option<CellRect>,
    ) {
        if rect.is_empty() {
            return;
        }
        let [top, right, bottom, left] = widths;
        for (axis, col, row, length, edge, width) in [
            (
                RuleAxis::Horizontal,
                rect.col,
                rect.row,
                rect.width,
                borders.top,
                top,
            ),
            (
                RuleAxis::Horizontal,
                rect.col,
                rect.bottom() - 1,
                rect.width,
                borders.bottom,
                bottom,
            ),
            (
                RuleAxis::Vertical,
                rect.col,
                rect.row,
                rect.height,
                borders.left,
                left,
            ),
            (
                RuleAxis::Vertical,
                rect.right() - 1,
                rect.row,
                rect.height,
                borders.right,
                right,
            ),
        ] {
            if edge.is_visible() && width > 0.0 {
                self.snapshot.rules.push(Rule {
                    axis,
                    start: CellPoint::new(col, row),
                    length,
                    edge,
                    clip,
                });
            }
        }
    }

    /// A borderless filled box thinner than half a cell (a divider, a progress bar) as a
    /// line in its colour: heavy from 3px, along its longer side.
    fn thin_bar(
        &self,
        px: Rect,
        style: &ComputedStyle,
        rect: CellRect,
    ) -> Option<(CellRect, Borders)> {
        let color = style.background?;
        if style.borders.any_visible() {
            return None;
        }
        let edge = |thickness: f32| BorderEdge {
            line: if thickness >= 3.0 {
                LineStyle::Heavy
            } else {
                LineStyle::Solid
            },
            color: Some(color),
        };
        let (cw, ch) = (self.cell.width, self.cell.height);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Non-negative document positions in cells.
        let floor = |value: f32| value.floor().max(0.0) as u32;
        if px.height > 0.0 && px.height < ch / 2.0 && rect.width > 0 {
            let row = floor((px.y + px.height / 2.0) / ch);
            return Some((
                CellRect::new(rect.col, row, rect.width, 1),
                Borders {
                    top: edge(px.height),
                    ..Borders::default()
                },
            ));
        }
        if px.width > 0.0 && px.width < cw / 2.0 && rect.height > 0 {
            let col = floor((px.x + px.width / 2.0) / cw);
            return Some((
                CellRect::new(col, rect.row, 1, rect.height),
                Borders {
                    left: edge(px.width),
                    ..Borders::default()
                },
            ));
        }
        None
    }

    /// The row a fieldset's top edge moves down to so it runs through its legend.
    fn legend_row(&self, item: &BoxItem, rect: CellRect) -> Option<u32> {
        let legend = item.legend?;
        let row = to_cells(self.snapped.get(legend)?.rect).row;
        (row > rect.row && row + 1 < rect.bottom()).then_some(row)
    }

    #[allow(clippy::too_many_lines)]
    // Cluster iteration, skipping and run splitting share their state.
    fn text(&mut self, item: &TextItem) {
        let Some(row) = self.snapped.get(item.fragment).and_then(|s| s.text_row) else {
            return;
        };
        // Text above the canvas is not painted (off-screen positioned content).
        let Ok(row) = u32::try_from(row) else {
            return;
        };
        let clip = self.clip(item.fragment);
        let context = self.cells(item.context_content);
        let (content_right, context_left) = (context.right(), context.col);
        let cw = self.cell.width;
        #[allow(clippy::cast_possible_truncation)]
        // A document position in columns (negative left of the canvas).
        let start_col = (item.rect.x / cw).round() as i64;
        let slice = item.as_str();
        let mut clusters: Vec<(usize, &str)> = Vec::new();
        let mut offset = 0;
        for grapheme in bmux_cell_geometry::graphemes(slice) {
            clusters.push((offset, grapheme));
            offset += grapheme.len();
        }
        if item.rtl {
            clusters.reverse();
        }
        let mut col = start_col;
        let mut pending: Option<Pending> = None;
        let mut runs: Vec<Pending> = Vec::new();
        for (byte, grapheme) in clusters {
            let source = item.range.start + byte..item.range.start + byte + grapheme.len();
            if grapheme == "\t" {
                let tab = 8 - (col - i64::from(context_left)).rem_euclid(8);
                if let Some(run) = pending.take() {
                    runs.push(run);
                }
                col += tab;
                continue;
            }
            let space = grapheme == " " || grapheme == "\u{a0}";
            let skip = grapheme.is_empty()
                || grapheme == "\n"
                || grapheme == "\r\n"
                || grapheme == "\u{FFFC}"
                || grapheme == "\u{AD}"
                || (space && col >= i64::from(content_right))
                // Clusters left of the canvas are not painted.
                || col < 0;
            let width = u8::try_from(bmux_cell_geometry::display_width(grapheme)).unwrap_or(2);
            if skip {
                if let Some(run) = pending.take() {
                    runs.push(run);
                }
                if !(grapheme == "\u{AD}" || grapheme == "\n") {
                    col += i64::from(width);
                }
                continue;
            }
            let start = u32::try_from(col).unwrap_or(u32::MAX);
            let run = pending.get_or_insert_with(|| Pending::new(start));
            run.push(grapheme, width, source);
            col += i64::from(width);
        }
        if let Some(run) = pending.take() {
            runs.push(run);
        }
        let link = if runs.is_empty() {
            None
        } else {
            self.link(item.link)
        };
        for run in runs {
            let text_run = TextRun {
                node: item.node,
                context: item.context,
                origin: CellPoint::new(run.col, row),
                text: run.text,
                clusters: run.clusters,
                source: if item.marker {
                    0..0
                } else {
                    run.source_start..run.source_end
                },
                style: item.style,
                background: item.background,
                link,
                kind: if item.marker {
                    TextRunKind::Marker
                } else {
                    TextRunKind::Content
                },
                clip,
            };
            let rect = text_run.rect();
            if item.marker {
                self.snapshot.runs.push(text_run);
                continue;
            }
            if let Some(link) = link
                && let Some(region) = self.snapshot.links.get_mut(link as usize)
            {
                push_clipped(&mut region.rects, rect, clip);
                let node = region.node;
                if !self.snapshot.focusables.iter().any(|f| f.node == node) {
                    self.snapshot.focusables.push(Focusable {
                        node,
                        rect,
                        role: FocusRole::Link,
                        tab_index: 0,
                    });
                }
            }
            for (node, name) in &item.anchors {
                if self.anchored.insert(*node) {
                    self.snapshot.anchors.push(Anchor {
                        name: name.clone(),
                        node: *node,
                        rect,
                    });
                }
            }
            self.rects.push((item.node, rect));
            let run_index = self.snapshot.runs.len();
            self.snapshot.runs.push(text_run);
            if let Some(padding) = item.ellipsis {
                let padding = self.cells(padding);
                let clip = clip.map_or(padding, |clip| clip.intersection(&padding));
                self.ellipsized
                    .entry(item.context)
                    .or_insert_with(|| (clip, Vec::new()))
                    .1
                    .push(run_index);
            }
        }
    }

    /// A form control's (or placeholder's) generated text, cut to its content box.
    fn control(&mut self, item: &ControlItem) {
        if Self::off_canvas(snap_rect(item.rect, self.cell)) {
            return;
        }
        let clip = self.clip(item.fragment);
        let rect = self.cells(item.rect);
        let (text, content) = match &item.text {
            ControlText::Blank => (
                " ".repeat(rect.width as usize),
                CellRect::new(rect.col, rect.row, rect.width, 1),
            ),
            ControlText::Range(fraction) => (slider(*fraction, rect.width), rect),
            ControlText::Text(text) => (text.clone(), rect),
        };
        let style = if matches!(item.text, ControlText::Blank) {
            TextStyle::default()
        } else {
            item.style
        };
        let mut run = Pending::new(content.col);
        let mut offset = 0usize;
        for grapheme in bmux_cell_geometry::graphemes(&text) {
            let width = u8::try_from(bmux_cell_geometry::grapheme_width(grapheme)).unwrap_or(2);
            if run.width + u32::from(width) > content.width.max(1) {
                break;
            }
            run.push(grapheme, width, offset..offset + grapheme.len());
            offset += grapheme.len();
        }
        if run.clusters.is_empty() {
            return;
        }
        self.snapshot.runs.push(TextRun {
            node: item.node,
            context: item.node,
            origin: CellPoint::new(run.col, content.row),
            text: run.text,
            clusters: run.clusters,
            source: 0..0,
            style,
            background: None,
            link: None,
            kind: TextRunKind::Control,
            clip,
        });
    }

    fn island(&mut self, item: &IslandItem) {
        if Self::off_canvas(snap_rect(item.rect, self.cell)) {
            return;
        }
        let rect = self.cells(item.rect);
        let clip = self.clip(item.fragment);
        let link = self.link(item.link);
        if let Some(link) = link
            && let Some(region) = self.snapshot.links.get_mut(link as usize)
        {
            push_clipped(&mut region.rects, rect, clip);
        }
        self.snapshot.islands.push(RasterIsland {
            id: item.island,
            node: item.node,
            rect,
            kind: item.kind,
            alt: item.alt.clone(),
            caption: item.caption.clone(),
            intrinsic: item.intrinsic,
            source: item.source.clone(),
            link,
            clip,
        });
    }

    fn finish(&mut self) {
        // A table's own border takes no space: it is drawn on the cell grid's outer edges,
        // where it joins the cells' lines, and only with a grid.
        for (table, rect, clip, borders) in std::mem::take(&mut self.tables) {
            if self.gridded.contains(&table) {
                self.cell_rules(rect, &borders, [1.0; 4], clip);
            }
        }
        for (_, (clip, runs)) in std::mem::take(&mut self.ellipsized) {
            ellipsize(&mut self.snapshot.runs, &runs, clip);
        }
    }
}

/// Add a link's hit rectangle: only its part inside the clip, so a link a scroll container
/// clips does not catch clicks outside it.
fn push_clipped(rects: &mut Vec<CellRect>, rect: CellRect, clip: Option<CellRect>) {
    let rect = clip.map_or(rect, |clip| rect.intersection(&clip));
    if !rect.is_empty() {
        rects.push(rect);
    }
}

/// A range slider `width` cells wide with its thumb at `fraction` of the track.
#[must_use]
pub fn slider(fraction: f64, width: u32) -> String {
    if width == 0 {
        return String::new();
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    // The fraction is within 0..=1, so the column is within the track.
    let thumb = (fraction.clamp(0.0, 1.0) * f64::from(width - 1)).round() as u32;
    (0..width)
        .map(|col| match col.cmp(&thumb) {
            std::cmp::Ordering::Less => '━',
            std::cmp::Ordering::Equal => '●',
            std::cmp::Ordering::Greater => '─',
        })
        .collect()
}

/// A bar (a thin filled box given one row) as a line across its row.
fn bar_line(rect: CellRect, style: &ComputedStyle, heavy: bool) -> Option<(CellRect, Borders)> {
    if rect.is_empty() {
        return None;
    }
    let edge = BorderEdge {
        line: if heavy {
            LineStyle::Heavy
        } else {
            LineStyle::Solid
        },
        color: style.background,
    };
    Some((
        CellRect::new(rect.col, rect.row, rect.width, 1),
        Borders {
            top: edge,
            ..Borders::default()
        },
    ))
}

/// End each row of `runs` that crosses the right edge of `clip` with an ellipsis in its last
/// visible cell.
fn ellipsize(all: &mut [TextRun], runs: &[usize], clip: CellRect) {
    let right = clip.right();
    let rows: BTreeSet<u32> = runs
        .iter()
        .map(|&index| &all[index])
        .filter(|run| run.origin.col + run.width() > right)
        .map(|run| run.origin.row)
        .collect();
    for row in rows {
        let cut = right.saturating_sub(1);
        for &index in runs {
            let run = &mut all[index];
            if run.origin.row != row || run.origin.col + run.width() <= cut {
                continue;
            }
            let keep = run
                .clusters
                .iter()
                .take_while(|cluster| {
                    run.origin.col + cluster.offset + u32::from(cluster.width) <= cut
                })
                .count();
            run.clusters.truncate(keep);
            let end = run.clusters.last().map_or(0, |cluster| cluster.text.end);
            run.text.truncate(end as usize);
            if run.origin.col <= cut {
                let start = u32::try_from(run.text.len()).unwrap_or(u32::MAX);
                run.text.push('…');
                run.clusters.push(TextCluster {
                    offset: cut - run.origin.col,
                    width: 1,
                    text: start..start + 3,
                });
                break;
            }
        }
    }
}

/// A run being collected, one cluster at a time.
struct Pending {
    col: u32,
    width: u32,
    text: String,
    clusters: Vec<TextCluster>,
    source_start: u32,
    source_end: u32,
}

impl Pending {
    const fn new(col: u32) -> Self {
        Self {
            col,
            width: 0,
            text: String::new(),
            clusters: Vec::new(),
            source_start: u32::MAX,
            source_end: 0,
        }
    }

    fn push(&mut self, text: &str, width: u8, source: std::ops::Range<usize>) {
        let start = u32::try_from(self.text.len()).unwrap_or(u32::MAX);
        self.text.push_str(text);
        let end = u32::try_from(self.text.len()).unwrap_or(u32::MAX);
        self.clusters.push(TextCluster {
            offset: self.width,
            width,
            text: start..end,
        });
        self.width += u32::from(width);
        self.source_start = self
            .source_start
            .min(u32::try_from(source.start).unwrap_or(u32::MAX));
        self.source_end = self
            .source_end
            .max(u32::try_from(source.end).unwrap_or(u32::MAX));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slider_places_the_thumb() {
        assert_eq!(slider(0.0, 5), "●────");
        assert_eq!(slider(1.0, 5), "━━━━●");
        assert_eq!(slider(0.5, 5), "━━●──");
        assert_eq!(slider(0.5, 0), "");
    }
}
