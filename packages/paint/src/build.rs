//! Building the display list from a fragment tree.
//!
//! Fragments are visited in CSS paint order (stacking contexts, CSS 2.1 Appendix E). Element
//! fragments become [`BoxItem`]s (followed by their control text, island or outline), text
//! fragments become [`TextItem`]s with their propagated decorations, inline backgrounds and
//! links. Everything document-specific comes from the [`PaintSource`].

use std::collections::BTreeMap;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::Visibility as CssVisibility;
use bmux_css::properties::values::{Display, DisplayInside, DisplayInternal, TextDecorationLine};
use bmux_html_models::{LineStyle, NodeId, Rgba, TextStyle};
use bmux_layout::fragment::FragmentKind;
use bmux_layout::input::NodeKey;
use bmux_layout::tree::{FlatFragment, FragmentTree};

use crate::list::{
    BoxItem, BoxRole, ControlItem, ControlText, DisplayItem, DisplayList, IslandItem, Link,
    OutlineItem, TextItem,
};
use crate::source::{ControlContent, PaintSource, Pseudo, Resolved};
use crate::style::{self as conv};

/// Build the display list of a laid-out document.
#[must_use]
pub fn build(tree: &FragmentTree, source: &dyn PaintSource) -> DisplayList {
    let size = tree.document_size();
    let mut builder = Builder {
        tree,
        source,
        list: DisplayList {
            items: Vec::with_capacity(tree.fragments().len()),
            links: Vec::new(),
            width: size.width,
            height: size.height,
            ..DisplayList::default()
        },
        links: BTreeMap::new(),
        opacity: group_opacities(tree, source),
    };
    for &index in tree.paint_order() {
        builder.fragment(index);
    }
    let mut list = builder.list;
    index(&mut list, tree);
    list
}

/// Index a built list: items by layer and rows, metadata items and table grids.
fn index(list: &mut DisplayList, tree: &FragmentTree) {
    for (at, item) in list.items.iter().enumerate() {
        let Ok(at) = u32::try_from(at) else {
            break;
        };
        let meta = match item {
            DisplayItem::Box(item) => {
                if let BoxRole::TableCell { table: Some(table) } = item.role
                    && draws_grid(item)
                {
                    list.grids.entry(table).or_default().push(at);
                }
                !item.generated && (item.anchor.is_some() || item.focus.is_some())
            }
            DisplayItem::Text(item) => item.link.is_some() || !item.anchors.is_empty(),
            DisplayItem::Island(item) => item.link.is_some(),
            DisplayItem::Control(_) | DisplayItem::Outline(_) => false,
        };
        if meta {
            list.meta.push(at);
        }
        let mut slot = |node: NodeId| {
            let next = u32::try_from(list.slots.len()).unwrap_or(u32::MAX);
            list.slots.entry(node).or_insert(next);
        };
        match item {
            DisplayItem::Box(item) if item.anchor.is_some() || item.focus.is_some() => {
                slot(item.node);
            }
            DisplayItem::Text(item) => {
                for (node, _) in &item.anchors {
                    slot(*node);
                }
            }
            _ => {}
        }
    }
    for link in &list.links {
        let next = u32::try_from(list.slots.len()).unwrap_or(u32::MAX);
        list.slots.entry(link.node).or_insert(next);
    }
    list.index_layers(tree.layers().len(), |item| match item {
        DisplayItem::Box(BoxItem { rect, .. })
        | DisplayItem::Control(ControlItem { rect, .. })
        | DisplayItem::Island(IslandItem { rect, .. }) => Some((rect.y, rect.bottom())),
        DisplayItem::Text(text) => {
            // A run takes a row inside its parent's rows: index it by both.
            let parent = tree
                .get(text.fragment)
                .and_then(|flat| flat.parent)
                .and_then(|parent| tree.get(parent));
            match parent {
                Some(parent) if parent.layer == text.layer => Some((
                    text.rect.y.min(parent.local.y),
                    text.rect.bottom().max(parent.local.bottom()),
                )),
                Some(_) => Some((f32::NEG_INFINITY, f32::INFINITY)),
                None => Some((text.rect.y, text.rect.bottom())),
            }
        }
        DisplayItem::Outline(_) => None,
    });
}

/// Whether a table cell draws any grid line (an edge that is visible and takes space).
fn draws_grid(item: &BoxItem) -> bool {
    let borders = &item.style.borders;
    let [top, right, bottom, left] = item.border_widths;
    [
        (borders.top, top),
        (borders.right, right),
        (borders.bottom, bottom),
        (borders.left, left),
    ]
    .iter()
    .any(|(edge, width)| edge.is_visible() && *width > 0.0)
}

