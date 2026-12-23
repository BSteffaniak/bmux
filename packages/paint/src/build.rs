//! Building the display list from a fragment tree.
//!
//! Each fragment's items are built on their own (and rebuilt only when the fragment or its
//! paint changes, [`update`]): element fragments become [`BoxItem`]s (followed by their
//! control text, island or outline), text fragments become [`TextItem`]s with their
//! propagated decorations, inline backgrounds and links. Everything document-specific comes
//! from the [`PaintSource`].

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::Visibility as CssVisibility;
use bmux_css::properties::values::{Display, DisplayInside, DisplayInternal, TextDecorationLine};
use bmux_html_models::{ComputedStyle, LineStyle, NodeId, Rgba, TextStyle};
use bmux_layout::fragment::FragmentKind;
use bmux_layout::geom::{Point, Rect};
use bmux_layout::input::NodeKey;
use bmux_layout::tree::{FlatFragment, FragmentTree, TreeChanges};

use crate::list::{
    BoxItem, BoxRole, ControlItem, ControlText, DisplayItem, DisplayList, IslandItem, Link,
    NodeItems, OutlineItem, TextItem, VerticalText,
};
use crate::source::{ControlContent, PaintSource, Pseudo, Resolved};
use crate::style::{self as conv};
use crate::table::KeyTable;

/// Build the display list of a laid-out document.
#[must_use]
pub fn build(tree: &FragmentTree, source: &dyn PaintSource) -> DisplayList {
    let mut list = DisplayList::default();
    let all: Vec<usize> = tree.fragments().map(|(index, _)| index).collect();
    update(
        &mut list,
        tree,
        source,
        &TreeChanges {
            changed: all,
            freed: Vec::new(),
        },
        &[],
    );
    list
}

/// The display list of a laid-out document with no item built yet: every fragment is
/// stale until [`realize`] builds what a paint needs ([`update_deferred`]).
#[must_use]
pub fn build_deferred(tree: &FragmentTree) -> DisplayList {
    let mut list = DisplayList::default();
    let all: Vec<usize> = tree.fragments().map(|(index, _)| index).collect();
    update_deferred(
        &mut list,
        tree,
        &TreeChanges {
            changed: all,
            freed: Vec::new(),
        },
        &[],
    );
    list
}

/// Bring `list` up to date with `tree` after [`FragmentTree::update`].
///
/// This rebuilds the items of the fragments `changes` lists as new or changed and of the
/// fragments in `dirty` (whose paint changed without a new fragment: a restyle, an
/// attribute, focus), and drops those of freed fragments. Everything else is kept,
/// wherever layout moved it.
pub fn update(
    list: &mut DisplayList,
    tree: &FragmentTree,
    source: &dyn PaintSource,
    changes: &TreeChanges,
    dirty: &[usize],
) {
    update_with(list, tree, Some(source), changes, dirty, true);
}

/// [`update`] without building the items: the fragments it would rebuild become stale.
///
/// Stale fragments are assumed to hold metadata, and [`realize`] builds the ones a paint
/// or a query reaches: a layout at a new width so builds the items of what shows only.
pub fn update_deferred(
    list: &mut DisplayList,
    tree: &FragmentTree,
    changes: &TreeChanges,
    dirty: &[usize],
) {
    update_with(list, tree, None, changes, dirty, true);
}

/// Build the items of the stale fragments among `indices`.
pub fn realize(
    list: &mut DisplayList,
    tree: &FragmentTree,
    source: &dyn PaintSource,
    indices: &[usize],
) {
    let stale: Vec<usize> = indices
        .iter()
        .copied()
        .filter(|&index| list.nodes.get(index).is_some_and(|node| node.stale))
        .collect();
    if stale.is_empty() {
        return;
    }
    update_with(
        list,
        tree,
        Some(source),
        &TreeChanges {
            changed: stale,
            freed: Vec::new(),
        },
        &[],
        false,
    );
}

