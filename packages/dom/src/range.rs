//! Ranges (DOM §5) with live boundary-point updates, `StaticRange`, and the Selection API's
//! selection model.

use std::cmp::Ordering;

use crate::dom::Dom;
use crate::error::{DomError, DomResult};
use crate::node::{NodeData, NodeId, NodeType};

/// A live range handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RangeId(pub u64);

/// A boundary point: a node and an offset in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoundaryPoint {
    /// The node.
    pub node: NodeId,
    /// The offset (children, or UTF-16 code units in character data).
    pub offset: usize,
}

impl BoundaryPoint {
    /// A boundary point.
    #[must_use]
    pub const fn new(node: NodeId, offset: usize) -> Self {
        Self { node, offset }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RangeData {
    pub(crate) start: BoundaryPoint,
    pub(crate) end: BoundaryPoint,
    /// Created by the selection and not (yet) handed to a script.
    pub(crate) selection_owned: bool,
}

/// A `StaticRange`: boundary points that do not update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticRange {
    /// The start.
    pub start: BoundaryPoint,
    /// The end.
    pub end: BoundaryPoint,
}

impl StaticRange {
    /// Whether start equals end.
    #[must_use]
    pub fn collapsed(&self) -> bool {
        self.start == self.end
    }
}

/// `compareBoundaryPoints` modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryHow {
    /// `START_TO_START` (0)
    StartToStart,
    /// `START_TO_END` (1)
    StartToEnd,
    /// `END_TO_END` (2)
    EndToEnd,
    /// `END_TO_START` (3)
    EndToStart,
}

impl BoundaryHow {
    /// From the numeric constant.
    ///
    /// # Errors
    ///
    /// * [`DomError::NotSupported`] for anything but 0 to 3.
    pub const fn from_u16(how: u16) -> DomResult<Self> {
        match how {
            0 => Ok(Self::StartToStart),
            1 => Ok(Self::StartToEnd),
            2 => Ok(Self::EndToEnd),
            3 => Ok(Self::EndToStart),
            _ => Err(DomError::NotSupported),
        }
    }
}

/// A selection's direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionDirection {
    /// Anchor is the start.
    #[default]
    Forwards,
    /// Anchor is the end.
    Backwards,
    /// No direction (the anchor is the start).
    Directionless,
}

/// A document's selection: at most one range and a direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SelectionData {
    /// The range.
    pub range: Option<RangeId>,
    /// The direction.
    pub direction: SelectionDirection,
}

/// What is left of extracting or cloning a range's contents, with the node it goes into.
enum Contents {
    /// Everything between two points.
    Between(BoundaryPoint, BoundaryPoint, NodeId),
    /// Nodes with their subtrees.
    Whole(Vec<NodeId>, NodeId),
    /// The start of a node, up to a point.
    Last(NodeId, BoundaryPoint, NodeId),
}

impl Dom {
    // ----- Boundary points --------------------------------------------------------------

    /// The position of boundary point `a` relative to `b` (both in the same tree).
    #[must_use]
    pub fn compare_boundary(&self, a: BoundaryPoint, b: BoundaryPoint) -> Ordering {
        if a.node == b.node {
            return a.offset.cmp(&b.offset);
        }
        if self.precedes(b.node, a.node) {
            // a follows b: invert.
            return self.compare_boundary(b, a).reverse();
        }
        if self.is_ancestor(a.node, b.node) {
            let mut child = b.node;
            while let Some(parent) = self.node(child).parent {
                if parent == a.node {
                    break;
                }
                child = parent;
            }
            if self.index(child) < a.offset {
                return Ordering::Greater;
            }
        }
        Ordering::Less
    }

    fn range_data(&self, range: RangeId) -> DomResult<RangeData> {
        self.ranges
            .get(&range)
            .copied()
            .ok_or(DomError::InvalidState)
    }

    fn set_range(&mut self, range: RangeId, start: BoundaryPoint, end: BoundaryPoint) {
        if let Some(r) = self.ranges.get_mut(&range) {
            r.start = start;
            r.end = end;
        }
    }

    // ----- Range API --------------------------------------------------------------------

    /// Put a range at two points, which the caller has checked. (Not at nodes that are gone.)
    pub fn place_range(&mut self, range: RangeId, start: BoundaryPoint, end: BoundaryPoint) {
        if self.is_alive(start.node) && self.is_alive(end.node) {
            self.set_range(range, start, end);
        }
    }

    /// `document.createRange()` / `new Range()`: collapsed at `(document, 0)`.
    pub fn create_range(&mut self, document: NodeId) -> RangeId {
        let id = RangeId(self.next_range);
        self.next_range += 1;
        let point = BoundaryPoint::new(document, 0);
        self.ranges.insert(
            id,
            RangeData {
                start: point,
                end: point,
                selection_owned: false,
            },
        );
        id
    }

    /// Forget a range (the host garbage-collected it).
    pub fn release_range(&mut self, range: RangeId) {
        self.ranges.remove(&range);
    }

    /// The start boundary point.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] for a released range.
    pub fn range_start(&self, range: RangeId) -> DomResult<BoundaryPoint> {
        Ok(self.range_data(range)?.start)
    }

    /// The end boundary point.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] for a released range.
    pub fn range_end(&self, range: RangeId) -> DomResult<BoundaryPoint> {
        Ok(self.range_data(range)?.end)
    }

    /// `collapsed`.
    #[must_use]
    pub fn range_collapsed(&self, range: RangeId) -> bool {
        self.range_data(range).is_ok_and(|r| r.start == r.end)
    }

