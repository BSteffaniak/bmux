//! The DOM Standard's mutation algorithms (§4.2.3), `ChildNode` / `ParentNode` methods,
//! adoption, cloning, normalization, text content and character data (§4.10).

use crate::dom::{Activation, Dom};
use crate::error::{DomError, DomResult};
use crate::memory::value_bytes;
use crate::node::{
    Attr, DocumentData, ElementData, NodeData, NodeFlags, NodeId, NodeType, Ns, utf16_len,
    utf16_to_byte,
};
use crate::shadow::AttachShadowInit;
use crate::style::Invalidation;

/// A node or a string, for the `ParentNode` / `ChildNode` methods taking `(Node or
/// DOMString)...`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeOrText<'a> {
    /// A node.
    Node(NodeId),
    /// A string (becomes a text node).
    Text(&'a str),
}

/// `insertAdjacent*` positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdjacentPosition {
    /// `beforebegin`
    BeforeBegin,
    /// `afterbegin`
    AfterBegin,
    /// `beforeend`
    BeforeEnd,
    /// `afterend`
    AfterEnd,
}

impl AdjacentPosition {
    /// Parse a position ASCII case-insensitively.
    ///
    /// # Errors
    ///
    /// * [`DomError::Syntax`] for anything else.
    pub fn parse(text: &str) -> DomResult<Self> {
        match text.to_ascii_lowercase().as_str() {
            "beforebegin" => Ok(Self::BeforeBegin),
            "afterbegin" => Ok(Self::AfterBegin),
            "beforeend" => Ok(Self::BeforeEnd),
            "afterend" => Ok(Self::AfterEnd),
            _ => Err(DomError::Syntax),
        }
    }
}

/// `compareDocumentPosition` bits.
pub mod position {
    /// `DOCUMENT_POSITION_DISCONNECTED`
    pub const DISCONNECTED: u16 = 0x01;
    /// `DOCUMENT_POSITION_PRECEDING`
    pub const PRECEDING: u16 = 0x02;
    /// `DOCUMENT_POSITION_FOLLOWING`
    pub const FOLLOWING: u16 = 0x04;
    /// `DOCUMENT_POSITION_CONTAINS`
    pub const CONTAINS: u16 = 0x08;
    /// `DOCUMENT_POSITION_CONTAINED_BY`
    pub const CONTAINED_BY: u16 = 0x10;
    /// `DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC`
    pub const IMPLEMENTATION_SPECIFIC: u16 = 0x20;
}

impl Dom {
    // ----- Validity --------------------------------------------------------------------

    /// Whether `a` is a *host-including inclusive ancestor* of `b`.
    #[must_use]
    pub fn is_host_including_inclusive_ancestor(&self, a: NodeId, b: NodeId) -> bool {
        // (What has nothing inside needs no walk: scripts append such nodes one by one.)
        if self.first_child(a).is_none()
            && self
                .element_data(a)
                .is_none_or(|data| data.shadow_root.is_none() && data.template_contents.is_none())
        {
            return a == b;
        }
        let mut current = b;
        loop {
            if self.is_inclusive_ancestor(a, current) {
                return true;
            }
            let root = self.root(current);
            let host = match &self.node(root).data {
                NodeData::ShadowRoot(data) => Some(data.host),
                NodeData::Fragment { host } => *host,
                _ => None,
            };
            match host {
                Some(host) if self.is_alive(host) => current = host,
                _ => return false,
            }
        }
    }

    fn has_element_child(&self, parent: NodeId) -> bool {
        self.children(parent).any(|c| self.node(c).is_element())
    }

    fn doctype_following(&self, child: NodeId) -> bool {
        let mut current = self.node(child).next_sibling;
        while let Some(c) = current {
            if self.node(c).node_type() == NodeType::DocumentType {
                return true;
            }
            current = self.node(c).next_sibling;
        }
        false
    }

    fn element_preceding(&self, child: NodeId) -> bool {
        let mut current = self.node(child).prev_sibling;
        while let Some(c) = current {
            if self.node(c).is_element() {
                return true;
            }
            current = self.node(c).prev_sibling;
        }
        false
    }

    fn common_validity(&self, node: NodeId, parent: NodeId) -> DomResult<()> {
        let parent_type = self.check(parent)?.node_type();
        let node_type = self.check(node)?.node_type();
        if !matches!(
            parent_type,
            NodeType::Document | NodeType::DocumentFragment | NodeType::Element
        ) {
            return Err(DomError::HierarchyRequest);
        }
        if self.is_host_including_inclusive_ancestor(node, parent) {
            return Err(DomError::HierarchyRequest);
        }
        if matches!(node_type, NodeType::Document | NodeType::Attribute) {
            Err(DomError::HierarchyRequest)
        } else {
            Ok(())
        }
    }

    /// *Ensure pre-insert validity* of `node` into `parent` before `child`.
    ///
    /// # Errors
    ///
    /// * [`DomError::HierarchyRequest`] or [`DomError::NotFound`] as the standard specifies.
    pub fn ensure_pre_insertion_validity(
        &self,
        node: NodeId,
        parent: NodeId,
        child: Option<NodeId>,
    ) -> DomResult<()> {
        let parent_type = self.check(parent)?.node_type();
        let node_type = self.check(node)?.node_type();
        if !matches!(
            parent_type,
            NodeType::Document | NodeType::DocumentFragment | NodeType::Element
        ) {
            return Err(DomError::HierarchyRequest);
        }
        if self.is_host_including_inclusive_ancestor(node, parent) {
            return Err(DomError::HierarchyRequest);
        }
        if let Some(child) = child
            && self.check(child)?.parent != Some(parent)
        {
            return Err(DomError::NotFound);
        }
        self.common_validity(node, parent)?;
        let is_text = self.node(node).is_text();
        if (is_text && parent_type == NodeType::Document)
            || (node_type == NodeType::DocumentType && parent_type != NodeType::Document)
        {
            return Err(DomError::HierarchyRequest);
        }
        if parent_type != NodeType::Document {
            return Ok(());
        }
        let child_is_doctype =
            child.is_some_and(|c| self.node(c).node_type() == NodeType::DocumentType);
        let doctype_after = child.is_some_and(|c| self.doctype_following(c));
        match node_type {
            NodeType::DocumentFragment => {
                let elements = self.element_children(node).count();
                let has_text = self.children(node).any(|c| self.node(c).is_text());
                if elements > 1 || has_text {
                    return Err(DomError::HierarchyRequest);
                }
                if elements == 1
                    && (self.has_element_child(parent) || child_is_doctype || doctype_after)
                {
                    return Err(DomError::HierarchyRequest);
                }
            }
            NodeType::Element => {
                if self.has_element_child(parent) || child_is_doctype || doctype_after {
                    return Err(DomError::HierarchyRequest);
                }
            }
            NodeType::DocumentType => {
                let has_doctype = self.doctype(parent).is_some();
                let element_before = child.is_some_and(|c| self.element_preceding(c));
                if has_doctype
                    || element_before
                    || (child.is_none() && self.has_element_child(parent))
                {
                    return Err(DomError::HierarchyRequest);
                }
            }
            _ => {}
        }
        Ok(())
    }

    // ----- Public tree mutation ------------------------------------------------------------