/// Build the items of every stale fragment (whole-document projections and queries).
pub fn realize_all(list: &mut DisplayList, tree: &FragmentTree, source: &dyn PaintSource) {
    let stale: Vec<usize> = list
        .nodes
        .iter()
        .enumerate()
        .filter(|(index, node)| node.stale && tree.get(*index).is_some())
        .map(|(index, _)| index)
        .collect();
    realize(list, tree, source, &stale);
}

/// Build the items of the stale fragments that may add metadata (focus targets, anchors,
/// links): whole-document metadata queries read only those.
///
/// A fragment whose key's items were built while the source's
/// [`PaintSource::memo_epoch`] held, and added no metadata, stays stale (it adds none at
/// any position), as do fragments that build no items; every other stale fragment is
/// built.
pub fn realize_metadata(list: &mut DisplayList, tree: &FragmentTree, source: &dyn PaintSource) {
    let epoch = source.memo_epoch();
    let known = epoch.is_some() && list.memo.epoch == epoch;
    let (metas, generation) = (&list.memo.meta, list.memo.generation);
    let stale: Vec<usize> = list
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.stale)
        .filter_map(|(index, node)| {
            let flat = tree.get(index)?;
            // Fragments that build no items (lines, inline boxes, groups, anonymous boxes)
            // add nothing either.
            let key = item_key(flat)?;
            let skip = known
                && match node.hint.0 {
                    // The slot's last build, of the same key under this memo.
                    Some((built, at, meta)) if built == key && at == generation => !meta,
                    _ => metas.get(&key) == Some(&false),
                };
            (!skip).then_some(index)
        })
        .collect();
    realize(list, tree, source, &stale);
}

/// The key under which [`Memo::meta`] notes whether a fragment's items add metadata: that
/// depends on the document alone (the key's element or text node, its style and its
/// ancestors), not on where the fragment is, for the fragments that build items.
fn item_key(flat: &FlatFragment) -> Option<NodeKey> {
    matches!(
        flat.fragment.kind,
        FragmentKind::Box | FragmentKind::Text(_)
    )
    .then(|| flat.node())
    .flatten()
}

/// Whether any fragment's items are not built yet.
#[must_use]
pub fn has_stale(list: &DisplayList) -> bool {
    list.nodes.iter().any(|node| node.stale)
}

