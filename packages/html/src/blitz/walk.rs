//! Snap Blitz's pixel layout onto the cell grid and build a snapshot.
//!
//! Every edge is rounded to the nearest cell independently (consistently for
//! boxes, rules, islands, and text), so author lengths that are not whole
//! cells cannot produce one-cell jitter between neighbours.

use std::collections::BTreeMap;

use blitz_dom::node::{ImageData, Marker, SpecialElementData};
use blitz_dom::{BaseDocument, CopyStyleGetters, NodeData, NodeId as BlitzId};
use parley::PositionedLayoutItem;

use super::style::{self as conv, tag};
use crate::assets::AssetLoader;
use crate::models::{
    Anchor, BorderEdge, CellPoint, CellRect, FocusRole, Focusable, IslandId, IslandKind,
    IslandSource, LayoutBox, LayoutSnapshot, LinkRegion, NodeId, PixelSize, RasterIsland, Rgba,
    Rule, RuleAxis, TextCluster, TextRun, TextRunKind, TextStyle, Visibility,
};

pub fn facade_id(id: BlitzId) -> NodeId {
    NodeId(id.as_u64())
}

pub struct Walk<'doc> {
    doc: &'doc BaseDocument,
    dom: &'doc dyn crate::seams::Dom,
    assets: &'doc AssetLoader,
    #[cfg(feature = "resvg")]
    net: &'doc super::net::PolicyNetProvider,
    cell_width: f32,
    cell_height: f32,
    pub snapshot: LayoutSnapshot,
    pub rects: Vec<(NodeId, CellRect)>,
    links: BTreeMap<BlitzId, Option<u32>>,
    text_styles: BTreeMap<(BlitzId, BlitzId), (TextStyle, Option<Rgba>)>,
    anchored: std::collections::BTreeSet<BlitzId>,
    z: Vec<i32>,
}

fn round_cells(px: f32, cell: f32) -> u32 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Clamped to the non-negative u32 range before the conversion.
    let cells = (px / cell).round().clamp(0.0, 4_000_000_000.0) as u32;
    cells
}

impl<'doc> Walk<'doc> {
    pub fn new(
        doc: &'doc BaseDocument,
        dom: &'doc dyn crate::seams::Dom,
        assets: &'doc AssetLoader,
        net: &'doc super::net::PolicyNetProvider,
        cell_width: f32,
        cell_height: f32,
    ) -> Self {
        #[cfg(not(feature = "resvg"))]
        let _ = net;
        Self {
            doc,
            dom,
            assets,
            #[cfg(feature = "resvg")]
            net,
            cell_width,
            cell_height,
            snapshot: LayoutSnapshot::default(),
            rects: Vec::new(),
            links: BTreeMap::new(),
            text_styles: BTreeMap::new(),
            anchored: std::collections::BTreeSet::new(),
            z: Vec::new(),
        }
    }

    fn col(&self, px: f32) -> u32 {
        round_cells(px, self.cell_width)
    }

    fn row(&self, px: f32) -> u32 {
        round_cells(px, self.cell_height)
    }

    fn rect(&self, x: f32, y: f32, width: f32, height: f32) -> CellRect {
        let (col, row) = (self.col(x), self.row(y));
        let (right, bottom) = (self.col(x + width), self.row(y + height));
        CellRect::new(
            col,
            row,
            right.saturating_sub(col),
            bottom.saturating_sub(row),
        )
    }

    pub fn run(mut self) -> Self {
        self.walk(self.doc.root_node().id, 0.0, 0.0, None, false);
        // Paint order: document order, then stacking order.
        let mut order: Vec<usize> = (0..self.snapshot.boxes.len()).collect();
        order.sort_by_key(|&index| self.z[index]);
        let boxes = std::mem::take(&mut self.snapshot.boxes);
        let mut boxes: Vec<Option<LayoutBox>> = boxes.into_iter().map(Some).collect();
        self.snapshot.boxes = order
            .into_iter()
            .filter_map(|index| boxes[index].take())
            .collect();
        self
    }