    /// *Pre-insert* `node` into `parent` before `child` (`insertBefore`). Returns `node`.
    ///
    /// # Errors
    ///
    /// * The pre-insertion validity errors.
    pub fn insert_before(
        &mut self,
        parent: NodeId,
        node: NodeId,
        child: Option<NodeId>,
    ) -> DomResult<NodeId> {
        self.ensure_pre_insertion_validity(node, parent, child)?;
        let mut reference = child;
        if reference == Some(node) {
            reference = self.node(node).next_sibling;
        }
        self.insert_node(node, parent, reference, false);
        Ok(node)
    }

    /// `appendChild(node)`.
    ///
    /// # Errors
    ///
    /// * The pre-insertion validity errors.
    pub fn append_child(&mut self, parent: NodeId, node: NodeId) -> DomResult<NodeId> {
        self.insert_before(parent, node, None)
    }

    /// `replaceChild(node, child)`: replace `child` with `node` within `parent`. Returns
    /// `child`.
    ///
    /// # Errors
    ///
    /// * [`DomError::HierarchyRequest`] or [`DomError::NotFound`] as the standard specifies.
    pub fn replace_child(
        &mut self,
        parent: NodeId,
        node: NodeId,
        child: NodeId,
    ) -> DomResult<NodeId> {
        let parent_type = self.check(parent)?.node_type();
        let node_type = self.check(node)?.node_type();
        self.check(child)?;
        if !matches!(
            parent_type,
            NodeType::Document | NodeType::DocumentFragment | NodeType::Element
        ) {
            return Err(DomError::HierarchyRequest);
        }
        if self.is_host_including_inclusive_ancestor(node, parent) {
            return Err(DomError::HierarchyRequest);
        }
        if self.node(child).parent != Some(parent) {
            return Err(DomError::NotFound);
        }
        self.common_validity(node, parent)?;
        let is_text = self.node(node).is_text();
        if (is_text && parent_type == NodeType::Document)
            || (node_type == NodeType::DocumentType && parent_type != NodeType::Document)
        {
            return Err(DomError::HierarchyRequest);
        }
        if parent_type == NodeType::Document {
            let other_element = self
                .children(parent)
                .any(|c| c != child && self.node(c).is_element());
            let doctype_after = self.doctype_following(child);
            match node_type {
                NodeType::DocumentFragment => {
                    let elements = self.element_children(node).count();
                    let has_text = self.children(node).any(|c| self.node(c).is_text());
                    if elements > 1 || has_text {
                        return Err(DomError::HierarchyRequest);
                    }
                    if elements == 1 && (other_element || doctype_after) {
                        return Err(DomError::HierarchyRequest);
                    }
                }
                NodeType::Element => {
                    if other_element || doctype_after {
                        return Err(DomError::HierarchyRequest);
                    }
                }
                NodeType::DocumentType => {
                    let other_doctype = self
                        .children(parent)
                        .any(|c| c != child && self.node(c).node_type() == NodeType::DocumentType);
                    if other_doctype || self.element_preceding(child) {
                        return Err(DomError::HierarchyRequest);
                    }
                }
                _ => {}
            }
        }
        let mut reference = self.node(child).next_sibling;
        if reference == Some(node) {
            reference = self.node(node).next_sibling;
        }
        let mut previous = self.node(child).prev_sibling;
        if previous == Some(node) {
            previous = self.node(node).prev_sibling;
        }
        let mut removed = Vec::new();
        if self.node(child).parent.is_some() {
            removed.push(child);
            self.remove_node(child, true);
        }
        let nodes: Vec<NodeId> = if self.node(node).is_fragment() {
            self.children(node).collect()
        } else {
            vec![node]
        };
        self.insert_node(node, parent, reference, true);
        self.queue_tree_mutation_record(parent, nodes, removed, previous, reference);
        Ok(child)
    }

    /// `removeChild(child)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::NotFound`] when `child` is not a child of `parent`.
    pub fn remove_child(&mut self, parent: NodeId, child: NodeId) -> DomResult<NodeId> {
        self.check(parent)?;
        if self.check(child)?.parent != Some(parent) {
            return Err(DomError::NotFound);
        }
        self.remove_node(child, false);
        Ok(child)
    }

    /// `ChildNode.remove()`.
    pub fn remove(&mut self, node: NodeId) {
        if self.get(node).and_then(|n| n.parent).is_some() {
            self.remove_node(node, false);
        }
    }

    /// *Converting nodes into a node*.
    fn convert_nodes(&mut self, nodes: &[NodeOrText<'_>], document: NodeId) -> NodeId {
        let convert = |dom: &mut Self, item: &NodeOrText<'_>| match *item {
            NodeOrText::Node(node) => node,
            NodeOrText::Text(text) => dom.create_text(document, text),
        };
        if let [single] = nodes {
            return convert(self, single);
        }
        let fragment = self.create_document_fragment(document);
        for item in nodes {
            let node = convert(self, item);
            // Appending to a fresh fragment only fails for invalid nodes, which the caller's
            // pre-insert then reports.
            let _ = self.append_child(fragment, node);
        }
        fragment
    }