    /// The range's root (the root of its start node).
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] for a released range.
    pub fn range_root(&self, range: RangeId) -> DomResult<NodeId> {
        Ok(self.root(self.range_data(range)?.start.node))
    }

    /// `commonAncestorContainer`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] for a released range.
    pub fn common_ancestor_container(&self, range: RangeId) -> DomResult<NodeId> {
        let r = self.range_data(range)?;
        Ok(self.paths_part(r.start.node, r.end.node).0)
    }

    fn validate_boundary(&self, node: NodeId, offset: usize) -> DomResult<()> {
        if self.check(node)?.node_type() == NodeType::DocumentType {
            return Err(DomError::InvalidNodeType);
        }
        if offset > self.length(node) {
            return Err(DomError::IndexSize);
        }
        Ok(())
    }

    /// `setStart(node, offset)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidNodeType`] for doctypes, [`DomError::IndexSize`] for offsets
    ///   past the node's length.
    pub fn set_start(&mut self, range: RangeId, node: NodeId, offset: usize) -> DomResult<()> {
        self.validate_boundary(node, offset)?;
        let r = self.range_data(range)?;
        let bp = BoundaryPoint::new(node, offset);
        let end = if self.root(r.start.node) != self.root(node)
            || self.compare_boundary(bp, r.end) == Ordering::Greater
        {
            bp
        } else {
            r.end
        };
        self.set_range(range, bp, end);
        Ok(())
    }

    /// `setEnd(node, offset)`.
    ///
    /// # Errors
    ///
    /// * As for [`Dom::set_start`].
    pub fn set_end(&mut self, range: RangeId, node: NodeId, offset: usize) -> DomResult<()> {
        self.validate_boundary(node, offset)?;
        let r = self.range_data(range)?;
        let bp = BoundaryPoint::new(node, offset);
        let start = if self.root(r.start.node) != self.root(node)
            || self.compare_boundary(bp, r.start) == Ordering::Less
        {
            bp
        } else {
            r.start
        };
        self.set_range(range, start, bp);
        Ok(())
    }

    fn parent_and_index(&self, node: NodeId) -> DomResult<(NodeId, usize)> {
        let parent = self.check(node)?.parent.ok_or(DomError::InvalidNodeType)?;
        Ok((parent, self.index(node)))
    }

    /// `setStartBefore(node)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidNodeType`] when `node` has no parent.
    pub fn set_start_before(&mut self, range: RangeId, node: NodeId) -> DomResult<()> {
        let (parent, index) = self.parent_and_index(node)?;
        self.set_start(range, parent, index)
    }

    /// `setStartAfter(node)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidNodeType`] when `node` has no parent.
    pub fn set_start_after(&mut self, range: RangeId, node: NodeId) -> DomResult<()> {
        let (parent, index) = self.parent_and_index(node)?;
        self.set_start(range, parent, index + 1)
    }

    /// `setEndBefore(node)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidNodeType`] when `node` has no parent.
    pub fn set_end_before(&mut self, range: RangeId, node: NodeId) -> DomResult<()> {
        let (parent, index) = self.parent_and_index(node)?;
        self.set_end(range, parent, index)
    }

    /// `setEndAfter(node)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidNodeType`] when `node` has no parent.
    pub fn set_end_after(&mut self, range: RangeId, node: NodeId) -> DomResult<()> {
        let (parent, index) = self.parent_and_index(node)?;
        self.set_end(range, parent, index + 1)
    }

    /// `collapse(toStart)`.
    pub fn collapse_range(&mut self, range: RangeId, to_start: bool) {
        if let Ok(r) = self.range_data(range) {
            let point = if to_start { r.start } else { r.end };
            self.set_range(range, point, point);
        }
    }

    /// `selectNode(node)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidNodeType`] when `node` has no parent.
    pub fn select_node(&mut self, range: RangeId, node: NodeId) -> DomResult<()> {
        let (parent, index) = self.parent_and_index(node)?;
        self.range_data(range)?;
        self.set_range(
            range,
            BoundaryPoint::new(parent, index),
            BoundaryPoint::new(parent, index + 1),
        );
        Ok(())
    }

    /// `selectNodeContents(node)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidNodeType`] for doctypes.
    pub fn select_node_contents(&mut self, range: RangeId, node: NodeId) -> DomResult<()> {
        if self.check(node)?.node_type() == NodeType::DocumentType {
            return Err(DomError::InvalidNodeType);
        }
        self.range_data(range)?;
        let length = self.length(node);
        self.set_range(
            range,
            BoundaryPoint::new(node, 0),
            BoundaryPoint::new(node, length),
        );
        Ok(())
    }

    /// `compareBoundaryPoints(how, sourceRange)`: -1, 0 or 1.
    ///
    /// # Errors
    ///
    /// * [`DomError::WrongDocument`] when the ranges have different roots.
    pub fn compare_boundary_points(
        &self,
        range: RangeId,
        how: BoundaryHow,
        source: RangeId,
    ) -> DomResult<i8> {
        let (this, other) = (self.range_data(range)?, self.range_data(source)?);
        if self.root(this.start.node) != self.root(other.start.node) {
            return Err(DomError::WrongDocument);
        }
        let (a, b) = match how {
            BoundaryHow::StartToStart => (this.start, other.start),
            BoundaryHow::StartToEnd => (this.end, other.start),
            BoundaryHow::EndToEnd => (this.end, other.end),
            BoundaryHow::EndToStart => (this.start, other.end),
        };
        Ok(ordering_to_i8(self.compare_boundary(a, b)))
    }

    /// `isPointInRange(node, offset)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidNodeType`] or [`DomError::IndexSize`] for invalid points in the
    ///   range's tree.
    pub fn is_point_in_range(
        &self,
        range: RangeId,
        node: NodeId,
        offset: usize,
    ) -> DomResult<bool> {
        let r = self.range_data(range)?;
        self.check(node)?;
        if self.root(node) != self.root(r.start.node) {
            return Ok(false);
        }
        self.validate_boundary(node, offset)?;
        let bp = BoundaryPoint::new(node, offset);
        Ok(self.compare_boundary(bp, r.start) != Ordering::Less
            && self.compare_boundary(bp, r.end) != Ordering::Greater)
    }

    /// `comparePoint(node, offset)`: -1, 0 or 1.
    ///
    /// # Errors
    ///
    /// * [`DomError::WrongDocument`] for a node in another tree, and the boundary errors.
    pub fn compare_point(&self, range: RangeId, node: NodeId, offset: usize) -> DomResult<i8> {
        let r = self.range_data(range)?;
        self.check(node)?;
        if self.root(node) != self.root(r.start.node) {
            return Err(DomError::WrongDocument);
        }
        self.validate_boundary(node, offset)?;
        let bp = BoundaryPoint::new(node, offset);
        if self.compare_boundary(bp, r.start) == Ordering::Less {
            return Ok(-1);
        }
        if self.compare_boundary(bp, r.end) == Ordering::Greater {
            return Ok(1);
        }
        Ok(0)
    }

    /// `intersectsNode(node)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] for a released range.
    pub fn intersects_node(&self, range: RangeId, node: NodeId) -> DomResult<bool> {
        let r = self.range_data(range)?;
        self.check(node)?;
        if self.root(node) != self.root(r.start.node) {
            return Ok(false);
        }
        let Some(parent) = self.node(node).parent else {
            return Ok(true);
        };
        let offset = self.index(node);
        Ok(
            self.compare_boundary(BoundaryPoint::new(parent, offset), r.end) == Ordering::Less
                && self.compare_boundary(BoundaryPoint::new(parent, offset + 1), r.start)
                    == Ordering::Greater,
        )
    }

    /// `cloneRange()`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] for a released range.
    pub fn clone_range(&mut self, range: RangeId) -> DomResult<RangeId> {
        let r = self.range_data(range)?;
        let id = RangeId(self.next_range);
        self.next_range += 1;
        self.ranges.insert(
            id,
            RangeData {
                selection_owned: false,
                ..r
            },
        );
        Ok(id)
    }

    /// A `StaticRange` snapshot of a live range.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] for a released range.
    pub fn static_range(&self, range: RangeId) -> DomResult<StaticRange> {
        let r = self.range_data(range)?;
        Ok(StaticRange {
            start: r.start,
            end: r.end,
        })
    }

    /// `new StaticRange(init)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidNodeType`] when a container is a doctype.
    pub fn create_static_range(
        &self,
        start: BoundaryPoint,
        end: BoundaryPoint,
    ) -> DomResult<StaticRange> {
        for point in [start, end] {
            if self.check(point.node)?.node_type() == NodeType::DocumentType {
                return Err(DomError::InvalidNodeType);
            }
        }
        Ok(StaticRange { start, end })
    }

    /// Whether `node` is *contained* in the range `(start, end)`.
    fn is_contained(&self, node: NodeId, start: BoundaryPoint, end: BoundaryPoint) -> bool {
        self.root(node) == self.root(start.node)
            && self.compare_boundary(BoundaryPoint::new(node, 0), start) == Ordering::Greater
            && self.compare_boundary(BoundaryPoint::new(node, self.length(node)), end)
                == Ordering::Less
    }

    fn is_partially_contained(
        &self,
        node: NodeId,
        start: BoundaryPoint,
        end: BoundaryPoint,
    ) -> bool {
        self.is_inclusive_ancestor(node, start.node) != self.is_inclusive_ancestor(node, end.node)
    }

    fn is_character_data(&self, node: NodeId) -> bool {
        self.node(node).character_data().is_some()
    }

    /// `toString()`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] for a released range.
    pub fn range_to_string(&self, range: RangeId) -> DomResult<String> {
        let r = self.range_data(range)?;
        Ok(self.boundary_text(r.start, r.end))
    }

    fn boundary_text(&self, start: BoundaryPoint, end: BoundaryPoint) -> String {
        let is_text = |n: NodeId| self.node(n).is_text();
        if start.node == end.node && is_text(start.node) {
            return self
                .substring_data(
                    start.node,
                    start.offset,
                    end.offset.saturating_sub(start.offset),
                )
                .unwrap_or_default();
        }
        let mut out = String::new();
        if is_text(start.node) {
            let len = self.length(start.node);
            out.push_str(
                &self
                    .substring_data(start.node, start.offset, len - start.offset.min(len))
                    .unwrap_or_default(),
            );
        }
        let root = self.root(start.node);
        let mut current = Some(root);
        while let Some(n) = current {
            if is_text(n) && self.is_contained(n, start, end) {
                out.push_str(self.node(n).character_data().unwrap_or_default());
            }
            current = self.next_in_tree(n, root);
        }
        if is_text(end.node) {
            out.push_str(
                &self
                    .substring_data(end.node, 0, end.offset)
                    .unwrap_or_default(),
            );
        }
        out
    }

    fn new_position_after_removal(
        &self,
        start: BoundaryPoint,
        end: BoundaryPoint,
    ) -> BoundaryPoint {
        match self.paths_part(start.node, end.node) {
            (common, Some(first), _) => BoundaryPoint::new(common, self.index(first) + 1),
            (_, None, _) => start,
        }
    }

    /// `deleteContents()`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] for a released range.
    pub fn delete_contents(&mut self, range: RangeId) -> DomResult<()> {
        let r = self.range_data(range)?;
        if r.start == r.end {
            return Ok(());
        }
        let (start, end) = (r.start, r.end);
        if start.node == end.node && self.is_character_data(start.node) {
            self.replace_data_internal(start.node, start.offset, end.offset - start.offset, "");
            return Ok(());
        }
        let mut to_remove = Vec::new();
        let root = self.root(start.node);
        let mut current = Some(root);
        while let Some(n) = current {
            if self.is_contained(n, start, end) {
                to_remove.push(n);
                current = self.next_skipping_children(n, root);
            } else {
                current = self.next_in_tree(n, root);
            }
        }
        let new_point = self.new_position_after_removal(start, end);
        if self.is_character_data(start.node) {
            let len = self.length(start.node);
            self.replace_data_internal(start.node, start.offset, len - start.offset, "");
        }
        for n in to_remove {
            self.remove(n);
        }
        if self.is_character_data(end.node) {
            self.replace_data_internal(end.node, 0, end.offset, "");
        }
        self.set_range(range, new_point, new_point);
        Ok(())
    }

    fn range_children_parts(
        &self,
        start: BoundaryPoint,
        end: BoundaryPoint,
    ) -> DomResult<(Option<NodeId>, Vec<NodeId>, Option<NodeId>)> {
        // A partially contained child is one above only one of the two points.
        let (common, first_partial, last_partial) = self.paths_part(start.node, end.node);
        let first_index = first_partial.map_or(start.offset, |first| self.index(first) + 1);
        let end_index = last_partial.map_or(end.offset, |last| self.index(last));
        let contained: Vec<NodeId> = (self.children(common))
            .skip(first_index)
            .take(end_index.saturating_sub(first_index))
            .collect();
        if contained
            .iter()
            .any(|&c| self.node(c).node_type() == NodeType::DocumentType)
        {
            return Err(DomError::HierarchyRequest);
        }
        Ok((first_partial, contained, last_partial))
    }

    /// The lowest inclusive ancestor of both `a` and `b`, with its children above each (none
    /// for a node that is that ancestor).
    fn paths_part(&self, a: NodeId, b: NodeId) -> (NodeId, Option<NodeId>, Option<NodeId>) {
        let above_a: Vec<NodeId> = self.inclusive_ancestors(a).collect();
        let above_b: Vec<NodeId> = self.inclusive_ancestors(b).collect();
        let shared = (above_a.iter().rev())
            .zip(above_b.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let above = |path: &[NodeId]| path.iter().rev().nth(shared).copied();
        let common = above_a.iter().rev().nth(shared.saturating_sub(1));
        (
            common.copied().unwrap_or(a),
            above(&above_a),
            above(&above_b),
        )
    }

    fn clone_with_data(&mut self, node: NodeId, data: String) -> NodeId {
        let copy = self.clone_node_into(node, None, false, None);
        if let Some(text) = self.node_mut(copy).character_data_mut() {
            let (old, new) = (text.len(), data.len());
            *text = data;
            self.note_bytes(old, new);
        }
        copy
    }

    /// `extractContents()`: move the range's contents into a new fragment.
    ///
    /// # Errors
    ///
    /// * [`DomError::HierarchyRequest`] when a doctype would be extracted.
    pub fn extract_contents(&mut self, range: RangeId) -> DomResult<NodeId> {
        let r = self.range_data(range)?;
        let (fragment, point) = self.extract_between(r.start, r.end)?;
        if let Some(point) = point {
            self.set_range(range, point, point);
        }
        Ok(fragment)
    }

    /// Extract `(start, end)` into a new fragment; also returns where the range collapses.
    fn extract_between(
        &mut self,
        start: BoundaryPoint,
        end: BoundaryPoint,
    ) -> DomResult<(NodeId, Option<BoundaryPoint>)> {
        let point = if start == end {
            None
        } else if start.node == end.node && self.is_character_data(start.node) {
            Some(start)
        } else {
            Some(self.new_position_after_removal(start, end))
        };
        Ok((self.contents_between(start, end, true)?, point))
    }

    /// The contents of `(start, end)` in a new fragment: moved there to `extract` them, or
    /// cloned. The partially contained nodes wait in a list, not on the stack: there is one
    /// pair of them per level of the tree.
    fn contents_between(
        &mut self,
        start: BoundaryPoint,
        end: BoundaryPoint,
        extract: bool,
    ) -> DomResult<NodeId> {
        let document = self.node(start.node).owner;
        let fragment = self.create_document_fragment(document);
        let mut work = vec![Contents::Between(start, end, fragment)];
        while let Some(step) = work.pop() {
            match step {
                Contents::Between(start, end, _) if start == end => {}
                Contents::Between(start, end, into)
                    if start.node == end.node && self.is_character_data(start.node) =>
                {
                    self.part_of_data(start, end.offset, into, extract)?;
                }
                Contents::Between(start, end, into) => {
                    let (first, contained, last) = self.range_children_parts(start, end)?;
                    work.extend(last.map(|last| Contents::Last(last, end, into)));
                    work.push(Contents::Whole(contained, into));
                    let Some(first) = first else {
                        continue;
                    };
                    if self.is_character_data(first) {
                        let length = self.length(start.node);
                        self.part_of_data(start, length, into, extract)?;
                    } else {
                        let copy = self.clone_node_into(first, None, false, None);
                        self.append_unchecked(into, copy);
                        let end = BoundaryPoint::new(first, self.length(first));
                        work.push(Contents::Between(start, end, copy));
                    }
                }
                Contents::Whole(nodes, into) => {
                    for node in nodes {
                        let node = if extract {
                            node
                        } else {
                            self.clone_node_into(node, None, true, None)
                        };
                        self.append_unchecked(into, node);
                    }
                }
                Contents::Last(last, end, into) => {
                    let start = BoundaryPoint::new(last, 0);
                    if self.is_character_data(last) {
                        self.part_of_data(start, end.offset, into, extract)?;
                    } else {
                        let copy = self.clone_node_into(last, None, false, None);
                        self.append_unchecked(into, copy);
                        work.push(Contents::Between(start, end, copy));
                    }
                }
            }
        }
        Ok(fragment)
    }

    /// Appends to `into` a copy of the character data node at `start` with its data up to
    /// `end`, which is deleted from the node itself to `extract` it.
    fn part_of_data(
        &mut self,
        start: BoundaryPoint,
        end: usize,
        into: NodeId,
        extract: bool,
    ) -> DomResult<()> {
        let count = end - start.offset;
        let data = self.substring_data(start.node, start.offset, count)?;
        let copy = self.clone_with_data(start.node, data);
        self.append_unchecked(into, copy);
        if extract {
            self.replace_data_internal(start.node, start.offset, count, "");
        }
        Ok(())
    }

    /// `cloneContents()`.
    ///
    /// # Errors
    ///
    /// * [`DomError::HierarchyRequest`] when a doctype would be cloned.
    pub fn clone_contents(&mut self, range: RangeId) -> DomResult<NodeId> {
        let r = self.range_data(range)?;
        self.contents_between(r.start, r.end, false)
    }

    /// `insertNode(node)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::HierarchyRequest`] for invalid start containers, and the pre-insertion
    ///   validity errors.
    pub fn range_insert_node(&mut self, range: RangeId, node: NodeId) -> DomResult<()> {
        let r = self.range_data(range)?;
        self.check(node)?;
        let start = r.start;
        let start_node = self.node(start.node);
        if matches!(
            start_node.data,
            NodeData::ProcessingInstruction { .. } | NodeData::Comment(_)
        ) || (start_node.is_text() && start_node.parent.is_none())
            || start.node == node
        {
            return Err(DomError::HierarchyRequest);
        }
        let start_is_text = start_node.is_text();
        let mut reference = if start_is_text {
            Some(start.node)
        } else {
            self.child_at(start.node, start.offset)
        };
        let parent = reference.map_or(start.node, |reference| {
            self.node(reference).parent.unwrap_or(start.node)
        });
        self.ensure_pre_insertion_validity(node, parent, reference)?;
        if start_is_text {
            reference = Some(self.split_text(start.node, start.offset)?);
        }
        if reference == Some(node) {
            reference = self.node(node).next_sibling;
        }
        if self.node(node).parent.is_some() {
            self.remove(node);
        }
        let mut new_offset = reference.map_or_else(|| self.length(parent), |r| self.index(r));
        new_offset += if self.node(node).is_fragment() {
            self.length(node)
        } else {
            1
        };
        self.insert_before(parent, node, reference)?;
        if self.range_collapsed(range) {
            let start = self.range_data(range)?.start;
            self.set_range(range, start, BoundaryPoint::new(parent, new_offset));
        }
        Ok(())
    }

    /// `surroundContents(newParent)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] when a non-text node is partially contained.
    /// * [`DomError::InvalidNodeType`] for document, doctype and fragment parents.
    pub fn surround_contents(&mut self, range: RangeId, new_parent: NodeId) -> DomResult<()> {
        let r = self.range_data(range)?;
        let root = self.root(r.start.node);
        let mut current = Some(root);
        while let Some(n) = current {
            if !self.node(n).is_text() && self.is_partially_contained(n, r.start, r.end) {
                return Err(DomError::InvalidState);
            }
            current = self.next_in_tree(n, root);
        }
        if matches!(
            self.check(new_parent)?.node_type(),
            NodeType::Document | NodeType::DocumentType | NodeType::DocumentFragment
        ) {
            return Err(DomError::InvalidNodeType);
        }
        let fragment = self.extract_contents(range)?;
        if self.node(new_parent).first_child.is_some() {
            self.replace_all(None, new_parent);
        }
        self.range_insert_node(range, new_parent)?;
        self.append_child(new_parent, fragment)?;
        self.select_node(range, new_parent)
    }

    // ----- Live range updates -------------------------------------------------------------

    pub(crate) fn ranges_on_insert(&mut self, parent: NodeId, index: usize, count: usize) {
        for r in self.ranges.values_mut() {
            if r.start.node == parent && r.start.offset > index {
                r.start.offset += count;
            }
            if r.end.node == parent && r.end.offset > index {
                r.end.offset += count;
            }
        }
    }

    pub(crate) fn ranges_on_remove(&mut self, node: NodeId, parent: NodeId, index: usize) {
        if self.ranges.is_empty() {
            return;
        }
        let ids: Vec<RangeId> = self.ranges.keys().copied().collect();
        for id in ids {
            let mut r = self.ranges[&id];
            if self.is_inclusive_ancestor(node, r.start.node) {
                r.start = BoundaryPoint::new(parent, index);
            }
            if self.is_inclusive_ancestor(node, r.end.node) {
                r.end = BoundaryPoint::new(parent, index);
            }
            if r.start.node == parent && r.start.offset > index {
                r.start.offset -= 1;
            }
            if r.end.node == parent && r.end.offset > index {
                r.end.offset -= 1;
            }
            self.ranges.insert(id, r);
        }
    }

    pub(crate) fn ranges_on_replace_data(
        &mut self,
        node: NodeId,
        offset: usize,
        count: usize,
        data_len: usize,
    ) {
        for r in self.ranges.values_mut() {
            for point in [&mut r.start, &mut r.end] {
                if point.node != node {
                    continue;
                }
                if point.offset > offset && point.offset <= offset + count {
                    point.offset = offset;
                } else if point.offset > offset + count {
                    point.offset = point.offset + data_len - count;
                }
            }
        }
    }

    pub(crate) fn ranges_on_split(
        &mut self,
        node: NodeId,
        new_node: NodeId,
        offset: usize,
        parent: NodeId,
        index: usize,
    ) {
        for r in self.ranges.values_mut() {
            for point in [&mut r.start, &mut r.end] {
                if point.node == node && point.offset > offset {
                    point.node = new_node;
                    point.offset -= offset;
                }
            }
            for point in [&mut r.start, &mut r.end] {
                if point.node == parent && point.offset == index + 1 {
                    point.offset += 1;
                }
            }
        }
    }

    pub(crate) fn ranges_on_normalize(
        &mut self,
        current: NodeId,
        node: NodeId,
        length: usize,
        parent: Option<NodeId>,
        current_index: usize,
    ) {
        for r in self.ranges.values_mut() {
            for point in [&mut r.start, &mut r.end] {
                if point.node == current {
                    point.node = node;
                    point.offset += length;
                } else if Some(point.node) == parent && point.offset == current_index {
                    point.node = node;
                    point.offset = length;
                }
            }
        }
    }

    // ----- Selection ----------------------------------------------------------------------

    fn selection(&self, document: NodeId) -> SelectionData {
        self.document_data(document).map_or_default(|d| d.selection)
    }

    fn set_selection_range(
        &mut self,
        document: NodeId,
        range: Option<RangeId>,
        direction: SelectionDirection,
    ) {
        let old = self.selection(document).range;
        if old != range
            && let Some(old) = old
            && self.ranges.get(&old).is_some_and(|r| r.selection_owned)
        {
            self.ranges.remove(&old);
        }
        if let Some(data) = self.document_data_mut(document) {
            data.selection = SelectionData { range, direction };
        }
    }

    fn selection_range_data(&self, document: NodeId) -> Option<RangeData> {
        self.selection(document)
            .range
            .and_then(|r| self.ranges.get(&r).copied())
    }

    fn new_selection_range(&mut self, start: BoundaryPoint, end: BoundaryPoint) -> RangeId {
        let id = RangeId(self.next_range);
        self.next_range += 1;
        self.ranges.insert(
            id,
            RangeData {
                start,
                end,
                selection_owned: true,
            },
        );
        id
    }

    fn in_document(&self, document: NodeId, node: NodeId) -> bool {
        self.is_shadow_including_inclusive_ancestor(document, node)
    }

    /// `getSelection().rangeCount`.
    #[must_use]
    pub fn selection_range_count(&self, document: NodeId) -> usize {
        usize::from(self.selection_range_data(document).is_some())
    }

    /// `getRangeAt(index)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::IndexSize`] when there is no such range.
    pub fn selection_range_at(&mut self, document: NodeId, index: usize) -> DomResult<RangeId> {
        let range = self
            .selection(document)
            .range
            .filter(|_| index == 0)
            .ok_or(DomError::IndexSize)?;
        if let Some(r) = self.ranges.get_mut(&range) {
            r.selection_owned = false;
        }
        Ok(range)
    }

    /// The anchor boundary point.
    #[must_use]
    pub fn selection_anchor(&self, document: NodeId) -> Option<BoundaryPoint> {
        let sel = self.selection(document);
        let r = self.selection_range_data(document)?;
        Some(if sel.direction == SelectionDirection::Backwards {
            r.end
        } else {
            r.start
        })
    }

    /// The focus boundary point.
    #[must_use]
    pub fn selection_focus(&self, document: NodeId) -> Option<BoundaryPoint> {
        let sel = self.selection(document);
        let r = self.selection_range_data(document)?;
        Some(if sel.direction == SelectionDirection::Backwards {
            r.start
        } else {
            r.end
        })
    }

    /// `isCollapsed`.
    #[must_use]
    pub fn selection_is_collapsed(&self, document: NodeId) -> bool {
        self.selection_range_data(document)
            .is_none_or(|r| r.start == r.end)
    }

    /// The selection's direction.
    #[must_use]
    pub fn selection_direction(&self, document: NodeId) -> SelectionDirection {
        self.selection(document).direction
    }

    /// `addRange(range)`: ignored when a range is already selected or `range` is in another
    /// document.
    pub fn selection_add_range(&mut self, document: NodeId, range: RangeId) {
        let Some(r) = self.ranges.get(&range).copied() else {
            return;
        };
        if self.root(r.start.node) != document || self.selection_range_count(document) != 0 {
            return;
        }
        self.set_selection_range(document, Some(range), SelectionDirection::Forwards);
    }

    /// `removeRange(range)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::NotFound`] when `range` is not the selection's range.
    pub fn selection_remove_range(&mut self, document: NodeId, range: RangeId) -> DomResult<()> {
        if self.selection(document).range != Some(range) {
            return Err(DomError::NotFound);
        }
        self.set_selection_range(document, None, SelectionDirection::Forwards);
        Ok(())
    }

    /// `removeAllRanges()` / `empty()`.
    pub fn selection_remove_all_ranges(&mut self, document: NodeId) {
        self.set_selection_range(document, None, SelectionDirection::Forwards);
    }

    /// `collapse(node, offset)` / `setPosition`; `None` empties the selection.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidNodeType`] for doctypes, [`DomError::IndexSize`] for offsets past
    ///   the node's length.
    pub fn selection_collapse(
        &mut self,
        document: NodeId,
        node: Option<NodeId>,
        offset: usize,
    ) -> DomResult<()> {
        let Some(node) = node else {
            self.selection_remove_all_ranges(document);
            return Ok(());
        };
        self.validate_boundary(node, offset)?;
        if !self.in_document(document, node) {
            return Ok(());
        }
        let point = BoundaryPoint::new(node, offset);
        let range = self.new_selection_range(point, point);
        self.set_selection_range(document, Some(range), SelectionDirection::Forwards);
        Ok(())
    }

    /// `collapseToStart()` (or `collapseToEnd()` when `to_start` is false).
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] when the selection is empty.
    pub fn selection_collapse_to(&mut self, document: NodeId, to_start: bool) -> DomResult<()> {
        let r = self
            .selection_range_data(document)
            .ok_or(DomError::InvalidState)?;
        let point = if to_start { r.start } else { r.end };
        let range = self.new_selection_range(point, point);
        self.set_selection_range(document, Some(range), SelectionDirection::Forwards);
        Ok(())
    }

    /// `extend(node, offset)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidState`] when the selection is empty, and the boundary errors.
    pub fn selection_extend(
        &mut self,
        document: NodeId,
        node: NodeId,
        offset: usize,
    ) -> DomResult<()> {
        self.check(node)?;
        if !self.in_document(document, node) {
            return Ok(());
        }
        let anchor = self
            .selection_anchor(document)
            .ok_or(DomError::InvalidState)?;
        self.validate_boundary(node, offset)?;
        let focus = BoundaryPoint::new(node, offset);
        let (start, end) = if self.root(node) != self.root(anchor.node) {
            (focus, focus)
        } else if self.compare_boundary(anchor, focus) != Ordering::Greater {
            (anchor, focus)
        } else {
            (focus, anchor)
        };
        let backwards = self.root(node) == self.root(anchor.node)
            && self.compare_boundary(focus, anchor) == Ordering::Less;
        let range = self.new_selection_range(start, end);
        self.set_selection_range(
            document,
            Some(range),
            if backwards {
                SelectionDirection::Backwards
            } else {
                SelectionDirection::Forwards
            },
        );
        Ok(())
    }

    /// `setBaseAndExtent(anchorNode, anchorOffset, focusNode, focusOffset)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::IndexSize`] for offsets past a node's length.
    pub fn selection_set_base_and_extent(
        &mut self,
        document: NodeId,
        anchor: BoundaryPoint,
        focus: BoundaryPoint,
    ) -> DomResult<()> {
        for point in [anchor, focus] {
            if point.offset > self.check(point.node).map(|_| self.length(point.node))? {
                return Err(DomError::IndexSize);
            }
        }
        if !self.in_document(document, anchor.node) || !self.in_document(document, focus.node) {
            return Ok(());
        }
        let same_root = self.root(anchor.node) == self.root(focus.node);
        let backwards = same_root && self.compare_boundary(focus, anchor) == Ordering::Less;
        let (start, end) = if !same_root {
            (focus, focus)
        } else if backwards {
            (focus, anchor)
        } else {
            (anchor, focus)
        };
        let range = self.new_selection_range(start, end);
        self.set_selection_range(
            document,
            Some(range),
            if backwards {
                SelectionDirection::Backwards
            } else {
                SelectionDirection::Forwards
            },
        );
        Ok(())
    }

    /// `selectAllChildren(node)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::InvalidNodeType`] for doctypes.
    pub fn selection_select_all_children(
        &mut self,
        document: NodeId,
        node: NodeId,
    ) -> DomResult<()> {
        if self.check(node)?.node_type() == NodeType::DocumentType {
            return Err(DomError::InvalidNodeType);
        }
        if !self.in_document(document, node) {
            return Ok(());
        }
        let length = self.length(node);
        let range = self.new_selection_range(
            BoundaryPoint::new(node, 0),
            BoundaryPoint::new(node, length),
        );
        self.set_selection_range(document, Some(range), SelectionDirection::Forwards);
        Ok(())
    }

    /// `deleteFromDocument()`.
    ///
    /// # Errors
    ///
    /// * As for [`Dom::delete_contents`].
    pub fn selection_delete_from_document(&mut self, document: NodeId) -> DomResult<()> {
        self.selection(document)
            .range
            .map_or(Ok(()), |range| self.delete_contents(range))
    }

    /// `containsNode(node, allowPartialContainment)`.
    #[must_use]
    pub fn selection_contains_node(
        &self,
        document: NodeId,
        node: NodeId,
        allow_partial: bool,
    ) -> bool {
        let Some(r) = self.selection_range_data(document) else {
            return false;
        };
        if !self.is_alive(node) || self.root(node) != self.root(r.start.node) {
            return false;
        }
        let first = BoundaryPoint::new(node, 0);
        let last = BoundaryPoint::new(node, self.length(node));
        if allow_partial {
            self.compare_boundary(r.start, last) != Ordering::Greater
                && self.compare_boundary(r.end, first) != Ordering::Less
        } else {
            self.compare_boundary(r.start, first) != Ordering::Greater
                && self.compare_boundary(r.end, last) != Ordering::Less
        }
    }

    /// The selection's `toString()`.
    #[must_use]
    pub fn selection_to_string(&self, document: NodeId) -> String {
        self.selection_range_data(document)
            .map_or_default(|r| self.boundary_text(r.start, r.end))
    }
}