/// The group opacity of every fragment: its own element's opacity times its ancestors'.
fn group_opacities(tree: &FragmentTree, source: &dyn PaintSource) -> Vec<f32> {
    let fragments = tree.fragments();
    let mut out = vec![1.0; fragments.len()];
    for (index, flat) in fragments.iter().enumerate() {
        let inherited = flat
            .parent
            .filter(|&parent| parent < index)
            .map_or(1.0, |parent| out[parent]);
        let own = match (&flat.fragment.kind, flat.node()) {
            (FragmentKind::Box | FragmentKind::InlineBox { .. }, Some(key)) => source
                .resolve(key)
                .map_or(1.0, |r| r.style.reset.opacity.clamp(0.0, 1.0)),
            _ => 1.0,
        };
        out[index] = inherited * own;
    }
    out
}

struct Builder<'a> {
    tree: &'a FragmentTree,
    source: &'a dyn PaintSource,
    list: DisplayList,
    /// The link each element belongs to (index into the list's links).
    links: BTreeMap<NodeKey, Option<u32>>,
    opacity: Vec<f32>,
}

fn is_table(style: &ComputedValues) -> bool {
    matches!(
        style.reset.display,
        Display::Normal {
            inside: DisplayInside::Table,
            ..
        }
    )
}

impl<'a> Builder<'a> {
    fn flat(&self, index: usize) -> &'a FlatFragment {
        let tree: &'a FragmentTree = self.tree;
        &tree.fragments()[index]
    }

    fn fragment(&mut self, index: usize) {
        let flat = self.flat(index);
        let Some(key) = flat.node() else {
            return;
        };
        match &flat.fragment.kind {
            FragmentKind::Box => self.element(index, key),
            FragmentKind::Text(_) => self.text(index),
            FragmentKind::InlineBox { .. } | FragmentKind::Line { .. } => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    // One place derives each element box and what follows it in paint order.
    fn element(&mut self, index: usize, key: NodeKey) {
        let Some(resolved) = self.source.resolve(key) else {
            return;
        };
        let Resolved {
            element,
            node,
            pseudo,
            style,
            heavy,
            bar,
        } = resolved;
        let flat = self.flat(index);
        let fragment = &flat.fragment;
        let real = pseudo.is_none();
        let visible = style.inherited.visibility == CssVisibility::Visible;
        let semantics = if real {
            self.source.semantics(element)
        } else {
            crate::source::Semantics::default()
        };
        let mut computed = conv::computed(style);
        if real {
            conv::weigh(heavy, &mut computed.borders);
        }
        // Translucent backgrounds blend with what their ancestors paint.
        if let Some(color) = computed.background.filter(|color| color.a < u8::MAX)
            && let Some(under) = self.backdrop(element, !real)
        {
            computed.background = Some(conv::composite(color, under));
        }
        let role = if matches!(
            style.reset.display,
            Display::Internal(DisplayInternal::TableCell)
        ) {
            BoxRole::TableCell {
                table: self.table_of(index),
            }
        } else if is_table(style) {
            BoxRole::Table {
                borders: conv::borders(style),
            }
        } else {
            BoxRole::Block
        };
        let legend = semantics
            .legend
            .and_then(|legend| self.tree.fragments_of(legend).first().copied());
        let opacity = self.opacity[index];
        let clip = flat.clip;
        let layer = flat.layer;
        self.list.items.push(DisplayItem::Box(BoxItem {
            fragment: index,
            node,
            generated: !real,
            visible,
            rect: flat.local,
            content: flat.local_content_rect(),
            clip,
            layer,
            border_widths: [
                fragment.border.top,
                fragment.border.right,
                fragment.border.bottom,
                fragment.border.left,
            ],
            style: computed,
            radii: conv::radii(style, flat.local.width),
            role,
            bar: bar.filter(|_| real),
            anchor: semantics.anchor,
            focus: semantics.focus,
            legend,
            opacity,
        }));
        if !real || !visible {
            return;
        }
        let r = &style.reset;
        if !r.outline_style.is_none_or_hidden() && r.outline_width > 0.0 {
            self.list.items.push(DisplayItem::Outline(OutlineItem {
                fragment: index,
                node,
                rect: flat.local,
                width: r.outline_width,
                offset: r.outline_offset,
                line: conv::line_style(r.outline_style),
                color: conv::rgba(&style.resolve_color(&r.outline_color)),
                focus_ring: false,
                clip,
                layer,
                opacity,
            }));
        }
        if semantics.focused {
            self.list.items.push(DisplayItem::Outline(OutlineItem {
                fragment: index,
                node,
                rect: flat.local,
                width: 2.0,
                offset: 1.0,
                line: LineStyle::Solid,
                color: None,
                focus_ring: true,
                clip,
                layer,
                opacity: 1.0,
            }));
        }
        let font_size = style.inherited.font_size;
        if semantics.is_legend {
            // The legend interrupts the fieldset's top edge: blank cells under it, with its
            // text painted over them.
            self.list.items.push(DisplayItem::Control(ControlItem {
                fragment: index,
                node,
                rect: flat.local,
                text: ControlText::Blank,
                style: TextStyle::default(),
                clip,
                layer,
                font_size,
                opacity,
            }));
        }
        if let Some(content) = self.source.island(element) {
            let link = self.link_of(element);
            self.list.items.push(DisplayItem::Island(IslandItem {
                fragment: index,
                node,
                island: bmux_html_models::IslandId(node.0),
                rect: flat.local_content_rect(),
                kind: content.kind,
                intrinsic: content.intrinsic,
                source: content.source,
                alt: content.alt,
                caption: content.caption,
                link,
                clip,
                layer,
                opacity,
            }));
            return;
        }
        for control in self.source.controls(element) {
            let mut text_style = self.text_style(key, element);
            let text = match control {
                ControlContent::Text { text, placeholder } => {
                    // Placeholders are told apart from values by slant.
                    text_style.italic |= placeholder;
                    ControlText::Text(text)
                }
                ControlContent::Range(fraction) => ControlText::Range(fraction),
            };
            self.list.items.push(DisplayItem::Control(ControlItem {
                fragment: index,
                node,
                rect: flat.local_content_rect(),
                text,
                style: text_style,
                clip,
                layer,
                font_size,
                opacity,
            }));
        }
    }

    /// The nearest table element (by fragments) above a cell fragment.
    fn table_of(&self, index: usize) -> Option<bmux_html_models::NodeId> {
        let mut at = self.flat(index).parent;
        while let Some(parent) = at {
            let flat = self.flat(parent);
            if let Some(key) = flat.node()
                && let Some(resolved) = self.source.resolve(key)
                && resolved.pseudo.is_none()
                && is_table(resolved.style)
            {
                return Some(resolved.node);
            }
            at = flat.parent;
        }
        None
    }

    /// The colour painted behind `element`'s content by the backgrounds of its ancestors
    /// (and its own, when `inclusive`), composited down to the first opaque one.
    fn backdrop(&self, element: NodeKey, inclusive: bool) -> Option<Rgba> {
        let mut layers = Vec::new();
        let mut at = if inclusive {
            Some(element)
        } else {
            self.source.parent(element)
        };
        while let Some(node) = at {
            if let Some(style) = self.source.style(node)
                && let Some(color) = conv::background(style)
            {
                layers.push(color);
                if color.a == u8::MAX {
                    break;
                }
            }
            at = self.source.parent(node);
        }
        let mut layers = layers.into_iter().rev();
        let first = layers.next()?;
        Some(layers.fold(first, |under, color| conv::composite(color, under)))
    }

    /// Text attributes for text styled by `key` inside the block `context`: the key's own
    /// attributes, decorations propagated from ancestors up to the block, and monospace from
    /// code-like ancestors.
    fn text_style(&self, key: NodeKey, context: NodeKey) -> TextStyle {
        let Some(resolved) = self.source.resolve(key) else {
            return TextStyle::default();
        };
        let mut text = conv::own_text_style(resolved.style);
        let mut at = Some(resolved.element);
        while let Some(node) = at {
            if (node != resolved.element || resolved.pseudo.is_some())
                && let Some(style) = self.source.style(node)
            {
                let decoration = style.reset.text_decoration_line.0;
                text.underline |= decoration & TextDecorationLine::UNDERLINE.0 != 0;
                text.strikethrough |= decoration & TextDecorationLine::LINE_THROUGH.0 != 0;
                text.overline |= decoration & TextDecorationLine::OVERLINE.0 != 0;
            }
            if self.source.code_like(node) {
                text.monospace = true;
            }
            if node == context {
                break;
            }
            at = self.source.parent(node);
        }
        text
    }

    /// The background painted behind inline text styled by `key`: the nearest inline
    /// ancestor (below the block `context`) with a background.
    fn inline_background(&self, key: NodeKey, context: NodeKey) -> Option<Rgba> {
        let resolved = self.source.resolve(key)?;
        if resolved.pseudo.is_some()
            && let Some(color) = conv::background(resolved.style)
        {
            return Some(color);
        }
        let mut at = Some(resolved.element);
        while let Some(node) = at {
            if node == context {
                return None;
            }
            if let Some(color) = self.source.style(node).and_then(conv::background) {
                return Some(color);
            }
            at = self.source.parent(node);
        }
        None
    }

    fn run_style(&self, key: NodeKey, context: NodeKey) -> (TextStyle, Option<Rgba>) {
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
            && let Some(resolved) = self.source.resolve(key)
            && let Some(under) = style.1.or_else(|| self.backdrop(resolved.element, true))
        {
            style.0.color = Some(conv::composite(color, under));
        }
        style
    }

    /// The link (index into the list's links) an element belongs to.
    fn link_of(&mut self, start: NodeKey) -> Option<u32> {
        if let Some(cached) = self.links.get(&start) {
            return *cached;
        }
        let mut found = None;
        let mut at = Some(start);
        while let Some(node) = at {
            if let Some(href) = self.source.link_href(node) {
                let id = self.source.node_id(node);
                let index = self
                    .list
                    .links
                    .iter()
                    .position(|link| link.node == id)
                    .unwrap_or_else(|| {
                        self.list.links.push(Link { node: id, href });
                        self.list.links.len() - 1
                    });
                found = u32::try_from(index).ok();
                break;
            }
            at = self.source.parent(node);
        }
        self.links.insert(start, found);
        found
    }

    /// The key whose style a text fragment uses (an element or pseudo-element), the block
    /// whose inline formatting context holds it, and that block's fragment.
    fn text_owners(&self, index: usize) -> Option<(NodeKey, NodeKey, usize)> {
        let mut style_key = None;
        let mut at = self.flat(index).parent;
        while let Some(parent) = at {
            let flat = self.flat(parent);
            match (&flat.fragment.kind, flat.node()) {
                (FragmentKind::InlineBox { .. }, Some(key)) if style_key.is_none() => {
                    style_key = Some(key);
                }
                (FragmentKind::Box, Some(key)) => {
                    let context = self.source.resolve(key)?.element;
                    return Some((style_key.unwrap_or(key), context, parent));
                }
                _ => {}
            }
            at = flat.parent;
        }
        None
    }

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
        let Some(resolved) = self.source.resolve(style_key) else {
            return;
        };
        if resolved.style.inherited.visibility != CssVisibility::Visible {
            return;
        }
        let marker = resolved.pseudo == Some(Pseudo::Marker)
            || self
                .source
                .resolve(text_key)
                .is_some_and(|r| r.pseudo == Some(Pseudo::Marker));
        let (style, background) = self.run_style(style_key, context);
        let link = if marker {
            None
        } else {
            self.link_of(resolved.element)
        };
        let mut anchors = Vec::new();
        if !marker {
            // Inline elements carrying an id are fragment targets.
            let mut at = Some(resolved.element);
            while let Some(node) = at {
                if node == context {
                    break;
                }
                if let Some(name) = self.source.id_attribute(node) {
                    anchors.push((self.source.node_id(node), name));
                }
                at = self.source.parent(node);
            }
        }
        let context_flat = self.flat(context_index);
        let ellipsis = self
            .source
            .style(context)
            .filter(|style| {
                style.reset.overflow_x != bmux_css::properties::keywords::Overflow::Visible
                    && conv::ellipsis(style)
            })
            .map(|_| context_flat.local_padding_rect());
        let context_node = self.source.node_id(context);
        self.list.items.push(DisplayItem::Text(TextItem {
            fragment: index,
            node: resolved.node,
            context: context_node,
            context_content: context_flat.local_content_rect(),
            context_layer: context_flat.layer,
            rect: flat.local,
            baseline: text.baseline,
            text: text.text.clone(),
            range: text.range.clone(),
            rtl: text.rtl,
            style,
            background,
            link,
            marker,
            anchors,
            ellipsis,
            clip: flat.clip,
            layer: flat.layer,
            font_size: resolved.style.inherited.font_size,
            opacity: self.opacity[index],
        }));
    }
}