    fn validate_items(&self, nodes: &[NodeOrText<'_>]) -> DomResult<()> {
        for item in nodes {
            if let NodeOrText::Node(node) = item {
                let t = self.check(*node)?.node_type();
                if t == NodeType::Document {
                    return Err(DomError::HierarchyRequest);
                }
            }
        }
        Ok(())
    }

    /// `ParentNode.prepend(...nodes)`.
    ///
    /// # Errors
    ///
    /// * The pre-insertion validity errors.
    pub fn prepend(&mut self, parent: NodeId, nodes: &[NodeOrText<'_>]) -> DomResult<()> {
        self.validate_items(nodes)?;
        let document = self.node_document_for_create(parent);
        let node = self.convert_nodes(nodes, document);
        let first = self.node(parent).first_child;
        self.insert_before(parent, node, first).map(|_| ())
    }

    /// `ParentNode.append(...nodes)`.
    ///
    /// # Errors
    ///
    /// * The pre-insertion validity errors.
    pub fn append(&mut self, parent: NodeId, nodes: &[NodeOrText<'_>]) -> DomResult<()> {
        self.validate_items(nodes)?;
        let document = self.node_document_for_create(parent);
        let node = self.convert_nodes(nodes, document);
        self.append_child(parent, node).map(|_| ())
    }

    /// `ParentNode.replaceChildren(...nodes)`.
    ///
    /// # Errors
    ///
    /// * The pre-insertion validity errors.
    pub fn replace_children(&mut self, parent: NodeId, nodes: &[NodeOrText<'_>]) -> DomResult<()> {
        self.validate_items(nodes)?;
        let document = self.node_document_for_create(parent);
        let node = self.convert_nodes(nodes, document);
        self.ensure_pre_insertion_validity(node, parent, None)?;
        self.replace_all(Some(node), parent);
        Ok(())
    }

    fn node_document_for_create(&self, node: NodeId) -> NodeId {
        let n = self.node(node);
        if n.is_document() { node } else { n.owner }
    }

    /// `ChildNode.before(...nodes)`.
    ///
    /// # Errors
    ///
    /// * The pre-insertion validity errors.
    pub fn before(&mut self, node: NodeId, nodes: &[NodeOrText<'_>]) -> DomResult<()> {
        self.validate_items(nodes)?;
        let Some(parent) = self.check(node)?.parent else {
            return Ok(());
        };
        let excluded = |n: NodeId| nodes.contains(&NodeOrText::Node(n));
        let mut viable = self.node(node).prev_sibling;
        while let Some(v) = viable {
            if !excluded(v) {
                break;
            }
            viable = self.node(v).prev_sibling;
        }
        let document = self.node(node).owner;
        let new = self.convert_nodes(nodes, document);
        let reference = viable.map_or_else(
            || self.node(parent).first_child,
            |v| self.node(v).next_sibling,
        );
        self.insert_before(parent, new, reference).map(|_| ())
    }

    fn viable_next_sibling(&self, node: NodeId, nodes: &[NodeOrText<'_>]) -> Option<NodeId> {
        let mut viable = self.node(node).next_sibling;
        while let Some(v) = viable {
            if !nodes.contains(&NodeOrText::Node(v)) {
                break;
            }
            viable = self.node(v).next_sibling;
        }
        viable
    }

    /// `ChildNode.after(...nodes)`.
    ///
    /// # Errors
    ///
    /// * The pre-insertion validity errors.
    pub fn after(&mut self, node: NodeId, nodes: &[NodeOrText<'_>]) -> DomResult<()> {
        self.validate_items(nodes)?;
        let Some(parent) = self.check(node)?.parent else {
            return Ok(());
        };
        let viable = self.viable_next_sibling(node, nodes);
        let document = self.node(node).owner;
        let new = self.convert_nodes(nodes, document);
        self.insert_before(parent, new, viable).map(|_| ())
    }

    /// `ChildNode.replaceWith(...nodes)`.
    ///
    /// # Errors
    ///
    /// * The replace / pre-insertion validity errors.
    pub fn replace_with(&mut self, node: NodeId, nodes: &[NodeOrText<'_>]) -> DomResult<()> {
        self.validate_items(nodes)?;
        let Some(parent) = self.check(node)?.parent else {
            return Ok(());
        };
        let viable = self.viable_next_sibling(node, nodes);
        let document = self.node(node).owner;
        let new = self.convert_nodes(nodes, document);
        if self.node(node).parent == Some(parent) {
            self.replace_child(parent, new, node).map(|_| ())
        } else {
            self.insert_before(parent, new, viable).map(|_| ())
        }
    }

    /// `insertAdjacentElement` / `insertAdjacentText` (the *insert adjacent* algorithm).
    /// Returns the inserted node, or `None` when there is no parent for the outer positions.
    ///
    /// # Errors
    ///
    /// * The pre-insertion validity errors.
    pub fn insert_adjacent(
        &mut self,
        element: NodeId,
        position: AdjacentPosition,
        node: NodeId,
    ) -> DomResult<Option<NodeId>> {
        self.check(element)?;
        match position {
            AdjacentPosition::BeforeBegin => {
                let Some(parent) = self.node(element).parent else {
                    return Ok(None);
                };
                self.insert_before(parent, node, Some(element)).map(Some)
            }
            AdjacentPosition::AfterBegin => {
                let first = self.node(element).first_child;
                self.insert_before(element, node, first).map(Some)
            }
            AdjacentPosition::BeforeEnd => self.insert_before(element, node, None).map(Some),
            AdjacentPosition::AfterEnd => {
                let Some(parent) = self.node(element).parent else {
                    return Ok(None);
                };
                let next = self.node(element).next_sibling;
                self.insert_before(parent, node, next).map(Some)
            }
        }
    }

    // ----- The core algorithms ----------------------------------------------------------

    /// *Insert* `node` into `parent` before `child` (no validity checks).
    pub(crate) fn insert_node(
        &mut self,
        node: NodeId,
        parent: NodeId,
        child: Option<NodeId>,
        suppress_observers: bool,
    ) {
        let is_fragment = self.node(node).is_fragment();
        let owned: Vec<NodeId>;
        let nodes: &[NodeId] = if is_fragment {
            owned = self.children(node).collect();
            &owned
        } else {
            std::slice::from_ref(&node)
        };
        if nodes.is_empty() {
            return;
        }
        if is_fragment {
            for &c in nodes {
                self.remove_node(c, true);
            }
            if !self.registrations.is_empty() {
                self.queue_tree_mutation_record(node, Vec::new(), nodes.to_vec(), None, None);
            }
        }
        if let Some(child) = child
            && !self.ranges.is_empty()
        {
            let index = self.index(child);
            self.ranges_on_insert(parent, index, nodes.len());
        }
        let previous = child.map_or_else(
            || self.node(parent).last_child,
            |c| self.node(c).prev_sibling,
        );
        let parent_document = self.node_document_for_create(parent);
        for &n in nodes {
            self.adopt_into(n, parent_document);
            // Adoption may have removed `n` from a parent that is `child`'s parent, which
            // keeps `child` valid; link it now.
            self.link(parent, child, n);
            self.note_child_list(n, parent, true);
            self.note_child_name(n, parent, true);
            self.bump_version();
            // The standard assigns slots here for named shadow roots; manual roots are
            // treated alike (`find a slot` looks the node up in manually assigned nodes), as
            // engines that recompute assignments lazily behave.
            if self.shadow_root(parent).is_some() && self.is_slottable(n) {
                self.assign_a_slot(n);
            }
            if self.is_slot_in_shadow_tree(parent) && self.assigned_nodes_empty(parent) {
                self.signal_slot_change(parent);
            }
            if let Some(root) = self.tree_scope(parent) {
                self.index_tree(n, root, true);
                if self.node(root).is_shadow_root() && self.subtree_has_slot(n) {
                    self.assign_slottables_for_tree(root);
                }
            }
            self.insertion_steps(n, parent);
        }
        if !suppress_observers && !self.registrations.is_empty() {
            self.queue_tree_mutation_record(parent, nodes.to_vec(), Vec::new(), previous, child);
        }
        self.children_changed_steps(parent);
    }

    /// The insertion steps for `node` (just linked under `parent`) and its shadow-including
    /// descendants.
    fn insertion_steps(&mut self, node: NodeId, parent: NodeId) {
        let connected = self.node(parent).flags.contains(NodeFlags::CONNECTED);
        if connected {
            let n = self.node(node);
            let leaf =
                n.first_child.is_none() && n.element().is_none_or(|e| e.shadow_root.is_none());
            if leaf {
                self.mark_connected(node);
            } else {
                for d in self.shadow_including_inclusive_descendants(node) {
                    self.mark_connected(d);
                }
            }
            self.note_inserted(node, parent);
        }
        self.mark_children_dirty(parent);
    }

    /// Set the connected flag and run the post-connection steps: a connected script the
    /// parser did not insert is ready to prepare.
    fn mark_connected(&mut self, node: NodeId) {
        self.node_mut(node).flags.set(NodeFlags::CONNECTED, true);
        self.note_sheet_owner(node);
        if self.is_html_atom(node, self.known.script)
            && self
                .element_data(node)
                .is_some_and(|e| !e.script.parser_inserted && !e.script.already_started)
        {
            self.activations.push(Activation::ScriptConnected(node));
        } else if self.is_html_atom(node, self.known.iframe) {
            self.note_inserted_frame(node);
        }
    }

    fn note_inserted_frame(&mut self, node: NodeId) {
        let mut list = std::mem::take(&mut self.inserted_frames);
        // (Nobody may ask for them, as in a page without scripts.)
        if list.len() == list.capacity() {
            list.sort_unstable();
            list.dedup();
            list.retain(|&frame| self.get(frame).is_some() && self.is_connected(frame));
            list.reserve(list.len().max(4));
        }
        if list.last() != Some(&node) {
            list.push(node);
        }
        self.inserted_frames = list;
    }

    /// The `<iframe>`s put into the main document (or a shadow tree there) since the last call,
    /// in that order. One may have left it again, or be there twice.
    pub fn take_inserted_frames(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.inserted_frames)
    }

    /// Mark a newly connected subtree for styling and queue its parent's child-list change.
    fn note_inserted(&mut self, node: NodeId, parent: NodeId) {
        if self
            .node(parent)
            .flags
            .contains(NodeFlags::SUBTREE_STYLE_DIRTY)
        {
            // Already covered by the parent's pending subtree restyle.
            self.node_mut(node).flags.0 |=
                NodeFlags::STYLE_DIRTY.0 | NodeFlags::SUBTREE_STYLE_DIRTY.0;
            crate::style::note_marked(&mut self.style_marked, node);
        } else {
            self.mark_style_dirty(node, true);
            self.invalidations.push(Invalidation::Inserted(node));
        }
        self.note_children_changed(parent);
    }

    /// Queue one child-list invalidation for `parent` per flush.
    pub(crate) fn note_children_changed(&mut self, parent: NodeId) {
        self.note_sheet_owner(parent);
        let flags = &mut self.node_mut(parent).flags;
        if !flags.contains(NodeFlags::CHILDREN_CHANGED_PENDING) {
            flags.set(NodeFlags::CHILDREN_CHANGED_PENDING, true);
            self.invalidations
                .push(Invalidation::ChildrenChanged(parent));
        }
    }

    /// *Remove* `node` from its parent.
    pub(crate) fn remove_node(&mut self, node: NodeId, suppress_observers: bool) {
        let Some(parent) = self.node(node).parent else {
            return;
        };
        if !self.ranges.is_empty() {
            let index = self.index(node);
            self.ranges_on_remove(node, parent, index);
        }
        self.iterators_pre_remove(node);
        let old_previous = self.node(node).prev_sibling;
        let old_next = self.node(node).next_sibling;
        let old_root = self.tree_scope(parent);
        let was_connected = self.node(node).flags.contains(NodeFlags::CONNECTED);
        self.unlink(node);
        if was_connected {
            self.note_child_list(node, parent, false);
        }
        self.note_child_name(node, parent, false);
        // The dirty paths through the removed node end at its parent now.
        crate::style::note_marked(&mut self.style_marked, parent);
        crate::style::note_marked(&mut self.layout_marked, parent);
        self.bump_version();
        if let Some(slot) = self.assigned_slot_of(node) {
            self.assign_slottables(slot);
        }
        if self.is_slot_in_shadow_tree(parent) && self.assigned_nodes_empty(parent) {
            self.signal_slot_change(parent);
        }
        if let Some(root) = old_root {
            if self.node(root).is_shadow_root() && self.subtree_has_slot(node) {
                self.assign_slottables_for_tree(root);
                self.assign_slottables_for_tree(node);
            }
            self.index_tree(node, root, false);
        }
        self.removing_steps(node, parent, was_connected);
        if !self.registrations.is_empty() {
            let ancestors: Vec<NodeId> = self.inclusive_ancestors(parent).collect();
            self.add_transient_observers(&ancestors, node);
        }
        if !suppress_observers && !self.registrations.is_empty() {
            self.queue_tree_mutation_record(parent, Vec::new(), vec![node], old_previous, old_next);
        }
        self.children_changed_steps(parent);
        self.mark_children_dirty(parent);
        if was_connected {
            self.invalidations.push(Invalidation::Removed {
                node,
                parent,
                prev: old_previous,
                next: old_next,
            });
            self.note_children_changed(parent);
        }
    }

    fn removing_steps(&mut self, node: NodeId, old_parent: NodeId, was_connected: bool) {
        // The parser's form association does not survive a move.
        if let Some(data) = self.element_data_mut(node) {
            data.form_owner = None;
        }
        if was_connected {
            let descendants = self.shadow_including_inclusive_descendants(node);
            for &d in &descendants {
                self.node_mut(d).flags.set(NodeFlags::CONNECTED, false);
                self.note_sheet_owner(d);
            }
            self.focus_fixup_on_remove(node, old_parent);
            if !self.top_layer.is_empty() {
                self.leave_top_layer_on_remove(node);
            }
        }
    }

    /// *Replace all* of `parent`'s children with `node` (or nothing).
    pub(crate) fn replace_all(&mut self, node: Option<NodeId>, parent: NodeId) {
        let removed: Vec<NodeId> = self.children(parent).collect();
        let added: Vec<NodeId> = match node {
            None => Vec::new(),
            Some(n) if self.node(n).is_fragment() => self.children(n).collect(),
            Some(n) => vec![n],
        };
        for &c in &removed {
            self.remove_node(c, true);
        }
        if let Some(n) = node {
            self.insert_node(n, parent, None, true);
        }
        if !added.is_empty() || !removed.is_empty() {
            self.queue_tree_mutation_record(parent, added, removed, None, None);
        }
    }

    /// *Adopt* `node` into `document` (`document.adoptNode`). Returns `node`.
    ///
    /// # Errors
    ///
    /// * [`DomError::NotSupported`] for documents.
    /// * [`DomError::HierarchyRequest`] for shadow roots.
    pub fn adopt_node(&mut self, document: NodeId, node: NodeId) -> DomResult<NodeId> {
        self.check(document)?;
        let n = self.check(node)?;
        if n.is_document() {
            return Err(DomError::NotSupported);
        }
        if n.is_shadow_root() {
            return Err(DomError::HierarchyRequest);
        }
        if let NodeData::Fragment { host: Some(host) } = n.data
            && self.is_alive(host)
        {
            return Ok(node);
        }
        self.adopt_into(node, document);
        Ok(node)
    }

    pub(crate) fn adopt_into(&mut self, node: NodeId, document: NodeId) {
        // (Every insertion comes here, and few have more to adopt: the list starts empty.)
        let mut work = Vec::new();
        let mut next = Some((node, document));
        while let Some((node, document)) = next.take().or_else(|| work.pop()) {
            if self.node(node).parent.is_some() {
                self.remove_node(node, false);
            }
            if self.node(node).owner == document {
                continue;
            }
            let mut contents = Vec::new();
            for d in self.shadow_including_inclusive_descendants(node) {
                let from = std::mem::replace(&mut self.node_mut(d).owner, document);
                self.count_nodes(from, -1);
                self.count_nodes(document, 1);
                if let Some(c) = self.element_data(d).and_then(|e| e.template_contents)
                    && !self.node(c).is_shadow_root()
                {
                    contents.push(c);
                }
            }
            // The adopting steps of template elements: their contents move to the new
            // document's template contents owner.
            if !contents.is_empty() {
                let owner = self.template_contents_owner(document);
                work.extend(contents.into_iter().rev().map(|c| (c, owner)));
            }
        }
    }

    /// `document.importNode(node, deep)`: a clone in `document`.
    ///
    /// # Errors
    ///
    /// * [`DomError::NotSupported`] for documents and shadow roots.
    pub fn import_node(&mut self, document: NodeId, node: NodeId, deep: bool) -> DomResult<NodeId> {
        let n = self.check(node)?;
        if n.is_document() || n.is_shadow_root() {
            return Err(DomError::NotSupported);
        }
        Ok(self.clone_node_into(node, Some(document), deep, None))
    }

    /// `cloneNode(deep)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::NotSupported`] for shadow roots.
    pub fn clone_node(&mut self, node: NodeId, deep: bool) -> DomResult<NodeId> {
        if self.check(node)?.is_shadow_root() {
            return Err(DomError::NotSupported);
        }
        Ok(self.clone_node_into(node, None, deep, None))
    }

    /// *Clone a node*. (Work waits on a list, not the stack: trees can be deeper than it.)
    pub(crate) fn clone_node_into(
        &mut self,
        node: NodeId,
        document: Option<NodeId>,
        subtree: bool,
        parent: Option<NodeId>,
    ) -> NodeId {
        let document = document.unwrap_or_else(|| self.node(node).owner);
        let mut work = Vec::new();
        let copy = self.clone_one_into(node, document, subtree, parent, &mut work);
        while let Some((node, document, parent)) = work.pop() {
            self.clone_one_into(node, document, true, Some(parent), &mut work);
        }
        copy
    }

    /// Clones `node` itself under `parent` and, for a `subtree`, adds what is below it to
    /// `work`: the nodes to clone whole, their documents and their parents, last first. (The
    /// contents of a clonable shadow root always follow.)
    fn clone_one_into(
        &mut self,
        node: NodeId,
        document: NodeId,
        subtree: bool,
        parent: Option<NodeId>,
        work: &mut Vec<(NodeId, NodeId, NodeId)>,
    ) -> NodeId {
        let copy = self.clone_single_node(node, document);
        let contents = self.cloning_steps(node, copy, subtree);
        if let Some(parent) = parent {
            self.insert_node(copy, parent, None, false);
        }
        let start = work.len();
        if let Some((contents, copy_contents)) = contents {
            let owner = self.node(copy_contents).owner;
            work.extend(self.children(contents).map(|c| (c, owner, copy_contents)));
        }
        if subtree {
            work.extend(self.children(node).map(|c| (c, document, copy)));
        }
        let shadow = self.element_data(node).and_then(|data| data.shadow_root);
        if let Some(shadow) = shadow
            && let NodeData::ShadowRoot(data) = &self.node(shadow).data
            && data.clonable
        {
            let init = AttachShadowInit {
                mode: data.mode,
                clonable: true,
                serializable: data.serializable,
                delegates_focus: data.delegates_focus,
                slot_assignment: data.slot_assignment,
            };
            let declarative = data.declarative;
            if let Ok(copy_shadow) = self.attach_shadow_unchecked(copy, init) {
                if let NodeData::ShadowRoot(d) = &mut self.node_mut(copy_shadow).data {
                    d.declarative = declarative;
                }
                work.extend(self.children(shadow).map(|c| (c, document, copy_shadow)));
            }
        }
        work[start..].reverse();
        copy
    }

    fn clone_single_node(&mut self, node: NodeId, document: NodeId) -> NodeId {
        let data = match &self.node(node).data {
            NodeData::Element(element) => {
                let name = element.name;
                let attrs: Vec<Attr> = element.attrs.clone();
                let defined = element.defined;
                let copy = self.new_element(document, name, attrs);
                if let Some(data) = self.element_data_mut(copy) {
                    data.defined = defined;
                }
                return copy;
            }
            NodeData::Document(data) => {
                let DocumentData {
                    is_html,
                    quirks_mode,
                    content_type,
                    url,
                    ..
                } = data.as_ref();
                let (is_html, quirks_mode, content_type, url) =
                    (*is_html, *quirks_mode, content_type.clone(), url.clone());
                let copy = self.create_document(is_html);
                if let Some(data) = self.document_data_mut(copy) {
                    data.quirks_mode = quirks_mode;
                    data.content_type = content_type;
                    data.url = url;
                }
                return copy;
            }
            NodeData::Fragment { .. } | NodeData::ShadowRoot(_) => {
                NodeData::Fragment { host: None }
            }
            other => other.clone(),
        };
        self.alloc(Some(document), data)
    }

    /// The HTML cloning steps: form state, script flags and template contents (the two
    /// fragments between which the caller clones, for a `subtree`).
    fn cloning_steps(
        &mut self,
        node: NodeId,
        copy: NodeId,
        subtree: bool,
    ) -> Option<(NodeId, NodeId)> {
        let source = self.element_data(node)?;
        let form = source.form.clone();
        let bytes = value_bytes(form.as_deref());
        let script = source.script;
        let contents = source.template_contents;
        if let Some(data) = self.element_data_mut(copy) {
            data.script.already_started = script.already_started;
            // (Elements of the same name both have form state, or neither.)
            if form.is_some() && data.form.is_some() {
                let old = value_bytes(data.form.as_deref());
                data.form = form;
                self.note_bytes(old, bytes);
            }
        }
        if !subtree {
            return None;
        }
        let copy_contents = self.element_data(copy).and_then(|d| d.template_contents);
        contents.zip(copy_contents)
    }

    // ----- Normalize, text content, character data -----------------------------------------

    /// `normalize()`.
    pub fn normalize(&mut self, node: NodeId) {
        if !self.is_alive(node) {
            return;
        }
        let mut current = self.node(node).first_child;
        while let Some(text) = current {
            if !self.node(text).is_exclusive_text() {
                current = self.next_in_tree(text, node);
                continue;
            }
            let length = self.length(text);
            if length == 0 {
                current = self.next_skipping_children(text, node);
                self.remove_node(text, false);
                continue;
            }
            let mut data = String::new();
            let mut following = Vec::new();
            let mut next = self.node(text).next_sibling;
            while let Some(n) = next {
                let Some(s) = self.exclusive_text_data(n) else {
                    break;
                };
                data.push_str(s);
                following.push(n);
                next = self.node(n).next_sibling;
            }
            // (Empty ones after it are removed in their turn.)
            if data.is_empty() {
                current = self.next_skipping_children(text, node);
                continue;
            }
            self.replace_data_internal(text, length, 0, &data);
            let mut offset = length;
            let parent = self.node(text).parent;
            for &n in &following {
                let index = self.index(n);
                self.ranges_on_normalize(n, text, offset, parent, index);
                offset += self.length(n);
            }
            for &n in &following {
                self.remove_node(n, false);
            }
            current = self.next_skipping_children(text, node);
        }
    }

    fn exclusive_text_data(&self, node: NodeId) -> Option<&str> {
        match &self.node(node).data {
            NodeData::Text(text) => Some(text),
            _ => None,
        }
    }

    /// `textContent` getter (`None` for documents and doctypes).
    #[must_use]
    pub fn text_content(&self, node: NodeId) -> Option<String> {
        let n = self.node(node);
        match &n.data {
            NodeData::Document(_) | NodeData::Doctype(_) => None,
            NodeData::Element(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot(_) => {
                Some(self.descendant_text_content(node))
            }
            _ => n.character_data().map(str::to_string),
        }
    }

    /// `textContent` setter.
    pub fn set_text_content(&mut self, node: NodeId, value: &str) {
        let Some(n) = self.get(node) else {
            return;
        };
        match &n.data {
            NodeData::Document(_) | NodeData::Doctype(_) => {}
            NodeData::Element(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot(_) => {
                let document = n.owner;
                let text = (!value.is_empty()).then(|| self.create_text(document, value));
                self.replace_all(text, node);
            }
            _ => {
                let length = self.length(node);
                self.replace_data_internal(node, 0, length, value);
            }
        }
    }

    /// `nodeValue` getter: character data, else `None`.
    #[must_use]
    pub fn node_value(&self, node: NodeId) -> Option<String> {
        self.node(node).character_data().map(str::to_string)
    }

    /// `nodeValue` setter (only character data changes).
    pub fn set_node_value(&mut self, node: NodeId, value: &str) {
        if self.get(node).and_then(|n| n.character_data()).is_some() {
            let length = self.length(node);
            self.replace_data_internal(node, 0, length, value);
        }
    }

    /// `CharacterData.data`.
    #[must_use]
    pub fn data(&self, node: NodeId) -> Option<&str> {
        self.get(node).and_then(|n| n.character_data())
    }

    /// Set `CharacterData.data`.
    pub fn set_data(&mut self, node: NodeId, value: &str) {
        self.set_node_value(node, value);
    }

    /// `substringData(offset, count)` in UTF-16 code units.
    ///
    /// # Errors
    ///
    /// * [`DomError::IndexSize`] when `offset` is past the end.
    /// * [`DomError::InvalidNodeType`] when the node is not character data.
    pub fn substring_data(&self, node: NodeId, offset: usize, count: usize) -> DomResult<String> {
        let data = self
            .check(node)?
            .character_data()
            .ok_or(DomError::InvalidNodeType)?;
        let start = utf16_to_byte(data, offset).ok_or(DomError::IndexSize)?;
        let end = utf16_to_byte(data, offset.saturating_add(count)).unwrap_or(data.len());
        Ok(data[start..end].to_string())
    }

    /// `appendData(data)`.
    pub fn append_data(&mut self, node: NodeId, data: &str) {
        if self.get(node).and_then(|n| n.character_data()).is_some() {
            self.append_data_internal(node, data);
        }
    }

    /// `insertData(offset, data)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::IndexSize`] when `offset` is past the end.
    pub fn insert_data(&mut self, node: NodeId, offset: usize, data: &str) -> DomResult<()> {
        self.replace_data(node, offset, 0, data)
    }

    /// `deleteData(offset, count)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::IndexSize`] when `offset` is past the end.
    pub fn delete_data(&mut self, node: NodeId, offset: usize, count: usize) -> DomResult<()> {
        self.replace_data(node, offset, count, "")
    }

    /// `replaceData(offset, count, data)`: *replace data*.
    ///
    /// # Errors
    ///
    /// * [`DomError::IndexSize`] when `offset` is past the end.
    /// * [`DomError::InvalidNodeType`] when the node is not character data.
    pub fn replace_data(
        &mut self,
        node: NodeId,
        offset: usize,
        count: usize,
        data: &str,
    ) -> DomResult<()> {
        self.check(node)?
            .character_data()
            .ok_or(DomError::InvalidNodeType)?;
        if offset > self.length(node) {
            return Err(DomError::IndexSize);
        }
        self.replace_data_internal(node, offset, count, data);
        Ok(())
    }

    /// *Replace data* with a valid offset.
    pub(crate) fn replace_data_internal(
        &mut self,
        node: NodeId,
        offset: usize,
        count: usize,
        data: &str,
    ) {
        let length = self.length(node);
        let count = count.min(length.saturating_sub(offset));
        if !self.registrations.is_empty() {
            let old = self
                .node(node)
                .character_data()
                .unwrap_or_default()
                .to_string();
            self.queue_character_data_record(node, &old);
        }
        if let Some(text) = self.node_mut(node).character_data_mut() {
            let start = utf16_to_byte(text, offset).unwrap_or(text.len());
            let end = utf16_to_byte(text, offset + count).unwrap_or(text.len());
            text.replace_range(start..end, data);
            self.note_bytes(end - start, data.len());
        }
        self.bump_version();
        if !self.ranges.is_empty() {
            self.ranges_on_replace_data(node, offset, count, utf16_len(data));
        }
        self.character_data_changed(node);
    }

    /// Append to character data (*replace data* at the end with count 0), without UTF-16
    /// offset scans when no range or observer needs them.
    pub(crate) fn append_data_internal(&mut self, node: NodeId, data: &str) {
        if !self.ranges.is_empty() || !self.registrations.is_empty() {
            let length = self.length(node);
            self.replace_data_internal(node, length, 0, data);
            return;
        }
        if let Some(text) = self.node_mut(node).character_data_mut() {
            text.push_str(data);
            self.note_bytes(0, data.len());
        }
        self.bump_version();
        self.character_data_changed(node);
    }

    fn character_data_changed(&mut self, node: NodeId) {
        // The text node itself is marked, so layout can update its text in place.
        if self.node(node).parent.is_some() {
            self.mark_layout_dirty(node);
        }
        if let Some(parent) = self.node(node).parent {
            self.children_changed_steps(parent);
            self.mark_layout_dirty(parent);
            if self.is_connected(node) && self.node(node).is_text() {
                self.note_children_changed(parent);
            }
        }
    }

    /// `splitText(offset)`. Returns the new text node.
    ///
    /// # Errors
    ///
    /// * [`DomError::IndexSize`] when `offset` is past the end.
    /// * [`DomError::InvalidNodeType`] when the node is not a text node.
    pub fn split_text(&mut self, node: NodeId, offset: usize) -> DomResult<NodeId> {
        if !self.check(node)?.is_text() {
            return Err(DomError::InvalidNodeType);
        }
        let length = self.length(node);
        if offset > length {
            return Err(DomError::IndexSize);
        }
        let count = length - offset;
        let new_data = self.substring_data(node, offset, count)?;
        let document = self.node(node).owner;
        let new_node = match self.node(node).data {
            NodeData::CData(_) => self.alloc(Some(document), NodeData::CData(new_data)),
            _ => self.create_text(document, &new_data),
        };
        if let Some(parent) = self.node(node).parent {
            let next = self.node(node).next_sibling;
            self.insert_node(new_node, parent, next, false);
            let index = self.index(node);
            self.ranges_on_split(node, new_node, offset, parent, index);
        }
        self.replace_data_internal(node, offset, count, "");
        Ok(new_node)
    }

    /// `Text.wholeText`: the data of the contiguous text nodes around `node`.
    #[must_use]
    pub fn whole_text(&self, node: NodeId) -> String {
        let mut first = node;
        while let Some(prev) = self.node(first).prev_sibling {
            if !self.node(prev).is_text() {
                break;
            }
            first = prev;
        }
        let mut out = String::new();
        let mut current = Some(first);
        while let Some(c) = current {
            match &self.node(c).data {
                NodeData::Text(t) | NodeData::CData(t) => out.push_str(t),
                _ => break,
            }
            current = self.node(c).next_sibling;
        }
        out
    }

    // ----- Comparison ---------------------------------------------------------------------

    /// `compareDocumentPosition(other)` from `node`'s point of view.
    #[must_use]
    pub fn compare_document_position(&self, node: NodeId, other: NodeId) -> u16 {
        use position::{
            CONTAINED_BY, CONTAINS, DISCONNECTED, FOLLOWING, IMPLEMENTATION_SPECIFIC, PRECEDING,
        };
        if node == other {
            return 0;
        }
        if self.root(node) != self.root(other) {
            let order = if other.to_bits() < node.to_bits() {
                PRECEDING
            } else {
                FOLLOWING
            };
            return DISCONNECTED | IMPLEMENTATION_SPECIFIC | order;
        }
        if self.is_ancestor(other, node) {
            return CONTAINS | PRECEDING;
        }
        if self.is_ancestor(node, other) {
            return CONTAINED_BY | FOLLOWING;
        }
        if self.precedes(other, node) {
            PRECEDING
        } else {
            FOLLOWING
        }
    }

    /// `isEqualNode(other)`.
    #[must_use]
    pub fn is_equal_node(&self, a: NodeId, b: NodeId) -> bool {
        let mut pairs = vec![(a, b)];
        while let Some((a, b)) = pairs.pop() {
            if !self.is_equal_alone(a, b) {
                return false;
            }
            let mut ca = self.children(a);
            let mut cb = self.children(b);
            loop {
                match (ca.next(), cb.next()) {
                    (None, None) => break,
                    (Some(x), Some(y)) => pairs.push((x, y)),
                    _ => return false,
                }
            }
        }
        true
    }

    /// Whether two nodes are equal but for their children.
    fn is_equal_alone(&self, a: NodeId, b: NodeId) -> bool {
        let (na, nb) = (self.node(a), self.node(b));
        if na.node_type() != nb.node_type() {
            return false;
        }
        match (&na.data, &nb.data) {
            (NodeData::Doctype(x), NodeData::Doctype(y)) => x == y,
            (NodeData::Element(x), NodeData::Element(y)) => Self::elements_equal(x, y),
            (
                NodeData::ProcessingInstruction { target, data },
                NodeData::ProcessingInstruction {
                    target: t2,
                    data: d2,
                },
            ) => target == t2 && data == d2,
            (NodeData::Text(x), NodeData::Text(y))
            | (NodeData::CData(x), NodeData::CData(y))
            | (NodeData::Comment(x), NodeData::Comment(y)) => x == y,
            _ => true,
        }
    }

    fn elements_equal(x: &ElementData, y: &ElementData) -> bool {
        x.name == y.name
            && x.attrs.len() == y.attrs.len()
            && x.attrs.iter().all(|a| {
                y.attrs.iter().any(|b| {
                    a.name.ns == b.name.ns && a.name.local == b.name.local && a.value == b.value
                })
            })
    }

    // ----- Namespace lookup -----------------------------------------------------------------

    /// *Locate a namespace* for `prefix` (`lookupNamespaceURI`).
    #[must_use]
    pub fn lookup_namespace_uri(&self, node: NodeId, prefix: Option<&str>) -> Option<String> {
        let prefix = prefix.filter(|p| !p.is_empty());
        let mut element = match &self.node(node).data {
            NodeData::Element(_) => Some(node),
            NodeData::Document(_) => self.document_element(node),
            NodeData::Doctype(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot(_) => None,
            _ => self.parent_element(node),
        };
        while let Some(current) = element {
            let data = self.element_data(current)?;
            if prefix == Some("xml") {
                return Some(crate::node::XML_NS.to_string());
            }
            if prefix == Some("xmlns") {
                return Some(crate::node::XMLNS_NS.to_string());
            }
            let element_prefix = data.name.prefix.map(|p| self.atom(p));
            if data.name.ns != Ns::None && element_prefix == prefix {
                return Some(data.name.ns.url(&self.atoms).to_string());
            }
            for attr in &data.attrs {
                if attr.name.ns != Ns::Xmlns {
                    continue;
                }
                let attr_prefix = attr.name.prefix.map(|p| self.atom(p));
                let local = self.atom(attr.name.local);
                let matches = prefix.map_or_else(
                    || attr_prefix.is_none() && local == "xmlns",
                    |p| attr_prefix == Some("xmlns") && local == p,
                );
                if matches {
                    return (!attr.value.is_empty()).then(|| attr.value.clone());
                }
            }
            element = self.parent_element(current);
        }
        None
    }

    /// `lookupPrefix(namespace)`.
    #[must_use]
    pub fn lookup_prefix(&self, node: NodeId, namespace: Option<&str>) -> Option<String> {
        let namespace = namespace.filter(|n| !n.is_empty())?;
        let element = match &self.node(node).data {
            NodeData::Element(_) => Some(node),
            NodeData::Document(_) => self.document_element(node),
            NodeData::Doctype(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot(_) => None,
            _ => self.parent_element(node),
        }?;
        self.locate_prefix(element, namespace)
    }

    fn locate_prefix(&self, element: NodeId, namespace: &str) -> Option<String> {
        let mut next = Some(element);
        while let Some(element) = next {
            let data = self.element_data(element)?;
            if data.name.ns.url(&self.atoms) == namespace
                && let Some(prefix) = data.name.prefix
            {
                return Some(self.atom(prefix).to_string());
            }
            for attr in &data.attrs {
                if attr.name.ns == Ns::Xmlns
                    && attr.name.prefix.map(|p| self.atom(p)) == Some("xmlns")
                    && attr.value == namespace
                {
                    return Some(self.atom(attr.name.local).to_string());
                }
            }
            next = self.parent_element(element);
        }
        None
    }

    /// `isDefaultNamespace(namespace)`.
    #[must_use]
    pub fn is_default_namespace(&self, node: NodeId, namespace: Option<&str>) -> bool {
        let namespace = namespace.filter(|n| !n.is_empty());
        self.lookup_namespace_uri(node, None).as_deref() == namespace
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (Dom, NodeId, NodeId) {
        let mut dom = Dom::new();
        let doc = dom.document();
        let html = dom.create_element(doc, "html").unwrap();
        dom.append_child(doc, html).unwrap();
        (dom, doc, html)
    }

    #[test]
    fn append_insert_remove() {
        let (mut dom, doc, html) = setup();
        let a = dom.create_element(doc, "a").unwrap();
        let b = dom.create_element(doc, "b").unwrap();
        dom.append_child(html, b).unwrap();
        dom.insert_before(html, a, Some(b)).unwrap();
        assert_eq!(dom.children(html).collect::<Vec<_>>(), vec![a, b]);
        assert!(dom.is_connected(a));
        dom.remove_child(html, a).unwrap();
        assert!(!dom.is_connected(a));
        assert_eq!(dom.remove_child(html, a), Err(DomError::NotFound));
        // Inserting before itself is a no-op move.
        dom.insert_before(html, b, Some(b)).unwrap();
        assert_eq!(dom.children(html).collect::<Vec<_>>(), vec![b]);
    }

    #[test]
    fn hierarchy_errors() {
        let (mut dom, doc, html) = setup();
        let div = dom.create_element(doc, "div").unwrap();
        dom.append_child(html, div).unwrap();
        assert_eq!(dom.append_child(div, html), Err(DomError::HierarchyRequest));
        assert_eq!(dom.append_child(div, div), Err(DomError::HierarchyRequest));
        let text = dom.create_text(doc, "x");
        assert_eq!(dom.append_child(doc, text), Err(DomError::HierarchyRequest));
        assert_eq!(dom.append_child(text, div), Err(DomError::HierarchyRequest));
        let second = dom.create_element(doc, "body").unwrap();
        assert_eq!(
            dom.append_child(doc, second),
            Err(DomError::HierarchyRequest)
        );
        let doctype = dom.create_document_type(doc, "html", "", "").unwrap();
        // A doctype after the document element is refused.
        assert_eq!(
            dom.append_child(doc, doctype),
            Err(DomError::HierarchyRequest)
        );
        dom.insert_before(doc, doctype, Some(html)).unwrap();
        let other_doc = dom.create_document(true);
        assert_eq!(
            dom.append_child(div, other_doc),
            Err(DomError::HierarchyRequest)
        );
        let stranger = dom.create_element(doc, "p").unwrap();
        assert_eq!(
            dom.insert_before(html, stranger, Some(stranger)),
            Err(DomError::NotFound)
        );
    }

    #[test]
    fn fragment_insertion_moves_children() {
        let (mut dom, doc, html) = setup();
        let frag = dom.create_document_fragment(doc);
        let a = dom.create_element(doc, "a").unwrap();
        let b = dom.create_text(doc, "b");
        dom.append_child(frag, a).unwrap();
        dom.append_child(frag, b).unwrap();
        dom.append_child(html, frag).unwrap();
        assert_eq!(dom.children(html).collect::<Vec<_>>(), vec![a, b]);
        assert!(!dom.has_child_nodes(frag));
    }

    #[test]
    fn replace_child_and_with() {
        let (mut dom, doc, html) = setup();
        let a = dom.create_element(doc, "a").unwrap();
        let b = dom.create_element(doc, "b").unwrap();
        let c = dom.create_element(doc, "c").unwrap();
        dom.append_child(html, a).unwrap();
        dom.append_child(html, b).unwrap();
        assert_eq!(dom.replace_child(html, c, a), Ok(a));
        assert_eq!(dom.children(html).collect::<Vec<_>>(), vec![c, b]);
        dom.replace_with(b, &[NodeOrText::Text("x"), NodeOrText::Node(a)])
            .unwrap();
        assert_eq!(dom.text_content(html).unwrap(), "x");
        assert_eq!(dom.child_element_count(html), 2);
        dom.before(c, &[NodeOrText::Text("0")]).unwrap();
        dom.after(c, &[NodeOrText::Text("1")]).unwrap();
        assert_eq!(dom.text_content(html).unwrap(), "01x");
        dom.prepend(html, &[NodeOrText::Text("<")]).unwrap();
        dom.append(html, &[NodeOrText::Text(">")]).unwrap();
        assert_eq!(dom.text_content(html).unwrap(), "<01x>");
        dom.replace_children(html, &[NodeOrText::Text("only")])
            .unwrap();
        assert_eq!(dom.children(html).count(), 1);
    }

    #[test]
    fn text_content_and_data() {
        let (mut dom, doc, html) = setup();
        dom.set_text_content(html, "hello");
        let text = dom.first_child(html).unwrap();
        assert_eq!(dom.data(text), Some("hello"));
        dom.append_data(text, " world");
        dom.insert_data(text, 0, ">").unwrap();
        dom.delete_data(text, 1, 1).unwrap();
        assert_eq!(dom.data(text), Some(">ello world"));
        assert_eq!(dom.replace_data(text, 100, 0, ""), Err(DomError::IndexSize));
        assert_eq!(dom.substring_data(text, 1, 4).unwrap(), "ello");
        assert_eq!(dom.substring_data(text, 1, 400).unwrap(), "ello world");
        assert_eq!(dom.text_content(doc), None);
        dom.set_text_content(html, "");
        assert!(!dom.has_child_nodes(html));
    }

    #[test]
    fn split_and_normalize() {
        let (mut dom, doc, html) = setup();
        let text = dom.create_text(doc, "abcdef");
        dom.append_child(html, text).unwrap();
        let tail = dom.split_text(text, 2).unwrap();
        assert_eq!(dom.data(text), Some("ab"));
        assert_eq!(dom.data(tail), Some("cdef"));
        assert_eq!(dom.next_sibling(text), Some(tail));
        assert_eq!(dom.whole_text(tail), "abcdef");
        let empty = dom.create_text(doc, "");
        dom.append_child(html, empty).unwrap();
        dom.normalize(html);
        assert_eq!(dom.children(html).collect::<Vec<_>>(), vec![text]);
        assert_eq!(dom.data(text), Some("abcdef"));
        assert_eq!(dom.split_text(text, 7), Err(DomError::IndexSize));
    }

    #[test]
    fn clone_deep_and_shallow() {
        let (mut dom, doc, html) = setup();
        let div = dom.create_element(doc, "div").unwrap();
        dom.set_attribute(div, "id", "x").unwrap();
        let text = dom.create_text(doc, "t");
        dom.append_child(div, text).unwrap();
        dom.append_child(html, div).unwrap();
        let shallow = dom.clone_node(div, false).unwrap();
        assert!(!dom.has_child_nodes(shallow));
        assert_eq!(dom.get_attribute(shallow, "id").as_deref(), Some("x"));
        let deep = dom.clone_node(div, true).unwrap();
        assert!(dom.is_equal_node(div, deep));
        assert!(!dom.is_connected(deep));
        dom.set_attribute(deep, "id", "y").unwrap();
        assert!(!dom.is_equal_node(div, deep));
    }

    #[test]
    fn adopt_and_import() {
        let (mut dom, doc, html) = setup();
        let other = dom.create_html_document(None);
        let div = dom.create_element(doc, "div").unwrap();
        dom.append_child(html, div).unwrap();
        dom.adopt_node(other, div).unwrap();
        assert_eq!(dom.parent(div), None);
        assert_eq!(dom.owner_document(div), Some(other));
        assert_eq!(dom.adopt_node(other, doc), Err(DomError::NotSupported));
        let copy = dom.import_node(doc, div, true).unwrap();
        assert_eq!(dom.owner_document(copy), Some(doc));
    }

    #[test]
    fn compare_positions() {
        use position::*;
        let (mut dom, doc, html) = setup();
        let a = dom.create_element(doc, "a").unwrap();
        let b = dom.create_element(doc, "b").unwrap();
        dom.append_child(html, a).unwrap();
        dom.append_child(html, b).unwrap();
        assert_eq!(dom.compare_document_position(a, b), FOLLOWING);
        assert_eq!(dom.compare_document_position(b, a), PRECEDING);
        assert_eq!(dom.compare_document_position(a, html), CONTAINS | PRECEDING);
        assert_eq!(
            dom.compare_document_position(html, a),
            CONTAINED_BY | FOLLOWING
        );
        let lone = dom.create_element(doc, "c").unwrap();
        let p = dom.compare_document_position(a, lone);
        assert_eq!(
            p & (DISCONNECTED | IMPLEMENTATION_SPECIFIC),
            DISCONNECTED | IMPLEMENTATION_SPECIFIC
        );
        let q = dom.compare_document_position(lone, a);
        assert_ne!(p & (PRECEDING | FOLLOWING), q & (PRECEDING | FOLLOWING));
        assert!(dom.contains(html, Some(a)));
        assert!(!dom.contains(a, Some(html)));
        assert!(!dom.contains(a, None));
    }

    #[test]
    fn namespace_lookup() {
        let (mut dom, doc, html) = setup();
        let svg = dom
            .create_element_ns(doc, Some(crate::node::SVG_NS), "s:svg")
            .unwrap();
        dom.append_child(html, svg).unwrap();
        dom.set_attribute_ns(svg, Some(crate::node::XMLNS_NS), "xmlns:x", "urn:x")
            .unwrap();
        assert_eq!(
            dom.lookup_namespace_uri(svg, Some("s")).as_deref(),
            Some(crate::node::SVG_NS)
        );
        assert_eq!(
            dom.lookup_namespace_uri(svg, Some("x")).as_deref(),
            Some("urn:x")
        );
        assert_eq!(dom.lookup_prefix(svg, Some("urn:x")).as_deref(), Some("x"));
        assert_eq!(
            dom.lookup_prefix(svg, Some(crate::node::SVG_NS)).as_deref(),
            Some("s")
        );
        assert_eq!(
            dom.lookup_namespace_uri(html, None).as_deref(),
            Some(crate::node::HTML_NS)
        );
        assert!(dom.is_default_namespace(html, Some(crate::node::HTML_NS)));
        assert_eq!(
            dom.lookup_namespace_uri(doc, Some("xml")).as_deref(),
            Some(crate::node::XML_NS)
        );
    }
}