/// [`update`] (or, without a source, [`update_deferred`]); `structural` when `changes`
/// may have changed the tree's fragments (not only built stale fragments' items).
fn update_with(
    list: &mut DisplayList,
    tree: &FragmentTree,
    source: Option<&dyn PaintSource>,
    changes: &TreeChanges,
    dirty: &[usize],
    structural: bool,
) {
    let _stage = bmux_layout::probe::stage(bmux_layout::probe::Stage::Items);
    let size = tree.document_size();
    list.width = size.width;
    list.height = size.height;
    if list.nodes.len() < tree.capacity() {
        list.nodes.resize_with(tree.capacity(), NodeItems::default);
    }
    // The tree-order list of metadata fragments changes only when a fragment with metadata
    // is rebuilt, gains it or goes.
    let mut meta_moved = false;
    for &index in &changes.freed {
        if index < list.nodes.len() {
            list.clear_items(index);
        }
        if let Some(node) = list.nodes.get_mut(index) {
            meta_moved |= node.meta_below;
            node.stale = false;
            node.meta = false;
            node.meta_below = false;
            node.meta_children.clear();
            node.meta_all = false;
            node.generation = node.generation.wrapping_add(1);
            node.subtree = node.subtree.wrapping_add(1);
        }
    }
    let mut rebuild: Vec<usize> = changes
        .changed
        .iter()
        .chain(dirty)
        .copied()
        .filter(|&index| tree.get(index).is_some())
        .collect();
    rebuild.sort_unstable();
    rebuild.dedup();
    let Some(source) = source else {
        defer(list, tree, changes, dirty, &rebuild, meta_moved);
        return;
    };
    let epoch = source.memo_epoch();
    if epoch.is_none() || list.memo.epoch != epoch || !dirty.is_empty() {
        list.memo.clear();
        list.memo.epoch = epoch;
    }
    let mut memo = std::mem::take(&mut list.memo);
    let mut builder = Builder {
        tree,
        source,
        list,
        out: Vec::new(),
        links: std::mem::take(&mut memo.links),
        opacity: Vec::new(),
        runs: std::mem::take(&mut memo.runs),
        elements: std::mem::take(&mut memo.elements),
    };
    let mut metas = std::mem::take(&mut memo.meta);
    builder.list.reserve_items(rebuild.len());
    let mut items = Vec::new();
    // The fragments whose metadata flag the build changed.
    let mut flipped = Vec::new();
    for &index in &rebuild {
        builder.out.clear();
        // A provisionally placed box paints nothing until a layout places it.
        let placed = tree.get(index).filter(|flat| !flat.provisional);
        if placed.is_some() {
            builder.fragment(index);
        }
        std::mem::swap(&mut items, &mut builder.out);
        let meta = items.iter().any(adds_metadata);
        let key = placed.and_then(item_key);
        if let Some(key) = key {
            metas.insert(key, meta);
        }
        for item in &items {
            builder.slots_of(item);
        }
        builder.list.set_items(index, &mut items);
        let node = &mut builder.list.nodes[index];
        if node.meta != meta {
            meta_moved = true;
            flipped.push(index);
        }
        node.stale = false;
        node.meta = meta;
        node.hint = crate::list::MetaHint(key.map(|key| (key, memo.generation, meta)));
        node.generation = node.generation.wrapping_add(1);
    }
    memo.links = std::mem::take(&mut builder.links);
    memo.runs = std::mem::take(&mut builder.runs);
    memo.elements = std::mem::take(&mut builder.elements);
    memo.meta = metas;
    list.memo = memo;
    meta_moved |= if structural {
        refresh_meta_below(list, tree, &rebuild, &changes.freed)
    } else {
        refresh_built(list, tree, &rebuild, &flipped)
    };
    if meta_moved {
        list.meta_order.reset();
    }
    list.compact();
}

/// The deferred part of [`update_with`]: the fragments it would rebuild become stale.
fn defer(
    list: &mut DisplayList,
    tree: &FragmentTree,
    changes: &TreeChanges,
    dirty: &[usize],
    rebuild: &[usize],
    mut meta_moved: bool,
) {
    if !dirty.is_empty() {
        list.memo.clear();
    }
    // Deferred: the items wait for `realize`; until then the fragments may hold metadata.
    for &index in rebuild {
        list.clear_items(index);
        let node = &mut list.nodes[index];
        meta_moved |= !node.meta;
        node.stale = true;
        node.meta = true;
        node.generation = node.generation.wrapping_add(1);
    }
    if changes.freed.is_empty() && rebuild.len() == tree.fragments().count() {
        // Every fragment (a new tree): all may hold metadata, in one pass.
        for (index, flat) in tree.fragments() {
            let node = &mut list.nodes[index];
            node.meta_below = true;
            node.meta_children.clear();
            node.meta_all = !flat.children.is_empty();
            node.subtree = node.subtree.wrapping_add(1);
        }
        list.meta_order.reset();
        list.compact();
        return;
    }
    meta_moved |= refresh_meta_below(list, tree, rebuild, &changes.freed);
    if meta_moved {
        list.meta_order.reset();
    }
    list.compact();
}

/// The fragments with metadata items in tree order, found through the fragments with
/// metadata below them.
pub fn meta_order(list: &DisplayList, tree: &FragmentTree) -> Vec<usize> {
    let mut out = Vec::new();
    if tree.get(0).is_none() {
        return out;
    }
    let mut stack = vec![0];
    while let Some(index) = stack.pop() {
        let Some(node) = list.nodes.get(index) else {
            continue;
        };
        if node.meta {
            out.push(index);
        }
        let Some(flat) = tree.get(index) else {
            continue;
        };
        stack.extend(node.meta_children(&flat.children).iter().rev().copied());
    }
    out
}