const fn ordering_to_i8(ordering: Ordering) -> i8 {
    match ordering {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `<div id=root><p>Hello</p><p>World</p></div>` connected to the document.
    fn fixture() -> (Dom, NodeId, [NodeId; 5]) {
        let mut dom = Dom::new();
        let doc = dom.document();
        let root = dom.create_element(doc, "div").unwrap();
        dom.append_child(doc, root).unwrap();
        let p1 = dom.create_element(doc, "p").unwrap();
        let t1 = dom.create_text(doc, "Hello");
        let p2 = dom.create_element(doc, "p").unwrap();
        let t2 = dom.create_text(doc, "World");
        dom.append_child(p1, t1).unwrap();
        dom.append_child(p2, t2).unwrap();
        dom.append_child(root, p1).unwrap();
        dom.append_child(root, p2).unwrap();
        (dom, doc, [root, p1, t1, p2, t2])
    }

    #[test]
    fn boundary_comparison() {
        let (dom, _, [root, p1, t1, p2, t2]) = fixture();
        let bp = BoundaryPoint::new;
        assert_eq!(dom.compare_boundary(bp(t1, 1), bp(t1, 3)), Ordering::Less);
        assert_eq!(dom.compare_boundary(bp(root, 0), bp(t1, 0)), Ordering::Less);
        assert_eq!(
            dom.compare_boundary(bp(root, 1), bp(t1, 0)),
            Ordering::Greater
        );
        assert_eq!(
            dom.compare_boundary(bp(t2, 0), bp(p1, 1)),
            Ordering::Greater
        );
        assert_eq!(
            dom.compare_boundary(bp(p2, 0), bp(root, 1)),
            Ordering::Greater
        );
        assert_eq!(dom.compare_boundary(bp(root, 1), bp(p2, 0)), Ordering::Less);
    }

    #[test]
    fn set_start_end_and_to_string() {
        let (mut dom, doc, [root, _, t1, _, t2]) = fixture();
        let range = dom.create_range(doc);
        dom.set_start(range, t1, 1).unwrap();
        dom.set_end(range, t2, 3).unwrap();
        assert_eq!(dom.range_to_string(range).unwrap(), "elloWor");
        assert_eq!(dom.common_ancestor_container(range).unwrap(), root);
        // Setting the end before the start collapses.
        dom.set_end(range, t1, 0).unwrap();
        assert!(dom.range_collapsed(range));
        assert_eq!(dom.set_start(range, t1, 9), Err(DomError::IndexSize));
        let doctype = dom.create_document_type(doc, "html", "", "").unwrap();
        assert_eq!(
            dom.set_start(range, doctype, 0),
            Err(DomError::InvalidNodeType)
        );
    }

    #[test]
    fn live_updates_on_mutation() {
        let (mut dom, doc, [root, p1, t1, p2, _]) = fixture();
        let range = dom.create_range(doc);
        dom.set_start(range, root, 1).unwrap();
        dom.set_end(range, root, 2).unwrap();
        let extra = dom.create_element(doc, "hr").unwrap();
        dom.insert_before(root, extra, Some(p1)).unwrap();
        assert_eq!(dom.range_start(range).unwrap().offset, 2);
        assert_eq!(dom.range_end(range).unwrap().offset, 3);
        dom.remove(p2);
        assert_eq!(dom.range_end(range).unwrap(), BoundaryPoint::new(root, 2));
        dom.select_node_contents(range, t1).unwrap();
        dom.replace_data(t1, 1, 2, "EEEE").unwrap();
        assert_eq!(dom.range_end(range).unwrap().offset, 7);
        let tail = dom.split_text(t1, 3).unwrap();
        assert_eq!(dom.range_end(range).unwrap(), BoundaryPoint::new(tail, 4));
        dom.normalize(root);
        assert_eq!(dom.range_end(range).unwrap(), BoundaryPoint::new(t1, 7));
    }

    #[test]
    fn delete_extract_clone() {
        let (mut dom, doc, [root, _, t1, _, t2]) = fixture();
        let range = dom.create_range(doc);
        dom.set_start(range, t1, 2).unwrap();
        dom.set_end(range, t2, 2).unwrap();
        let clone = dom.clone_contents(range).unwrap();
        assert_eq!(dom.text_content(clone).unwrap(), "lloWo");
        assert_eq!(dom.child_element_count(clone), 2);
        let extracted = dom.extract_contents(range).unwrap();
        assert_eq!(dom.text_content(extracted).unwrap(), "lloWo");
        assert_eq!(dom.text_content(root).unwrap(), "Herld");
        assert!(dom.range_collapsed(range));
        assert_eq!(dom.range_start(range).unwrap(), BoundaryPoint::new(root, 1));
        dom.select_node_contents(range, root).unwrap();
        dom.delete_contents(range).unwrap();
        assert_eq!(dom.children(root).count(), 0);
    }

    #[test]
    fn insert_and_surround() {
        let (mut dom, doc, [root, p1, t1, _, _]) = fixture();
        let range = dom.create_range(doc);
        dom.set_start(range, t1, 2).unwrap();
        dom.set_end(range, t1, 4).unwrap();
        let b = dom.create_element(doc, "b").unwrap();
        dom.surround_contents(range, b).unwrap();
        assert_eq!(dom.children(p1).count(), 3);
        assert_eq!(dom.text_content(b).unwrap(), "ll");
        assert_eq!(dom.range_start(range).unwrap(), BoundaryPoint::new(p1, 1));
        let i = dom.create_element(doc, "i").unwrap();
        dom.collapse_range(range, true);
        dom.range_insert_node(range, i).unwrap();
        assert_eq!(dom.child_at(p1, 1), Some(i));
        assert_eq!(dom.range_end(range).unwrap(), BoundaryPoint::new(p1, 2));
        let _ = root;
    }

    #[test]
    fn compare_and_intersect() {
        let (mut dom, doc, [root, p1, t1, p2, _]) = fixture();
        let a = dom.create_range(doc);
        dom.select_node(a, p1).unwrap();
        let b = dom.create_range(doc);
        dom.select_node(b, p2).unwrap();
        assert_eq!(
            dom.compare_boundary_points(a, BoundaryHow::StartToStart, b),
            Ok(-1)
        );
        assert_eq!(
            dom.compare_boundary_points(a, BoundaryHow::EndToStart, b),
            Ok(-1)
        );
        assert_eq!(
            dom.compare_boundary_points(b, BoundaryHow::StartToEnd, a),
            Ok(1)
        );
        assert!(dom.intersects_node(a, t1).unwrap());
        assert!(!dom.intersects_node(a, p2).unwrap());
        assert!(dom.is_point_in_range(a, root, 1).unwrap());
        assert!(!dom.is_point_in_range(a, root, 2).unwrap());
        assert_eq!(dom.compare_point(a, root, 2), Ok(1));
        let lone = dom.create_element(doc, "x").unwrap();
        assert_eq!(dom.compare_point(a, lone, 0), Err(DomError::WrongDocument));
        assert!(!dom.is_point_in_range(a, lone, 0).unwrap());
        assert_eq!(BoundaryHow::from_u16(4), Err(DomError::NotSupported));
    }

    #[test]
    fn selection_model() {
        let (mut dom, doc, [root, p1, t1, _, t2]) = fixture();
        assert_eq!(dom.selection_range_count(doc), 0);
        assert!(dom.selection_is_collapsed(doc));
        dom.selection_collapse(doc, Some(t1), 1).unwrap();
        assert_eq!(dom.selection_range_count(doc), 1);
        dom.selection_extend(doc, t2, 2).unwrap();
        assert_eq!(dom.selection_to_string(doc), "elloWo");
        assert_eq!(dom.selection_direction(doc), SelectionDirection::Forwards);
        dom.selection_extend(doc, root, 0).unwrap();
        assert_eq!(dom.selection_direction(doc), SelectionDirection::Backwards);
        assert_eq!(dom.selection_anchor(doc), Some(BoundaryPoint::new(t1, 1)));
        assert_eq!(dom.selection_focus(doc), Some(BoundaryPoint::new(root, 0)));
        dom.selection_select_all_children(doc, p1).unwrap();
        assert!(dom.selection_contains_node(doc, t1, false));
        dom.selection_collapse_to(doc, false).unwrap();
        assert!(dom.selection_is_collapsed(doc));
        let range = dom.selection_range_at(doc, 0).unwrap();
        assert_eq!(dom.selection_range_at(doc, 1), Err(DomError::IndexSize));
        dom.selection_remove_range(doc, range).unwrap();
        assert_eq!(dom.selection_range_count(doc), 0);
        assert_eq!(
            dom.selection_collapse_to(doc, true),
            Err(DomError::InvalidState)
        );
        let lone = dom.create_element(doc, "x").unwrap();
        dom.selection_collapse(doc, Some(lone), 0).unwrap();
        assert_eq!(dom.selection_range_count(doc), 0);
    }
}