    #[allow(clippy::too_many_lines)]
    // One traversal handles each box kind so geometry is derived in one place.
    fn walk(
        &mut self,
        id: BlitzId,
        parent_x: f32,
        parent_y: f32,
        clip: Option<CellRect>,
        table_cell: bool,
    ) {
        let doc = self.doc;
        let Some(node) = doc.get_node(id) else {
            return;
        };
        if !matches!(
            node.data,
            NodeData::Element(_) | NodeData::AnonymousBlock(_) | NodeData::Document(_)
        ) {
            return;
        }
        let layout = *node.final_layout();
        let x = parent_x + layout.location.x;
        let y = parent_y + layout.location.y;
        let rect = self.rect(x, y, layout.size.width, layout.size.height);
        let element = matches!(node.data, NodeData::Element(_));
        let styles = node.primary_styles().map(|styles| conv::computed(&styles));
        let hidden = styles.is_some_and(|style| style.visibility == Visibility::Hidden);
        let name = tag(node).map(ToString::to_string);
        let content_x = x + layout.border.left + layout.padding.left;
        let content_y = y + layout.border.top + layout.padding.top;
        let content_rect = self.rect(
            content_x,
            content_y,
            layout.size.width
                - layout.border.left
                - layout.border.right
                - layout.padding.left
                - layout.padding.right,
            layout.size.height
                - layout.border.top
                - layout.border.bottom
                - layout.padding.top
                - layout.padding.bottom,
        );
        let mut table_children = false;

        if element {
            let nid = facade_id(id);
            self.rects.push((nid, rect));
            if let Some(name_attr) = node.attr(blitz_dom::local_name!("id")).or_else(|| {
                (name.as_deref() == Some("a"))
                    .then(|| node.attr(blitz_dom::local_name!("name")))
                    .flatten()
            }) && self.anchored.insert(id)
            {
                self.snapshot.anchors.push(Anchor {
                    name: name_attr.to_string(),
                    node: nid,
                    rect,
                });
            }
            if let Some(role) = focus_role(node) {
                self.snapshot.focusables.push(Focusable {
                    node: nid,
                    rect,
                    role,
                    tab_index: tab_index(node),
                });
            }
            if let Some(style) = styles {
                if table_cell {
                    self.cell_rules(
                        rect,
                        &style.borders,
                        [
                            layout.border.top,
                            layout.border.right,
                            layout.border.bottom,
                            layout.border.left,
                        ],
                        clip,
                    );
                    if style.background.is_some() && !hidden {
                        self.push_box(
                            nid,
                            rect,
                            crate::models::ComputedStyle {
                                borders: crate::models::Borders::default(),
                                ..style
                            },
                            clip,
                        );
                    }
                } else if !hidden && (style.background.is_some() || style.borders.any_visible()) {
                    let mut style = style;
                    // Only edges that occupy layout space are drawn.
                    if layout.border.top <= 0.0 {
                        style.borders.top = BorderEdge::default();
                    }
                    if layout.border.right <= 0.0 {
                        style.borders.right = BorderEdge::default();
                    }
                    if layout.border.bottom <= 0.0 {
                        style.borders.bottom = BorderEdge::default();
                    }
                    if layout.border.left <= 0.0 {
                        style.borders.left = BorderEdge::default();
                    }
                    if style.background.is_some() || style.borders.any_visible() {
                        self.push_box(nid, rect, style, clip);
                    }
                }
            }
            if let Some(data) = node.element_data() {
                table_children = matches!(data.special_data, SpecialElementData::TableRoot(_));
                let island_tag = matches!(name.as_deref(), Some("img" | "svg" | "canvas"));
                if island_tag || data.image_data().is_some() {
                    if !hidden {
                        self.island(id, node, content_rect, clip);
                    }
                    if name.as_deref() == Some("svg") {
                        return;
                    }
                }
                if !hidden
                    && name.as_deref() == Some("input")
                    && crate::controls::is_range(self.dom, facade_id(id))
                {
                    let range = crate::controls::range(self.dom, facade_id(id));
                    let text = crate::controls::range_text(&range, content_rect.width);
                    let style = self.text_style(id, id).0;
                    self.control(id, &text, content_rect, style, clip);
                }
                if !hidden
                    && matches!(name.as_deref(), Some("input" | "select" | "textarea"))
                    && let Some((text, placeholder)) =
                        crate::controls::display_text(self.dom, facade_id(id))
                {
                    let mut style = self.text_style(id, id).0;
                    // Placeholders are told apart from values by slant.
                    style.italic |= placeholder;
                    self.control(id, &text, content_rect, style, clip);
                }
                if let Some(item) = data.list_item_data.as_deref()
                    && matches!(
                        item.position,
                        blitz_dom::node::ListItemLayoutPosition::Outside(_)
                    )
                    && !hidden
                {
                    let text = match &item.marker {
                        Marker::Char(ch) => format!("{ch} "),
                        Marker::String(text) => text.clone(),
                    };
                    let first_row = data
                        .inline_layout_data
                        .as_deref()
                        .and_then(|tl| {
                            tl.layout.lines().next().map(|line| {
                                self.row(
                                    content_y + tl.block_offset + line.metrics().block_min_coord,
                                )
                            })
                        })
                        .unwrap_or(content_rect.row);
                    let style = self.text_style(id, id).0;
                    self.marker(id, &text, content_rect.col, first_row, style, clip);
                }
            }
        }

        if let Some(tl) = node
            .element_data()
            .and_then(|data| data.inline_layout_data.as_deref())
        {
            let origin_y = content_y + tl.block_offset;
            for line in tl.layout.lines() {
                let row = self.row(origin_y + line.metrics().block_min_coord);
                // A glyph run is one style's slice of a line's shaped run, whose
                // clusters span every style. Each glyph run consumes its own
                // clusters, in visual order, from its shaped run.
                let mut shaped: Vec<(
                    std::ops::Range<usize>,
                    Vec<parley::Cluster<'_, blitz_dom::node::TextBrush>>,
                    usize,
                )> = Vec::new();
                for item in line.items() {
                    let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                        continue;
                    };
                    let brush = glyph_run.style().brush.id;
                    let style_index = glyph_run.style_index();
                    let key = glyph_run.run().text_range();
                    let slot = shaped
                        .iter()
                        .position(|(range, _, _)| *range == key)
                        .unwrap_or_else(|| {
                            shaped.push((key, glyph_run.run().visual_clusters().collect(), 0));
                            shaped.len() - 1
                        });
                    let (_, clusters, consumed) = &mut shaped[slot];
                    let mut start = *consumed;
                    while start < clusters.len() && clusters[start].style_index() != style_index {
                        start += 1;
                    }
                    let mut end = start;
                    while end < clusters.len() && clusters[end].style_index() == style_index {
                        end += 1;
                    }
                    *consumed = end;
                    let mut cursor = content_x + glyph_run.offset();
                    let mut pending: Option<PendingRun> = None;
                    for cluster in &clusters[start..end] {
                        let range = cluster.text_range();
                        let advance = cluster.advance();
                        let text = tl.text.get(range.clone()).unwrap_or("");
                        let col = self.col(cursor);
                        cursor += advance;
                        let skip = text.is_empty()
                            || text == "\n"
                            || text == "\u{FFFC}"
                            || text == "\u{AD}"
                            || (cluster.is_space_or_nbsp()
                                && (advance <= 0.0 || col >= content_rect.right()));
                        if skip {
                            continue;
                        }
                        let width =
                            u8::try_from(bmux_cell_geometry::display_width(text)).unwrap_or(2);
                        if let Some(run) = pending.as_mut()
                            && run.col + run.width == col
                        {
                            run.push(text, width, range);
                            continue;
                        }
                        if let Some(run) = pending.take() {
                            self.flush(run, brush, id, row, clip, hidden);
                        }
                        let mut run = PendingRun::new(col);
                        run.push(text, width, range);
                        pending = Some(run);
                    }
                    if let Some(run) = pending.take() {
                        self.flush(run, brush, id, row, clip, hidden);
                    }
                }
            }
        }