/// Whether an item adds snapshot metadata wherever it is.
pub const fn adds_metadata(item: &DisplayItem) -> bool {
    match item {
        DisplayItem::Box(item) => {
            !item.generated && (item.anchor.is_some() || item.focus.is_some())
        }
        DisplayItem::Text(item) => item.link.is_some() || !item.anchors.is_empty(),
        DisplayItem::Island(item) => item.link.is_some(),
        DisplayItem::Control(_) | DisplayItem::Outline(_) => false,
    }
}

/// Recompute which fragments have metadata items below them: the rebuilt fragments and
/// every ancestor of them and of the freed ones' parents, deepest first. Returns whether
/// the fragments with metadata below any of them changed.
fn refresh_meta_below(
    list: &mut DisplayList,
    tree: &FragmentTree,
    rebuilt: &[usize],
    freed: &[usize],
) -> bool {
    // Most of the tree (a new layout at another width): one pass over all of it.
    if rebuilt.len() + freed.len() > tree.capacity() / 4 {
        return refresh_all_meta_below(list, tree);
    }
    let mut moved = false;
    let mut depth_of: BTreeMap<usize, usize> = BTreeMap::new();
    for &start in rebuilt.iter().chain(freed) {
        let mut at = tree.get(start).map(|_| start);
        while let Some(index) = at {
            if depth_of.contains_key(&index) {
                break;
            }
            // Through groups: their children lists hold the children.
            let mut depth = 0;
            let mut up = tree.holder(index);
            while let Some(parent) = up {
                depth += 1;
                up = tree.holder(parent);
            }
            depth_of.insert(index, depth);
            at = tree.holder(index);
        }
    }
    let mut order: Vec<(usize, usize)> = depth_of.into_iter().map(|(i, d)| (d, i)).collect();
    order.sort_unstable_by(|a, b| b.cmp(a));
    for (_, index) in order {
        let Some(flat) = tree.get(index) else {
            continue;
        };
        let children: Vec<usize> = flat
            .children
            .iter()
            .copied()
            .filter(|&child| list.nodes.get(child).is_some_and(|n| n.meta_below))
            .collect();
        let node = &mut list.nodes[index];
        node.subtree = node.subtree.wrapping_add(1);
        node.meta_below = node.meta || !children.is_empty();
        if node.meta_children(&flat.children) != children.as_slice() {
            moved = true;
        }
        if node.meta_all || node.meta_children != children {
            node.meta_children = children;
        }
        node.meta_all = false;
    }
    moved
}

/// [`refresh_meta_below`] after building the items of stale fragments (`rebuilt`) of the
/// tree they were deferred in: what has metadata below changes only above those whose own
/// flag flipped (`flipped`), while every rebuilt fragment's subtree is newer.
fn refresh_built(
    list: &mut DisplayList,
    tree: &FragmentTree,
    rebuilt: &[usize],
    flipped: &[usize],
) -> bool {
    if rebuilt.len() > tree.capacity() / 4 {
        return refresh_all_meta_below(list, tree);
    }
    for &start in rebuilt {
        let mut at = Some(start);
        while let Some(index) = at {
            let node = &mut list.nodes[index];
            node.subtree = node.subtree.wrapping_add(1);
            at = tree.holder(index);
        }
    }
    refresh_meta_below(list, tree, flipped, &[])
}

