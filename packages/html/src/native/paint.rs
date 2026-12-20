//! Painting: the cell projection of the snapped fragment tree into a [`LayoutSnapshot`].
//!
//! Fragments are visited in CSS paint order (stacking contexts, Appendix E). Element boxes
//! become [`LayoutBox`]es with their backgrounds and borders (table cell borders become
//! [`Rule`]s that join into one grid), text fragments become [`TextRun`]s with their
//! styles, links and grapheme clusters, replaced elements become raster islands or control
//! text, and links, focus targets and anchors are collected from the same geometry.

use std::collections::{BTreeMap, BTreeSet};

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::Visibility as CssVisibility;
use bmux_css::properties::values::{Display, DisplayInternal};
use bmux_dom::NodeId as Id;
use bmux_layout::fragment::FragmentKind;
use bmux_layout::geom::Rect;
use bmux_layout::snap::{CellSize, SnappedFragment, snap_rect};
use bmux_layout::tree::{FlatFragment, FragmentTree};

use super::dom::{NativeDom, ext};
use super::images::{Images, Loaded};
use super::style::{self as conv, Generated, NodeStyle, Styles, split_key};
use crate::assets::AssetLoader;
use crate::models::{
    Anchor, BorderEdge, Borders, CellPoint, CellRect, ComputedStyle, FocusRole, Focusable,
    IslandId, IslandKind, IslandSource, LayoutBox, LayoutSnapshot, LineStyle, LinkRegion, NodeId,
    RasterIsland, Rgba, Rule, RuleAxis, TextCluster, TextRun, TextRunKind, TextStyle,
};

/// What painting needs.
pub struct PaintInput<'a> {
    /// The laid-out document.
    pub tree: &'a FragmentTree,
    /// Its fragments snapped to cells.
    pub snapped: &'a [SnappedFragment],
    /// The page's DOM.
    pub page: &'a NativeDom,
    /// Prepared styles.
    pub styles: &'a Styles,
    /// Resolves link targets.
    pub assets: &'a AssetLoader,
    /// Loaded images.
    pub images: &'a Images,
    /// The cell size in CSS px.
    pub cell: CellSize,
}

/// The snapshot and the cell rectangles of every painted node (for hit tests and node
/// rectangles).
pub struct Painted {
    /// The snapshot (without viewport, title, extent, bands).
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

struct Painter<'a> {
    input: &'a PaintInput<'a>,
    snapshot: LayoutSnapshot,
    rects: Vec<(NodeId, CellRect)>,
    links: BTreeMap<Id, Option<u32>>,
    anchored: BTreeSet<Id>,
    /// Tables whose cells drew grid lines.
    gridded: BTreeSet<Id>,
    /// Tables in paint order with their border rect.
    tables: Vec<(Id, CellRect, Option<CellRect>)>,
    /// Clipping blocks that end clipped lines in an ellipsis: their clip and runs.
    ellipsized: BTreeMap<Id, (CellRect, Vec<usize>)>,
}

/// Paint the snapped fragment tree.
pub fn paint(input: &PaintInput<'_>) -> Painted {
    let mut painter = Painter {
        input,
        snapshot: LayoutSnapshot::default(),
        rects: Vec::new(),
        links: BTreeMap::new(),
        anchored: BTreeSet::new(),
        gridded: BTreeSet::new(),
        tables: Vec::new(),
        ellipsized: BTreeMap::new(),
    };
    for index in input.tree.paint_order() {
        painter.fragment(index);
    }
    painter.finish();
    Painted {
        snapshot: painter.snapshot,
        rects: painter.rects,
    }
}

