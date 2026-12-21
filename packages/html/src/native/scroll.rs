//! Scroll containers (CSS Overflow 3, CSSOM View).
//!
//! The host scrolls the document: the viewport is the root scroller, and the root
//! element's (or the body's) `overflow` propagates to it (`bmux_layout` makes that element
//! `visible`). Every other element with `overflow` other than `visible` / `clip` is a scroll
//! container the page scrolls itself: offsets live here in CSS px, clamped to each
//! container's scrollable overflow in the painted (cell) layout. The painted layout
//! applies them rounded to whole cells; script geometry applies them as they are.
//!
//! Changing an offset flattens the latest fragment tree again ([`FragmentTree::rescrolled`])
//! so hit tests follow at once; the next layout repaints from it without laying out.

use bmux_css::properties::keywords::Overflow;
use bmux_layout::geom::{Point, Rect};
use bmux_layout::input::NodeKey;
use bmux_layout::snap::{CellSize, snap_rect};
use bmux_layout::tree::{FragmentTree, ScrollState};

use super::NativePage;
use super::dom::ext;
use super::style::split_key;
use crate::models::{CellPoint, CellRect, NodeId, ScrollContainer};
use crate::seams::{ScrollAlign, ScrollPort};

/// A snapped cell rectangle as facade cells (clamped to the canvas).
pub(super) fn to_cells(rect: bmux_layout::snap::CellRect) -> CellRect {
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

/// Whether the user may scroll along an axis with this `overflow` (`hidden` scrolls only
/// from scripts).
const fn user_scrollable(overflow: Overflow) -> bool {
    matches!(overflow, Overflow::Auto | Overflow::Scroll)
}

/// Offsets rounded to whole cells, as the painted layout shows them.
pub(super) fn painted(scroll: &ScrollState, cell: CellSize) -> ScrollState {
    let snap = |value: f32, size: f32| (value / size).round() * size;
    ScrollState {
        viewport: Point::ZERO,
        containers: scroll
            .containers
            .iter()
            .map(|(&key, offset)| {
                (
                    key,
                    Point::new(snap(offset.x, cell.width), snap(offset.y, cell.height)),
                )
            })
            .collect(),
    }
}

/// Clamp `scroll` to the scroll ranges of `tree`, dropping elements that are no longer
/// scroll containers. Returns whether anything changed.
pub(super) fn clamp(scroll: &mut ScrollState, tree: &FragmentTree) -> bool {
    let mut changed = false;
    scroll.containers.retain(|&key, offset| {
        let Some(range) = tree.scroll_range(key) else {
            changed = true;
            return false;
        };
        let clamped = Point::new(
            offset.x.clamp(0.0, range.width),
            offset.y.clamp(0.0, range.height),
        );
        if clamped != *offset {
            *offset = clamped;
            changed = true;
        }
        true
    });
    changed
}

/// A px value as f64.
fn px(value: f32) -> f64 {
    f64::from(value)
}

/// A px value from f64 (offsets stay far below f32 precision limits).
#[allow(clippy::cast_possible_truncation)]
const fn px32(value: f64) -> f32 {
    value as f32
}

/// The union of a node's border boxes in `tree`.
fn bounds(tree: &FragmentTree, key: NodeKey) -> Option<Rect> {
    tree.fragments_of(key)
        .iter()
        .filter_map(|&index| tree.get(index))
        .map(|flat| flat.rect)
        .reduce(|a, b| a.union(&b))
}

impl NativePage {
    pub(super) fn key(&self, node: NodeId) -> Option<NodeKey> {
        self.id(node).map(|id| NodeKey(id.to_bits()))
    }

    /// The user-scrollable axes of an element from its style.
    fn user_axes(&self, key: NodeKey) -> (bool, bool) {
        split_key(key.0)
            .0
            .and_then(|id| self.styles.get(id))
            .map_or((false, false), |entry| {
                let reset = &entry.layout.reset;
                (
                    user_scrollable(reset.overflow_x),
                    user_scrollable(reset.overflow_y),
                )
            })
    }

    pub(super) fn port_of(&self, key: NodeKey) -> Option<ScrollPort> {
        let laid = self.laid.as_ref()?;
        let range = laid.tree.scroll_range(key)?;
        let flat = laid.tree.get(*laid.tree.fragments_of(key).first()?)?;
        let padding = flat.padding_rect();
        let offset = self
            .scroll
            .containers
            .get(&key)
            .copied()
            .unwrap_or(Point::ZERO);
        let visible = flat.visible
            && !padding.is_empty()
            && flat
                .clip
                .is_none_or(|clip| !clip.intersect(&padding).is_empty());
        Some(ScrollPort {
            node: split_key(key.0).0.map_or(NodeId(key.0), ext),
            offset: (px(offset.x), px(offset.y)),
            max: (px(range.width), px(range.height)),
            rect: [
                px(padding.x),
                px(padding.y),
                px(padding.width),
                px(padding.height),
            ],
            user: self.user_axes(key),
            visible,
        })
    }

    /// The latest layout's scroll containers as snapshot metadata.
    pub(super) fn scroll_containers(
        &self,
        tree: &FragmentTree,
        cell: CellSize,
    ) -> Vec<ScrollContainer> {
        let shown = painted(&self.scroll, cell);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Non-negative offsets and ranges in cells, far below u32 limits.
        let cells = |value: f32, size: f32| (value / size).round().max(0.0) as u32;
        tree.scroll_containers()
            .into_iter()
            .filter_map(|index| {
                let flat = tree.get(index)?;
                let key = flat.node()?;
                let range = tree.scroll_range(key)?;
                let rect = to_cells(snap_rect(flat.padding_rect(), cell));
                let offset = shown.containers.get(&key).copied().unwrap_or(Point::ZERO);
                let (scrolls_x, scrolls_y) = self.user_axes(key);
                Some(ScrollContainer {
                    node: split_key(key.0).0.map_or(NodeId(key.0), ext),
                    rect,
                    clip: flat.clip.map(|clip| to_cells(snap_rect(clip, cell))),
                    offset: CellPoint::new(
                        cells(offset.x, cell.width),
                        cells(offset.y, cell.height),
                    ),
                    extent: CellPoint::new(
                        rect.width + cells(range.width, cell.width),
                        rect.height + cells(range.height, cell.height),
                    ),
                    scrolls_x,
                    scrolls_y,
                })
            })
            .collect()
    }

    /// Flatten the latest layout again with the current offsets.
    fn reflatten(&mut self) {
        let (Some(laid), Some(boxes)) = (self.laid.as_mut(), self.boxes.as_ref()) else {
            return;
        };
        let shown = painted(&self.scroll, laid.cell);
        if laid.tree.scroll_state() != &shown {
            laid.tree = laid.tree.rescrolled(boxes.box_tree(), &shown);
        }
    }

    /// Set one container's offset (clamped); records the change for `scroll` events.
    fn scroll_key_to(&mut self, key: NodeKey, x: Option<f32>, y: Option<f32>) -> bool {
        let Some(range) = self
            .laid
            .as_ref()
            .and_then(|laid| laid.tree.scroll_range(key))
        else {
            return false;
        };
        let current = self
            .scroll
            .containers
            .get(&key)
            .copied()
            .unwrap_or(Point::ZERO);
        let finite =
            |value: Option<f32>, current: f32| value.filter(|v| v.is_finite()).unwrap_or(current);
        let next = Point::new(
            finite(x, current.x).clamp(0.0, range.width),
            finite(y, current.y).clamp(0.0, range.height),
        );
        if next == current {
            return false;
        }
        if next == Point::ZERO {
            self.scroll.containers.remove(&key);
        } else {
            self.scroll.containers.insert(key, next);
        }
        self.scroll_dirty = true;
        let node = split_key(key.0).0.map_or(NodeId(key.0), ext);
        if !self.scrolled.contains(&node) {
            self.scrolled.push(node);
        }
        self.reflatten();
        true
    }

    /// The scroll containers around the fragments of `key` (or its nearest ancestor with
    /// fragments), innermost first.
    fn containers_around(&self, key: NodeKey) -> Option<Vec<NodeKey>> {
        let tree = &self.laid.as_ref()?.tree;
        let dom = self.dom();
        let mut at = split_key(key.0).0?;
        let mut climbed = false;
        let first = loop {
            if let Some(&first) = tree.fragments_of(NodeKey(at.to_bits())).first() {
                break first;
            }
            at = dom.flat_tree_parent(at).or_else(|| dom.parent(at))?;
            climbed = true;
        };
        let mut out = Vec::new();
        // A node without boxes is scrolled by its nearest ancestor with boxes too.
        let mut index = if climbed {
            Some(first)
        } else {
            tree.get(first)?.parent
        };
        while let Some(current) = index {
            let flat = tree.get(current)?;
            if let Some(container) = flat.node()
                && flat.fragment.flags.scroll_container
                && tree.fragments_of(container).first() == Some(&current)
            {
                out.push(container);
            }
            index = flat.parent;
        }
        Some(out)
    }

    pub(super) fn scroll_ancestors_of(&self, node: NodeId) -> Option<Vec<NodeId>> {
        let key = self.key(node)?;
        let mut out: Vec<NodeId> = Vec::new();
        // The node itself, when it scrolls.
        if self.port_of(key).is_some() {
            out.push(node);
        }
        out.extend(
            self.containers_around(key)?
                .into_iter()
                .map(|container| split_key(container.0).0.map_or(NodeId(container.0), ext)),
        );
        Some(out)
    }

    pub(super) fn all_scroll_ports(&self) -> Vec<ScrollPort> {
        let Some(laid) = self.laid.as_ref() else {
            return Vec::new();
        };
        laid.tree
            .scroll_containers()
            .into_iter()
            .filter_map(|index| laid.tree.get(index)?.node())
            .filter_map(|key| self.port_of(key))
            .collect()
    }

    pub(super) fn set_offset(&mut self, node: NodeId, x: f64, y: f64) -> bool {
        self.ensure_layout();
        let Some(key) = self.key(node) else {
            return false;
        };
        self.scroll_key_to(key, Some(px32(x)), Some(px32(y)))
    }

    /// CSSOM View *scroll an element into view*: each scroll container around `node`,
    /// innermost first, scrolls so the node's border box shows where `block` / `inline`
    /// say.
    pub(super) fn reveal(&mut self, node: NodeId, block: ScrollAlign, inline: ScrollAlign) -> bool {
        self.ensure_layout();
        let Some(key) = self.key(node) else {
            return false;
        };
        let Some(containers) = self.containers_around(key) else {
            return false;
        };
        let mut changed = false;
        for container in containers {
            let Some((target, padding, offset)) = self.laid.as_ref().and_then(|laid| {
                let tree = &laid.tree;
                let target = bounds(tree, key)?;
                let flat = tree.get(*tree.fragments_of(container).first()?)?;
                let offset = self
                    .scroll
                    .containers
                    .get(&container)
                    .copied()
                    .unwrap_or(Point::ZERO);
                // The tree shows the painted (rounded) offset: measure against it.
                let shown = tree
                    .scroll_state()
                    .containers
                    .get(&container)
                    .copied()
                    .unwrap_or(Point::ZERO);
                let target = target.translate(Point::new(shown.x - offset.x, shown.y - offset.y));
                Some((target, flat.padding_rect(), offset))
            }) else {
                continue;
            };
            let x = inline.offset(
                px(offset.x),
                px(padding.x),
                px(padding.width),
                px(target.x),
                px(target.width),
            );
            let y = block.offset(
                px(offset.y),
                px(padding.y),
                px(padding.height),
                px(target.y),
                px(target.height),
            );
            changed |= self.scroll_key_to(container, Some(px32(x)), Some(px32(y)));
        }
        changed
    }

    pub(super) fn take_scrolled_nodes(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.scrolled)
    }
}