/// [`refresh_meta_below`] for every fragment, children before parents (post-order).
fn refresh_all_meta_below(list: &mut DisplayList, tree: &FragmentTree) -> bool {
    let mut moved = false;
    let mut children: Vec<usize> = Vec::new();
    let mut stack: Vec<(usize, bool)> = vec![(0, false)];
    while let Some((index, done)) = stack.pop() {
        let Some(flat) = tree.get(index) else {
            continue;
        };
        if !done {
            stack.push((index, true));
            stack.extend(flat.children.iter().rev().map(|&child| (child, false)));
            continue;
        }
        children.clear();
        children.extend(
            flat.children
                .iter()
                .copied()
                .filter(|&child| list.nodes.get(child).is_some_and(|n| n.meta_below)),
        );
        let node = &mut list.nodes[index];
        node.subtree = node.subtree.wrapping_add(1);
        node.meta_below = node.meta || !children.is_empty();
        if node.meta_children(&flat.children) != children.as_slice() {
            moved = true;
        }
        if node.meta_all || node.meta_children != children {
            node.meta_children.clone_from(&children);
        }
        node.meta_all = false;
    }
    moved
}

/// Whether a table cell draws any grid line (an edge that is visible and takes space).
pub fn draws_grid(item: &BoxItem) -> bool {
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

struct Builder<'a> {
    tree: &'a FragmentTree,
    source: &'a dyn PaintSource,
    list: &'a mut DisplayList,
    /// The items of the fragment being built.
    out: Vec<DisplayItem>,
    /// The link each element belongs to (index into the list's links).
    links: KeyTable<NodeKey, Option<u32>>,
    /// Group opacities by fragment index, as they are needed (`NaN`: not yet).
    opacity: Vec<f32>,
    /// What every text fragment of a text node styled by a key in a block shares, by
    /// (text node, style key, block): the lines of one text all paint alike.
    runs: KeyTable<(NodeKey, NodeKey, NodeKey), Option<RunShared>>,
    /// What every fragment of an element key shares ([`ElementShared`]).
    elements: KeyTable<NodeKey, ElementShared>,
}

/// What display list builds derived from the source, kept across builds while
/// [`PaintSource::memo_epoch`] holds and no fragment's paint was marked dirty.
#[derive(Debug, Clone, Default)]
pub struct Memo {
    epoch: Option<u64>,
    runs: KeyTable<(NodeKey, NodeKey, NodeKey), Option<RunShared>>,
    links: KeyTable<NodeKey, Option<u32>>,
    elements: KeyTable<NodeKey, ElementShared>,
    /// Whether the items of a key's fragments add metadata (focus targets, anchors, links).
    meta: KeyTable<NodeKey, bool>,
    /// Set by every [`Self::clear`] to a value no memo had before (memos move between
    /// lists, [`DisplayList::inherit`]): what was noted at another generation is stale.
    /// Zero: never cleared (holds nothing).
    pub(crate) generation: u64,
}