impl<'a> Painter<'a> {
    const fn dom(&self) -> &'a bmux_dom::Dom {
        let page: &'a NativeDom = self.input.page;
        &page.dom
    }

    fn flat(&self, index: usize) -> &'a FlatFragment {
        let tree: &'a FragmentTree = self.input.tree;
        &tree.fragments()[index]
    }

    fn cells(&self, rect: Rect) -> CellRect {
        to_cells(snap_rect(rect, self.input.cell))
    }

    fn clip(&self, index: usize) -> Option<CellRect> {
        self.input.snapped[index].clip.map(to_cells)
    }

    fn fragment(&mut self, index: usize) {
        let flat = self.flat(index);
        let Some(key) = flat.node() else {
            return;
        };
        match &flat.fragment.kind {
            FragmentKind::Box => self.element(index, key.0),
            FragmentKind::Text(_) => self.text(index),
            FragmentKind::InlineBox { .. } | FragmentKind::Line { .. } => {}
        }
    }

    /// The prepared style of a layout key: an element's, or a pseudo-element's.
    fn style_of(
        &self,
        key: u64,
    ) -> Option<(Id, Option<Generated>, &'a ComputedValues, &'a NodeStyle)> {
        let (id, generated) = split_key(key);
        let id = id?;
        let styles: &'a Styles = self.input.styles;
        let entry = styles.get(id)?;
        let style = match generated {
            None => &entry.layout,
            Some(Generated::Before | Generated::BeforeText) => entry.before.as_ref()?,
            Some(Generated::After | Generated::AfterText) => entry.after.as_ref()?,
            Some(_) => entry.marker.as_ref()?,
        };
        Some((id, generated, style, entry))
    }

    #[allow(clippy::too_many_lines)]
    // One place derives each element's painted geometry.
    fn element(&mut self, index: usize, key: u64) {
        let Some((id, generated, style, entry)) = self.style_of(key) else {
            return;
        };
        let flat = self.flat(index);
        let fragment = &flat.fragment;
        let rect = self.cells(flat.rect);
        let content = self.cells(flat.content_rect());
        let clip = self.clip(index);
        let node = ext(id);
        let hidden = style.inherited.visibility != CssVisibility::Visible;
        let dom = self.dom();
        let tag = dom.local_name(id).unwrap_or("").to_string();
        let html = dom.is_html_namespace(id);
        let real = generated.is_none();
        if real {
            self.rects.push((node, rect));
            let anchor = dom.get_attribute(id, "id").or_else(|| {
                (html && tag == "a")
                    .then(|| dom.get_attribute(id, "name"))
                    .flatten()
            });
            if let Some(name) = anchor
                && self.anchored.insert(id)
            {
                self.snapshot.anchors.push(Anchor { name, node, rect });
            }
            if let Some(role) = focus_role(dom, id, html, &tag) {
                self.snapshot.focusables.push(Focusable {
                    node,
                    rect,
                    role,
                    tab_index: tab_index(dom, id),
                });
            }
        }
        let mut computed = conv::computed(style);
        if real {
            weigh(entry.heavy, &mut computed.borders);
        }
        // Translucent backgrounds blend with what their ancestors paint.
        if let Some(color) = computed.background.filter(|color| color.a < u8::MAX)
            && let Some(under) = self.backdrop(id, generated.is_some())
        {
            computed.background = Some(conv::composite(color, under));
        }
        let is_cell = matches!(
            style.reset.display,
            Display::Internal(DisplayInternal::TableCell)
        );
        let is_table = matches!(
            style.reset.display,
            Display::Normal {
                inside: bmux_css::properties::values::DisplayInside::Table,
                ..
            }
        );
        if is_table && real && !hidden {
            self.tables.push((id, rect, clip));
        }
        if is_cell {
            let widths = [
                fragment.border.top,
                fragment.border.right,
                fragment.border.bottom,
                fragment.border.left,
            ];
            let before = self.snapshot.rules.len();
            self.cell_rules(rect, &computed.borders, widths, clip);
            if self.snapshot.rules.len() > before
                && let Some(table) = self.table_of(index)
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
        } else if !hidden && (computed.background.is_some() || computed.borders.any_visible()) {
            let mut computed = computed;
            // Only edges that occupy layout space are drawn.
            if fragment.border.top <= 0.0 {
                computed.borders.top = BorderEdge::default();
            }
            if fragment.border.right <= 0.0 {
                computed.borders.right = BorderEdge::default();
            }
            if fragment.border.bottom <= 0.0 {
                computed.borders.bottom = BorderEdge::default();
            }
            if fragment.border.left <= 0.0 {
                computed.borders.left = BorderEdge::default();
            }
            let bar = entry
                .bar
                .filter(|_| real)
                .and_then(|heavy| bar_line(rect, &computed, heavy))
                .or_else(|| self.thin_bar(flat.rect, &computed, rect));
            if let Some((line_rect, borders)) = bar {
                let line = ComputedStyle {
                    background: None,
                    borders,
                    ..computed
                };
                self.push_box(node, line_rect, line, clip);
            } else if computed.background.is_some() || computed.borders.any_visible() {
                let rect = self.legend_row(id, &tag, rect).map_or(rect, |row| {
                    CellRect::new(rect.col, row, rect.width, rect.bottom() - row)
                });
                self.push_box(node, rect, computed, clip);
            }
        }
        if !real || hidden {
            return;
        }
        if tag == "legend" && self.is_fieldset_legend(id) {
            // The legend interrupts the fieldset's top edge: blank cells under it, with its
            // text painted over them.
            self.control(
                id,
                &" ".repeat(rect.width as usize),
                CellRect::new(rect.col, rect.row, rect.width, 1),
                TextStyle::default(),
                clip,
            );
        }
        let svg_root = tag == "svg"
            && dom
                .parent(id)
                .is_none_or(|parent| dom.local_name(parent) != Some("svg"));
        if (html && matches!(tag.as_str(), "img" | "canvas")) || svg_root {
            self.island(id, &tag, content, clip);
            return;
        }
        if !html {
            return;
        }
        let page = self.input.page;
        if tag == "input" && crate::controls::is_range(page, node) {
            let range = crate::controls::range(page, node);
            let text = crate::controls::range_text(&range, content.width);
            let style = self.text_style(key, id);
            self.control(id, &text, content, style, clip);
        }
        if matches!(tag.as_str(), "input" | "select" | "textarea")
            && let Some((text, placeholder)) = crate::controls::display_text(page, node)
        {
            let mut style = self.text_style(key, id);
            // Placeholders are told apart from values by slant.
            style.italic |= placeholder;
            self.control(id, &text, content, style, clip);
        }
        if matches!(tag.as_str(), "iframe" | "video" | "embed" | "object") {
            let label = match tag.as_str() {
                "video" => "[video]",
                "iframe" => "[frame]",
                _ => "[embedded content]",
            };
            let style = self.text_style(key, id);
            self.control(id, label, content, style, clip);
        }
    }

    /// The nearest table element (by fragments) above a cell fragment.
    fn table_of(&self, index: usize) -> Option<Id> {
        let mut at = self.flat(index).parent;
        while let Some(parent) = at {
            let flat = self.flat(parent);
            if let Some(key) = flat.node()
                && let Some((id, None, style, _)) = self.style_of(key.0)
                && matches!(
                    style.reset.display,
                    Display::Normal {
                        inside: bmux_css::properties::values::DisplayInside::Table,
                        ..
                    }
                )
            {
                return Some(id);
            }
            at = flat.parent;
        }
        None
    }

    /// The color painted behind `id`'s content by the backgrounds of its ancestors (and its
    /// own, when `inclusive`), composited down to the first opaque one.
    fn backdrop(&self, id: Id, inclusive: bool) -> Option<Rgba> {
        let dom = self.dom();
        let mut layers = Vec::new();
        let mut at = if inclusive { Some(id) } else { dom.parent(id) };
        while let Some(node) = at {
            if let Some(entry) = self.input.styles.get(node)
                && let Some(color) = conv::background(&entry.layout)
            {
                layers.push(color);
                if color.a == u8::MAX {
                    break;
                }
            }
            at = dom.parent(node);
        }
        let mut layers = layers.into_iter().rev();
        let first = layers.next()?;
        Some(layers.fold(first, |under, color| conv::composite(color, under)))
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
    /// the border they share with a previous neighbour (see the cell stylesheet).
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
    /// line in its color: heavy from 3px, along its longer side.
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
        let (cw, ch) = (self.input.cell.width, self.input.cell.height);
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

    /// The first `<legend>` child of a `<fieldset>`.
    fn fieldset_legend(&self, fieldset: Id) -> Option<Id> {
        let dom = self.dom();
        if !dom.is_html_element(fieldset, "fieldset") {
            return None;
        }
        dom.first_element_child(fieldset)
            .filter(|&child| dom.is_html_element(child, "legend"))
    }

    fn is_fieldset_legend(&self, legend: Id) -> bool {
        self.dom()
            .parent(legend)
            .and_then(|fieldset| self.fieldset_legend(fieldset))
            == Some(legend)
    }

    /// The row a fieldset's top edge moves down to so it runs through its legend.
    fn legend_row(&self, fieldset: Id, tag: &str, rect: CellRect) -> Option<u32> {
        if tag != "fieldset" {
            return None;
        }
        let legend = self.fieldset_legend(fieldset)?;
        let index = *self
            .input
            .tree
            .fragments_of(bmux_layout::input::NodeKey(legend.to_bits()))
            .first()?;
        let row = to_cells(self.input.snapped[index].rect).row;
        (row > rect.row && row + 1 < rect.bottom()).then_some(row)
    }

    /// Text attributes for text styled by layout key `key` inside the block `context`: the
    /// node's own attributes, decorations propagated from ancestors up to the block, and
    /// monospace from code-like ancestors.
    fn text_style(&self, key: u64, context: Id) -> TextStyle {
        let Some((id, generated, style, _)) = self.style_of(key) else {
            return TextStyle::default();
        };
        let mut text = conv::own_text_style(style);
        let dom = self.dom();
        let mut at = Some(id);
        while let Some(node) = at {
            if (node != id || generated.is_some())
                && let Some(entry) = self.input.styles.get(node)
            {
                let decoration = entry.layout.reset.text_decoration_line.0;
                text.underline |=
                    decoration & bmux_css::properties::values::TextDecorationLine::UNDERLINE.0 != 0;
                text.strikethrough |= decoration
                    & bmux_css::properties::values::TextDecorationLine::LINE_THROUGH.0
                    != 0;
                text.overline |=
                    decoration & bmux_css::properties::values::TextDecorationLine::OVERLINE.0 != 0;
            }
            if matches!(
                dom.local_name(node),
                Some("code" | "pre" | "kbd" | "samp" | "tt")
            ) {
                text.monospace = true;
            }
            if node == context {
                break;
            }
            at = dom.parent(node);
        }
        text
    }

    /// The background painted behind inline text styled by `key`: the nearest inline
    /// ancestor (below the block `context`) with a background.
    fn inline_background(&self, key: u64, context: Id) -> Option<Rgba> {
        let (id, generated, style, _) = self.style_of(key)?;
        if generated.is_some()
            && let Some(color) = conv::background(style)
        {
            return Some(color);
        }
        let dom = self.dom();
        let mut at = Some(id);
        while let Some(node) = at {
            if node == context {
                return None;
            }
            if let Some(color) = self
                .input
                .styles
                .get(node)
                .and_then(|entry| conv::background(&entry.layout))
            {
                return Some(color);
            }
            at = dom.parent(node);
        }
        None
    }

    fn run_style(&self, key: u64, context: Id) -> (TextStyle, Option<Rgba>) {
        let mut style = (
            self.text_style(key, context),
            self.inline_background(key, context),
        );
        if let Some(color) = style.1.filter(|color| color.a < u8::MAX)
            && let Some(under) = self.backdrop(context, true)
        {
            style.1 = Some(conv::composite(color, under));
        }
        if let Some(color) = style.0.color.filter(|color| color.a < u8::MAX)
            && let Some((id, ..)) = self.style_of(key)
            && let Some(under) = style.1.or_else(|| self.backdrop(id, true))
        {
            style.0.color = Some(conv::composite(color, under));
        }
        style
    }

    /// The link (index into the snapshot's links) an element belongs to.
    fn link_of(&mut self, start: Id) -> Option<u32> {
        if let Some(cached) = self.links.get(&start) {
            return *cached;
        }
        let mut found = None;
        let mut at = Some(start);
        while let Some(id) = at {
            let dom = self.dom();
            if dom.is_html_element(id, "a")
                && let Some(href) = dom.get_attribute(id, "href")
            {
                let existing = self
                    .snapshot
                    .links
                    .iter()
                    .position(|link| link.node == ext(id));
                let index = existing.unwrap_or_else(|| {
                    self.snapshot.links.push(LinkRegion {
                        node: ext(id),
                        href: self.input.assets.resolve_href(&href),
                        rects: Vec::new(),
                    });
                    self.snapshot.links.len() - 1
                });
                found = u32::try_from(index).ok();
                break;
            }
            at = self.dom().parent(id);
        }
        self.links.insert(start, found);
        found
    }

    /// The element whose style a text fragment uses (an element or pseudo-element key) and
    /// the block whose inline formatting context holds it.
    fn text_owners(&self, index: usize) -> Option<(u64, Id, usize)> {
        let mut style_key = None;
        let mut at = self.flat(index).parent;
        while let Some(parent) = at {
            let flat = self.flat(parent);
            match (&flat.fragment.kind, flat.node()) {
                (FragmentKind::InlineBox { .. }, Some(key)) if style_key.is_none() => {
                    style_key = Some(key.0);
                }
                (FragmentKind::Box, Some(key)) => {
                    let (id, _) = split_key(key.0);
                    let id = id?;
                    return Some((style_key.unwrap_or(key.0), id, parent));
                }
                _ => {}
            }
            at = flat.parent;
        }
        None
    }

    #[allow(clippy::too_many_lines)]
    // Cluster iteration, skipping and run splitting share their state.
    fn text(&mut self, index: usize) {
        let flat = self.flat(index);
        let FragmentKind::Text(text) = &flat.fragment.kind else {
            return;
        };
        let Some(text_key) = flat.node() else {
            return;
        };
        let Some((style_key, context, context_index)) = self.text_owners(index) else {
            return;
        };
        let Some((style_id, generated, style, _)) = self.style_of(style_key) else {
            return;
        };
        if style.inherited.visibility != CssVisibility::Visible {
            return;
        }
        let (_, text_generated) = split_key(text_key.0);
        let marker = matches!(text_generated, Some(Generated::MarkerText))
            || matches!(generated, Some(Generated::Marker));
        let Some(row) = self.input.snapped[index].text_row else {
            return;
        };
        let row = u32::try_from(row.max(0)).unwrap_or(0);
        let clip = self.clip(index);
        let context_flat = self.flat(context_index);
        let content_right = self.cells(context_flat.content_rect()).right();
        let context_left = self.cells(context_flat.content_rect()).col;
        let cw = self.input.cell.width;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // A non-negative document position in columns.
        let start_col = (flat.rect.x / cw).round().max(0.0) as u32;
        let slice = text.as_str();
        let mut clusters: Vec<(usize, &str)> = Vec::new();
        let mut offset = 0;
        for grapheme in bmux_cell_geometry::graphemes(slice) {
            clusters.push((offset, grapheme));
            offset += grapheme.len();
        }
        if text.rtl {
            clusters.reverse();
        }
        let (run_style, background) = self.run_style(style_key, context);
        let link = if marker { None } else { self.link_of(style_id) };
        let mut col = start_col;
        let mut pending: Option<Pending> = None;
        let mut runs: Vec<Pending> = Vec::new();
        for (byte, grapheme) in clusters {
            let source = text.range.start + byte..text.range.start + byte + grapheme.len();
            if grapheme == "\t" {
                let tab = 8 - (col.saturating_sub(context_left)) % 8;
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
                || (space && col >= content_right);
            let width = u8::try_from(bmux_cell_geometry::display_width(grapheme)).unwrap_or(2);
            if skip {
                if let Some(run) = pending.take() {
                    runs.push(run);
                }
                if !(grapheme == "\u{AD}" || grapheme == "\n") {
                    col += u32::from(width);
                }
                continue;
            }
            let run = pending.get_or_insert_with(|| Pending::new(col));
            run.push(grapheme, width, source);
            col += u32::from(width);
        }
        if let Some(run) = pending.take() {
            runs.push(run);
        }
        for run in runs {
            let text_run = TextRun {
                node: ext(style_id),
                context: ext(context),
                origin: CellPoint::new(run.col, row),
                text: run.text,
                clusters: run.clusters,
                source: if marker {
                    0..0
                } else {
                    run.source_start..run.source_end
                },
                style: run_style,
                background,
                link,
                kind: if marker {
                    TextRunKind::Marker
                } else {
                    TextRunKind::Content
                },
                clip,
            };
            let rect = text_run.rect();
            if marker {
                self.snapshot.runs.push(text_run);
                continue;
            }
            if let Some(link) = link
                && let Some(region) = self.snapshot.links.get_mut(link as usize)
            {
                region.rects.push(rect);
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
            // Inline elements carrying an id are fragment targets.
            let mut at = Some(style_id);
            while let Some(id) = at {
                if id == context {
                    break;
                }
                if let Some(name) = self.dom().get_attribute(id, "id")
                    && self.anchored.insert(id)
                {
                    self.snapshot.anchors.push(Anchor {
                        name,
                        node: ext(id),
                        rect,
                    });
                }
                at = self.dom().parent(id);
            }
            self.rects.push((ext(style_id), rect));
            let run_index = self.snapshot.runs.len();
            self.snapshot.runs.push(text_run);
            if let Some(entry) = self.input.styles.get(context)
                && (entry.layout.reset.overflow_x
                    != bmux_css::properties::keywords::Overflow::Visible)
                && conv::ellipsis(&entry.layout)
            {
                let padding = self.cells(context_flat.padding_rect());
                let clip = clip.map_or(padding, |clip| clip.intersection(&padding));
                self.ellipsized
                    .entry(context)
                    .or_insert_with(|| (clip, Vec::new()))
                    .1
                    .push(run_index);
            }
        }
    }

    /// A form control's (or placeholder's) generated text, cut to its content box.
    fn control(
        &mut self,
        id: Id,
        text: &str,
        content: CellRect,
        style: TextStyle,
        clip: Option<CellRect>,
    ) {
        let mut run = Pending::new(content.col);
        let mut offset = 0usize;
        for grapheme in bmux_cell_geometry::graphemes(text) {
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
            node: ext(id),
            context: ext(id),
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

    fn island(&mut self, id: Id, tag: &str, rect: CellRect, clip: Option<CellRect>) {
        let dom = self.dom();
        let svg_raster = cfg!(feature = "svg-raster");
        let unavailable = |reason: &str| IslandSource::Unavailable {
            reason: reason.to_string(),
        };
        let (kind, intrinsic, source) = match tag {
            "img" => match dom
                .get_attribute(id, "src")
                .and_then(|src| self.input.images.peek(self.input.assets, &src))
            {
                Some(Loaded::Raster(image)) => {
                    (IslandKind::Image, Some(image.size), IslandSource::Lazy)
                }
                Some(Loaded::Svg(_, size)) if svg_raster => {
                    (IslandKind::Svg, *size, IslandSource::Lazy)
                }
                Some(Loaded::Svg(_, size)) => (
                    IslandKind::Svg,
                    *size,
                    unavailable("SVG needs the svg-raster feature"),
                ),
                _ => (
                    IslandKind::Image,
                    None,
                    unavailable("the image did not load"),
                ),
            },
            "canvas" => (
                IslandKind::Canvas,
                None,
                unavailable("canvas needs scripts"),
            ),
            _ => {
                let size = crate::svg_markup::intrinsic_size(self.input.page, ext(id));
                if svg_raster {
                    (IslandKind::Svg, size, IslandSource::Lazy)
                } else {
                    (
                        IslandKind::Svg,
                        size,
                        unavailable("SVG needs the svg-raster feature"),
                    )
                }
            }
        };
        let alt = dom
            .get_attribute(id, "alt")
            .or_else(|| dom.get_attribute(id, "aria-label"))
            .or_else(|| {
                (tag == "svg")
                    .then(|| {
                        dom.children(id)
                            .find(|&child| dom.local_name(child) == Some("title"))
                            .map(|title| dom.descendant_text_content(title))
                    })
                    .flatten()
            })
            .map(|alt| alt.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|alt| !alt.is_empty());
        let caption = figure_caption(dom, id);
        let link = self.link_of(id);
        if let Some(link) = link
            && let Some(region) = self.snapshot.links.get_mut(link as usize)
        {
            region.rects.push(rect);
        }
        self.snapshot.islands.push(RasterIsland {
            id: IslandId(id.to_bits()),
            node: ext(id),
            rect,
            kind,
            alt,
            caption,
            intrinsic,
            source,
            link,
            clip,
        });
    }

    fn finish(&mut self) {
        // A table's own border takes no space: it is drawn on the cell grid's outer edges,
        // where it joins the cells' lines, and only with a grid.
        for (table, rect, clip) in std::mem::take(&mut self.tables) {
            if !self.gridded.contains(&table) {
                continue;
            }
            if let Some(entry) = self.input.styles.get(table) {
                let borders = conv::borders(&entry.layout);
                self.cell_rules(rect, &borders, [1.0; 4], clip);
            }
        }
        for (_, (clip, runs)) in std::mem::take(&mut self.ellipsized) {
            ellipsize(&mut self.snapshot.runs, &runs, clip);
        }
    }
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

/// Solid edges the page drew thick become heavy lines.
fn weigh(heavy: [bool; 4], borders: &mut Borders) {
    let [top, right, bottom, left] = heavy;
    for (edge, heavy) in [
        (&mut borders.top, top),
        (&mut borders.right, right),
        (&mut borders.bottom, bottom),
        (&mut borders.left, left),
    ] {
        if heavy && edge.line == LineStyle::Solid {
            edge.line = LineStyle::Heavy;
        }
    }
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

fn figure_caption(dom: &bmux_dom::Dom, node: Id) -> Option<String> {
    let mut at = dom.parent(node);
    for _ in 0..3 {
        let parent = at?;
        if dom.is_html_element(parent, "figure") {
            return dom
                .element_children(parent)
                .find(|&child| dom.is_html_element(child, "figcaption"))
                .map(|caption| {
                    dom.descendant_text_content(caption)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                });
        }
        at = dom.parent(parent);
    }
    None
}

fn focus_role(dom: &bmux_dom::Dom, id: Id, html: bool, tag: &str) -> Option<FocusRole> {
    let explicit = dom
        .get_attribute(id, "tabindex")
        .and_then(|value| value.trim().parse::<i32>().ok());
    if explicit.is_some_and(|index| index < 0) {
        return None;
    }
    if !html {
        return explicit.map(|_| FocusRole::Other);
    }
    match tag {
        // Links register from their text so their focus geometry is painted text.
        "a" => None,
        "button" => Some(FocusRole::Button),
        "input" | "select" | "textarea" => Some(FocusRole::Input),
        "summary" => Some(FocusRole::Summary),
        _ => explicit.map(|_| FocusRole::Other),
    }
}

fn tab_index(dom: &bmux_dom::Dom, id: Id) -> i32 {
    dom.get_attribute(id, "tabindex")
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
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