        let clips =
            styles.is_some_and(|style| style.overflow_x.clips() || style.overflow_y.clips());
        let child_clip = if clips && element {
            let padding_box = self.rect(
                x + layout.border.left,
                y + layout.border.top,
                layout.size.width - layout.border.left - layout.border.right,
                layout.size.height - layout.border.top - layout.border.bottom,
            );
            Some(clip.map_or(padding_box, |clip| clip.intersection(&padding_box)))
        } else {
            clip
        };
        let rules_before = self.snapshot.rules.len();
        let children = node.layout_children.borrow().clone();
        if let Some(children) = children {
            for child in children {
                let in_flow = doc
                    .get_node(child)
                    .is_some_and(|child| child.oof_containing_block.get().is_none());
                if in_flow {
                    self.walk(child, x, y, child_clip, table_children);
                }
            }
        }
        // A table's own border takes no space: it is drawn on the cell grid's
        // outer edges, where it joins the cells' lines. Without cell lines it
        // would overlap cell content, so it is drawn only with a grid.
        if table_children
            && !hidden
            && self.snapshot.rules.len() > rules_before
            && let Some(style) = styles
        {
            // Every visible edge is drawn, whatever its (zero) layout width.
            self.cell_rules(rect, &style.borders, [1.0; 4], clip);
        }
        let hoisted = node.hoisted_children.borrow().clone();
        for child in hoisted {
            self.walk(child, x, y, child_clip, false);
        }
    }

    fn push_box(
        &mut self,
        node: NodeId,
        rect: CellRect,
        style: crate::models::ComputedStyle,
        clip: Option<CellRect>,
    ) {
        self.z.push(style.z_index);
        self.snapshot.boxes.push(LayoutBox {
            node,
            rect,
            style,
            clip,
        });
    }

    /// A table cell's border as rules: the cell grid joins where rules touch,
    /// and cells drop the border they share with a previous neighbour (see the
    /// cell stylesheet), so every grid line is drawn once.
    fn cell_rules(
        &mut self,
        rect: CellRect,
        borders: &crate::models::Borders,
        widths: [f32; 4],
        clip: Option<CellRect>,
    ) {
        if rect.is_empty() {
            return;
        }
        let mut rule = |axis, col, row, length, edge: BorderEdge, width: f32| {
            if edge.is_visible() && width > 0.0 {
                self.snapshot.rules.push(Rule {
                    axis,
                    start: CellPoint::new(col, row),
                    length,
                    edge,
                    clip,
                });
            }
        };
        let [top, right, bottom, left] = widths;
        rule(
            RuleAxis::Horizontal,
            rect.col,
            rect.row,
            rect.width,
            borders.top,
            top,
        );
        rule(
            RuleAxis::Horizontal,
            rect.col,
            rect.bottom() - 1,
            rect.width,
            borders.bottom,
            bottom,
        );
        rule(
            RuleAxis::Vertical,
            rect.col,
            rect.row,
            rect.height,
            borders.left,
            left,
        );
        rule(
            RuleAxis::Vertical,
            rect.right() - 1,
            rect.row,
            rect.height,
            borders.right,
            right,
        );
    }

    fn text_style(&mut self, brush: BlitzId, context: BlitzId) -> (TextStyle, Option<Rgba>) {
        if let Some(cached) = self.text_styles.get(&(brush, context)) {
            return *cached;
        }
        let style = (
            conv::text_style(self.doc, brush, context),
            conv::inline_background(self.doc, brush, context),
        );
        self.text_styles.insert((brush, context), style);
        style
    }

    /// The link (index into the snapshot's links) an element belongs to.
    fn link_of(&mut self, mut id: BlitzId) -> Option<u32> {
        let start = id;
        if let Some(cached) = self.links.get(&start) {
            return *cached;
        }
        let mut found = None;
        while let Some(node) = self.doc.get_node(id) {
            if tag(node) == Some("a")
                && let Some(href) = node.attr(blitz_dom::local_name!("href"))
            {
                let existing = self
                    .snapshot
                    .links
                    .iter()
                    .position(|link| link.node == facade_id(id));
                let index = existing.unwrap_or_else(|| {
                    self.snapshot.links.push(LinkRegion {
                        node: facade_id(id),
                        href: self.assets.resolve_href(href),
                        rects: Vec::new(),
                    });
                    self.snapshot.links.len() - 1
                });
                found = u32::try_from(index).ok();
                break;
            }
            let Some(parent) = node.parent else {
                break;
            };
            id = parent;
        }
        self.links.insert(start, found);
        found
    }

    fn flush(
        &mut self,
        run: PendingRun,
        brush: BlitzId,
        context: BlitzId,
        row: u32,
        clip: Option<CellRect>,
        hidden: bool,
    ) {
        if hidden {
            return;
        }
        // Text nodes style through their parent element.
        let brush = self
            .doc
            .get_node(brush)
            .filter(|node| !matches!(node.data, NodeData::Element(_)))
            .and_then(|node| node.parent)
            .unwrap_or(brush);
        if self
            .doc
            .get_node(brush)
            .and_then(|node| node.primary_styles())
            .is_some_and(|styles| {
                styles.clone_visibility() != style::computed_values::visibility::T::Visible
            })
        {
            return;
        }
        let (style, background) = self.text_style(brush, context);
        let link = self.link_of(brush);
        let text_run = TextRun {
            node: facade_id(brush),
            context: facade_id(context),
            origin: CellPoint::new(run.col, row),
            text: run.text,
            clusters: run.clusters,
            source: run.source_start..run.source_end,
            style,
            background,
            link,
            kind: TextRunKind::Content,
            clip,
        };
        let rect = text_run.rect();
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
        let mut at = Some(brush);
        while let Some(id) = at {
            if id == context {
                break;
            }
            let Some(node) = self.doc.get_node(id) else {
                break;
            };
            if let Some(name) = node.attr(blitz_dom::local_name!("id"))
                && self.anchored.insert(id)
            {
                self.snapshot.anchors.push(Anchor {
                    name: name.to_string(),
                    node: facade_id(id),
                    rect,
                });
            }
            at = node.parent;
        }
        self.rects.push((facade_id(brush), rect));
        self.snapshot.runs.push(text_run);
    }

    fn marker(
        &mut self,
        id: BlitzId,
        text: &str,
        content_col: u32,
        row: u32,
        style: TextStyle,
        clip: Option<CellRect>,
    ) {
        let mut run = PendingRun::new(0);
        let mut offset = 0usize;
        for grapheme in bmux_cell_geometry::graphemes(text) {
            let width = u8::try_from(bmux_cell_geometry::grapheme_width(grapheme)).unwrap_or(2);
            run.push(grapheme, width, offset..offset + grapheme.len());
            offset += grapheme.len();
        }
        let col = content_col.saturating_sub(run.width);
        self.snapshot.runs.push(TextRun {
            node: facade_id(id),
            context: facade_id(id),
            origin: CellPoint::new(col, row),
            text: run.text,
            clusters: run.clusters,
            source: 0..0,
            style,
            background: None,
            link: None,
            kind: TextRunKind::Marker,
            clip,
        });
    }

    /// A form control's generated text, cut to its content box.
    fn control(
        &mut self,
        id: BlitzId,
        text: &str,
        content: CellRect,
        style: TextStyle,
        clip: Option<CellRect>,
    ) {
        let mut run = PendingRun::new(content.col);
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
            node: facade_id(id),
            context: facade_id(id),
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

    fn island(
        &mut self,
        id: BlitzId,
        node: &blitz_dom::Node,
        rect: CellRect,
        clip: Option<CellRect>,
    ) {
        let doc = self.doc;
        let name = tag(node).unwrap_or_default();
        let data = node.element_data();
        let decoded = self.decoded_image(node);
        let (kind, intrinsic, source) = match data.and_then(|data| data.image_data()) {
            Some(_) if decoded.is_some() => (IslandKind::Image, decoded, IslandSource::Lazy),
            Some(ImageData::Raster(raster)) => (
                IslandKind::Image,
                Some(PixelSize::new(raster.width, raster.height)),
                IslandSource::Lazy,
            ),
            #[cfg(feature = "resvg")]
            Some(ImageData::Svg(svg)) => {
                let size = svg.tree.size();
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                // SVG sizes are finite, positive pixel lengths.
                let intrinsic =
                    PixelSize::new(size.width().ceil() as u32, size.height().ceil() as u32);
                (IslandKind::Svg, Some(intrinsic), IslandSource::Lazy)
            }
            _ => {
                let kind = match name {
                    "svg" => IslandKind::Svg,
                    "canvas" => IslandKind::Canvas,
                    _ => IslandKind::Image,
                };
                let reason = match kind {
                    IslandKind::Canvas => "canvas needs scripts",
                    IslandKind::Svg => "SVG needs the resvg feature",
                    IslandKind::Image => "the image did not load",
                };
                (
                    kind,
                    None,
                    IslandSource::Unavailable {
                        reason: reason.to_string(),
                    },
                )
            }
        };
        let alt = node
            .attr(blitz_dom::local_name!("alt"))
            .or_else(|| node.attr(blitz_dom::local_name!("aria-label")))
            .map(ToString::to_string)
            .or_else(|| {
                (name == "svg")
                    .then(|| {
                        node.children.iter().find_map(|child| {
                            let child = doc.get_node(*child)?;
                            (tag(child) == Some("title")).then(|| child.text_content())
                        })
                    })
                    .flatten()
            })
            .map(|alt| alt.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|alt| !alt.is_empty());
        let caption = figure_caption(doc, node);
        let link = self.link_of(id);
        if let Some(link) = link
            && let Some(region) = self.snapshot.links.get_mut(link as usize)
        {
            region.rects.push(rect);
        }
        self.snapshot.islands.push(RasterIsland {
            id: IslandId(id.as_u64()),
            node: facade_id(id),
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
}

impl Walk<'_> {
    /// The natural size of an `<img>` whose pixels the provider decoded.
    #[cfg(feature = "resvg")]
    fn decoded_image(&self, node: &blitz_dom::Node) -> Option<PixelSize> {
        let src = node.attr(blitz_dom::local_name!("src"))?;
        self.net
            .decoded(&self.assets.resolve_href(src))
            .map(|image| image.size)
    }

    /// Without the `resvg` feature no image pixels are decoded.
    #[cfg(not(feature = "resvg"))]
    #[allow(clippy::unused_self)]
    const fn decoded_image(&self, _node: &blitz_dom::Node) -> Option<PixelSize> {
        None
    }
}

fn figure_caption(doc: &BaseDocument, node: &blitz_dom::Node) -> Option<String> {
    let mut at = node.parent;
    for _ in 0..3 {
        let parent = doc.get_node(at?)?;
        if tag(parent) == Some("figure") {
            return parent.children.iter().find_map(|child| {
                let child = doc.get_node(*child)?;
                (tag(child) == Some("figcaption")).then(|| {
                    child
                        .text_content()
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
            });
        }
        at = parent.parent;
    }
    None
}

fn focus_role(node: &blitz_dom::Node) -> Option<FocusRole> {
    let explicit = node
        .attr(blitz_dom::local_name!("tabindex"))
        .and_then(|value| value.parse::<i32>().ok());
    if explicit.is_some_and(|index| index < 0) {
        return None;
    }
    match tag(node)? {
        // Links register from their text so their focus geometry is painted text.
        "a" => None,
        "button" => Some(FocusRole::Button),
        "input" | "select" | "textarea" => Some(FocusRole::Input),
        "summary" => Some(FocusRole::Summary),
        _ => explicit.map(|_| FocusRole::Other),
    }
}

fn tab_index(node: &blitz_dom::Node) -> i32 {
    node.attr(blitz_dom::local_name!("tabindex"))
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

struct PendingRun {
    col: u32,
    width: u32,
    text: String,
    clusters: Vec<TextCluster>,
    source_start: u32,
    source_end: u32,
}

impl PendingRun {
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