/// The source of [`Memo::generation`]s: unique across memos.
static GENERATIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl PartialEq for Memo {
    /// Memos are caches: lists that hold the same items are equal whatever they keep.
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Memo {
    fn clear(&mut self) {
        self.epoch = None;
        self.generation = GENERATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.runs.clear();
        self.links.clear();
        self.elements.clear();
        self.meta.clear();
    }
}

/// What an element box's item takes from its element and style alone: its semantics
/// ([`crate::source::Semantics`]), converted style and table role.
#[derive(Debug, Clone)]
struct ElementShared {
    anchor: Option<Arc<str>>,
    focus: Option<(bmux_html_models::FocusRole, i32)>,
    legend: Option<NodeKey>,
    is_legend: bool,
    focused: bool,
    computed: ComputedStyle,
    role: BoxRole,
}

/// What a text fragment's item takes from its node, style and block ([`Builder::runs`]).
#[derive(Debug, Clone)]
struct RunShared {
    node: NodeId,
    style: TextStyle,
    background: Option<Rgba>,
    link: Option<u32>,
    marker: bool,
    anchors: Vec<(NodeId, Arc<str>)>,
    ellipsis: bool,
    context: NodeId,
    font_size: f32,
    /// How vertical lines set the text (when its fragments run vertically).
    orientation: VerticalText,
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
        tree.get(index).expect("a live fragment")
    }

    /// The group opacity of a fragment: its own element's opacity times its ancestors'.
    fn opacity(&mut self, index: usize) -> f32 {
        if let Some(&cached) = self.opacity.get(index)
            && !cached.is_nan()
        {
            return cached;
        }
        let flat = self.flat(index);
        let inherited = flat.parent.map_or(1.0, |parent| self.opacity(parent));
        let own = match (&flat.fragment.kind, flat.node()) {
            (FragmentKind::Box | FragmentKind::InlineBox { .. }, Some(key)) => self
                .source
                .resolve(key)
                .map_or(1.0, |r| r.style.reset.opacity.clamp(0.0, 1.0)),
            _ => 1.0,
        };
        let value = inherited * own;
        if self.opacity.len() <= index {
            self.opacity
                .resize(self.tree.capacity().max(index + 1), f32::NAN);
        }
        self.opacity[index] = value;
        value
    }

    /// Give the nodes an item may mark (anchors, focus targets, links) their slots.
    fn slots_of(&mut self, item: &DisplayItem) {
        let mut nodes: Vec<NodeId> = Vec::new();
        match item {
            DisplayItem::Box(item) if item.anchor.is_some() || item.focus.is_some() => {
                nodes.push(item.node);
            }
            DisplayItem::Text(item) => nodes.extend(item.anchors.iter().map(|(node, _)| *node)),
            _ => {}
        }
        let link = match item {
            DisplayItem::Text(item) => item.link,
            DisplayItem::Island(item) => item.link,
            _ => None,
        };
        if let Some(link) = link.and_then(|link| self.list.link(link)) {
            nodes.push(link.node);
        }
        for node in nodes {
            let next = u32::try_from(self.list.slots.len()).unwrap_or(u32::MAX);
            self.list.slots.entry(node).or_insert(next);
        }
    }

    fn fragment(&mut self, index: usize) {
        let flat = self.flat(index);
        let Some(key) = flat.node() else {
            return;
        };
        match &flat.fragment.kind {
            FragmentKind::Box => self.element(index, key),
            FragmentKind::Text(_) => self.text(index),
            FragmentKind::InlineBox { .. } | FragmentKind::Line { .. } | FragmentKind::Group => {}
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
        let local = Rect::from_origin_size(Point::ZERO, fragment.size);
        let local_content = local.deflate(&fragment.border).deflate(&fragment.padding);
        let real = pseudo.is_none();
        let visible = style.inherited.visibility == CssVisibility::Visible;
        if self.elements.get(&key).is_none() {
            let shared = self.element_shared(index, element, style, heavy, real);
            self.elements.insert(key, shared);
        }
        let Some(shared) = self.elements.get(&key) else {
            return;
        };
        let ElementShared {
            anchor,
            focus,
            legend,
            is_legend,
            focused,
            computed,
            role,
        } = shared.clone();
        let legend = legend.and_then(|legend| self.tree.fragments_of(legend).first().copied());
        let opacity = self.opacity(index);
        let clip = flat.clip;
        let layer = flat.layer;
        self.out.push(DisplayItem::Box(BoxItem {
            fragment: index,
            node,
            generated: !real,
            visible,
            rect: local,
            content: local_content,
            clip,
            layer,
            border_widths: [
                fragment.border.top,
                fragment.border.right,
                fragment.border.bottom,
                fragment.border.left,
            ],
            style: computed,
            radii: conv::radii(style, local.width),
            role,
            bar: bar.filter(|_| real),
            anchor,
            focus,
            legend,
            opacity,
        }));
        if !real || !visible {
            return;
        }
        let r = &style.reset;
        if !r.outline_style.is_none_or_hidden() && r.outline_width > 0.0 {
            self.out.push(DisplayItem::Outline(OutlineItem {
                fragment: index,
                node,
                rect: local,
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
        if focused {
            self.out.push(DisplayItem::Outline(OutlineItem {
                fragment: index,
                node,
                rect: local,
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
        if is_legend {
            // The legend interrupts the fieldset's top edge: blank cells under it, with its
            // text painted over them.
            self.out.push(DisplayItem::Control(ControlItem {
                fragment: index,
                node,
                rect: local,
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
            self.out.push(DisplayItem::Island(IslandItem {
                fragment: index,
                node,
                island: bmux_html_models::IslandId(node.0),
                rect: local_content,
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
            self.out.push(DisplayItem::Control(ControlItem {
                fragment: index,
                node,
                rect: local_content,
                text,
                style: text_style,
                clip,
                layer,
                font_size,
                opacity,
            }));
        }
    }

    /// What every fragment of an element (or pseudo-element) paints alike: semantics, its
    /// converted style with translucent backgrounds composited, and its table role.
    fn element_shared(
        &self,
        index: usize,
        element: NodeKey,
        style: &ComputedValues,
        heavy: [bool; 4],
        real: bool,
    ) -> ElementShared {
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
        ElementShared {
            anchor: semantics.anchor.as_deref().map(Arc::from),
            focus: semantics.focus,
            legend: semantics.legend,
            is_legend: semantics.is_legend,
            focused: semantics.focused,
            computed,
            role,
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
                let index = if let Some(&index) = self.list.link_index.get(&id) {
                    // The element's href may have changed.
                    if let Some(link) = self.list.links.get_mut(index as usize)
                        && *link.href != *href
                    {
                        link.href = Arc::from(href);
                    }
                    index
                } else {
                    self.list.links.push(Link {
                        node: id,
                        href: Arc::from(href),
                    });
                    let index = u32::try_from(self.list.links.len() - 1).unwrap_or(u32::MAX);
                    self.list.link_index.insert(id, index);
                    index
                };
                found = Some(index);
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
        let memo = (text_key, style_key, context);
        let shared = if let Some(shared) = self.runs.get(&memo) {
            shared.clone()
        } else {
            let shared = self.run_shared(text_key, style_key, context);
            self.runs.insert(memo, shared.clone());
            shared
        };
        let Some(RunShared {
            node,
            style,
            background,
            link,
            marker,
            anchors,
            ellipsis,
            context: context_node,
            font_size,
            orientation,
        }) = shared
        else {
            return;
        };
        let opacity = self.opacity(index);
        self.out.push(DisplayItem::Text(TextItem {
            fragment: index,
            node,
            context: context_node,
            context_fragment: context_index,
            rect: Rect::from_origin_size(Point::ZERO, flat.fragment.size),
            baseline: text.baseline,
            text: text.text.clone(),
            range: text.range.clone(),
            rtl: text.rtl,
            vertical: text.vertical.then_some(orientation),
            style,
            background,
            link,
            marker,
            anchors,
            ellipsis,
            clip: flat.clip,
            layer: flat.layer,
            font_size,
            opacity,
        }));
    }

    /// What every fragment of text node `text_key` styled by `style_key` in the block
    /// `context` paints alike; `None` when it paints nothing (hidden).
    fn run_shared(
        &mut self,
        text_key: NodeKey,
        style_key: NodeKey,
        context: NodeKey,
    ) -> Option<RunShared> {
        let resolved = self.source.resolve(style_key)?;
        if resolved.style.inherited.visibility != CssVisibility::Visible {
            return None;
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
                    anchors.push((self.source.node_id(node), Arc::from(name)));
                }
                at = self.source.parent(node);
            }
        }
        let ellipsis = self.source.style(context).is_some_and(|style| {
            style.reset.overflow_x != bmux_css::properties::keywords::Overflow::Visible
                && conv::ellipsis(style)
        });
        Some(RunShared {
            node: resolved.node,
            style,
            background,
            link,
            marker,
            anchors,
            ellipsis,
            context: self.source.node_id(context),
            font_size: resolved.style.inherited.font_size,
            orientation: match bmux_layout::text::upright_orientation(resolved.style) {
                Some(bmux_css::properties::keywords::TextOrientation::Upright) => {
                    VerticalText::Upright
                }
                Some(_) => VerticalText::Mixed,
                None => VerticalText::Sideways,
            },
        })
    }
}
