//! Traversal (DOM §6): `NodeIterator` (live, with the pre-removing steps) and `TreeWalker`,
//! with `whatToShow` masks and host filter callbacks.

use crate::dom::Dom;
use crate::node::{NodeId, NodeType};

/// `NodeFilter.SHOW_*` masks.
pub mod show {
    /// `SHOW_ALL`
    pub const ALL: u32 = 0xFFFF_FFFF;
    /// `SHOW_ELEMENT`
    pub const ELEMENT: u32 = 0x1;
    /// `SHOW_ATTRIBUTE`
    pub const ATTRIBUTE: u32 = 0x2;
    /// `SHOW_TEXT`
    pub const TEXT: u32 = 0x4;
    /// `SHOW_CDATA_SECTION`
    pub const CDATA_SECTION: u32 = 0x8;
    /// `SHOW_PROCESSING_INSTRUCTION`
    pub const PROCESSING_INSTRUCTION: u32 = 0x40;
    /// `SHOW_COMMENT`
    pub const COMMENT: u32 = 0x80;
    /// `SHOW_DOCUMENT`
    pub const DOCUMENT: u32 = 0x100;
    /// `SHOW_DOCUMENT_TYPE`
    pub const DOCUMENT_TYPE: u32 = 0x200;
    /// `SHOW_DOCUMENT_FRAGMENT`
    pub const DOCUMENT_FRAGMENT: u32 = 0x400;
}

/// A filter's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterResult {
    /// `FILTER_ACCEPT`
    Accept,
    /// `FILTER_REJECT` (skips the subtree for tree walkers)
    Reject,
    /// `FILTER_SKIP`
    Skip,
}

/// A host filter: `None` accepts everything `whatToShow` shows. The callback may mutate the
/// DOM.
pub type Filter<'a> = Option<&'a mut dyn FnMut(&mut Dom, NodeId) -> FilterResult>;

/// A live node iterator handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IteratorId(pub u64);

#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorData {
    pub(crate) root: NodeId,
    pub(crate) reference: NodeId,
    pub(crate) pointer_before_reference: bool,
    pub(crate) what_to_show: u32,
}

const fn shows(what_to_show: u32, node_type: NodeType) -> bool {
    let bit = (node_type as u16).saturating_sub(1);
    what_to_show & (1u32 << bit) != 0
}

fn filter_node(
    dom: &mut Dom,
    what_to_show: u32,
    filter: &mut Filter<'_>,
    node: NodeId,
) -> FilterResult {
    if !shows(what_to_show, dom.node(node).node_type()) {
        return FilterResult::Skip;
    }
    filter
        .as_mut()
        .map_or(FilterResult::Accept, |f| f(dom, node))
}

impl Dom {
    /// `document.createNodeIterator(root, whatToShow)`.
    pub fn create_node_iterator(&mut self, root: NodeId, what_to_show: u32) -> IteratorId {
        let id = IteratorId(self.next_iterator);
        self.next_iterator += 1;
        self.iterators.insert(
            id,
            IteratorData {
                root,
                reference: root,
                pointer_before_reference: true,
                what_to_show,
            },
        );
        id
    }

    /// Forget a node iterator (the host garbage-collected it).
    pub fn release_node_iterator(&mut self, iterator: IteratorId) {
        self.iterators.remove(&iterator);
    }

    /// `referenceNode` and `pointerBeforeReferenceNode`.
    #[must_use]
    pub fn node_iterator_reference(&self, iterator: IteratorId) -> Option<(NodeId, bool)> {
        self.iterators
            .get(&iterator)
            .map(|it| (it.reference, it.pointer_before_reference))
    }

    /// Move a node iterator to `node` (a host that runs the filters itself).
    pub fn move_node_iterator(&mut self, iterator: IteratorId, node: NodeId, before: bool) {
        if let Some(it) = self.iterators.get_mut(&iterator) {
            it.reference = node;
            it.pointer_before_reference = before;
        }
    }

    /// `nextNode()`.
    pub fn node_iterator_next(
        &mut self,
        iterator: IteratorId,
        filter: Filter<'_>,
    ) -> Option<NodeId> {
        self.node_iterator_traverse(iterator, filter, true)
    }

    /// `previousNode()`.
    pub fn node_iterator_previous(
        &mut self,
        iterator: IteratorId,
        filter: Filter<'_>,
    ) -> Option<NodeId> {
        self.node_iterator_traverse(iterator, filter, false)
    }

    fn node_iterator_traverse(
        &mut self,
        iterator: IteratorId,
        mut filter: Filter<'_>,
        next: bool,
    ) -> Option<NodeId> {
        let it = *self.iterators.get(&iterator)?;
        let mut node = it.reference;
        let mut before = it.pointer_before_reference;
        loop {
            if next {
                if before {
                    before = false;
                } else {
                    node = self.next_in_tree(node, it.root)?;
                }
            } else if before {
                if node == it.root {
                    return None;
                }
                node = self.previous_in_tree(node)?;
            } else {
                before = true;
            }
            let result = filter_node(self, it.what_to_show, &mut filter, node);
            if result == FilterResult::Accept {
                break;
            }
        }
        if let Some(data) = self.iterators.get_mut(&iterator) {
            data.reference = node;
            data.pointer_before_reference = before;
        }
        Some(node)
    }

    /// The `NodeIterator` pre-removing steps for every live iterator.
    pub(crate) fn iterators_pre_remove(&mut self, removed: NodeId) {
        if self.iterators.is_empty() {
            return;
        }
        let ids: Vec<IteratorId> = self.iterators.keys().copied().collect();
        for id in ids {
            let mut it = self.iterators[&id];
            if !self.is_inclusive_ancestor(removed, it.reference)
                || self.is_inclusive_ancestor(removed, it.root)
            {
                continue;
            }
            if self.root(removed) != self.root(it.root) {
                continue;
            }
            let mut done = false;
            if it.pointer_before_reference {
                match self.next_skipping_children(removed, it.root) {
                    Some(next) => {
                        it.reference = next;
                        done = true;
                    }
                    None => it.pointer_before_reference = false,
                }
            }
            if !done {
                it.reference = self.node(removed).prev_sibling.map_or_else(
                    || self.node(removed).parent.unwrap_or(it.root),
                    |mut prev| {
                        while let Some(last) = self.node(prev).last_child {
                            prev = last;
                        }
                        prev
                    },
                );
            }
            self.iterators.insert(id, it);
        }
    }
}

/// A `TreeWalker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeWalker {
    /// `root`.
    pub root: NodeId,
    /// `whatToShow`.
    pub what_to_show: u32,
    /// `currentNode`.
    pub current: NodeId,
}

impl TreeWalker {
    /// `document.createTreeWalker(root, whatToShow)`.
    #[must_use]
    pub const fn new(root: NodeId, what_to_show: u32) -> Self {
        Self {
            root,
            what_to_show,
            current: root,
        }
    }

    fn filter(&self, dom: &mut Dom, filter: &mut Filter<'_>, node: NodeId) -> FilterResult {
        filter_node(dom, self.what_to_show, filter, node)
    }

    /// `parentNode()`.
    pub fn parent_node(&mut self, dom: &mut Dom, mut filter: Filter<'_>) -> Option<NodeId> {
        let mut node = Some(self.current);
        while let Some(n) = node {
            if n == self.root {
                break;
            }
            node = dom.parent(n);
            if let Some(p) = node
                && self.filter(dom, &mut filter, p) == FilterResult::Accept
            {
                self.current = p;
                return Some(p);
            }
        }
        None
    }

    fn traverse_children(
        &mut self,
        dom: &mut Dom,
        mut filter: Filter<'_>,
        first: bool,
    ) -> Option<NodeId> {
        let child_of = |dom: &Dom, n: NodeId| {
            if first {
                dom.first_child(n)
            } else {
                dom.last_child(n)
            }
        };
        let sibling_of = |dom: &Dom, n: NodeId| {
            if first {
                dom.next_sibling(n)
            } else {
                dom.previous_sibling(n)
            }
        };
        let mut node = child_of(dom, self.current);
        'outer: while let Some(n) = node {
            let result = self.filter(dom, &mut filter, n);
            if result == FilterResult::Accept {
                self.current = n;
                return Some(n);
            }
            if result == FilterResult::Skip
                && let Some(child) = child_of(dom, n)
            {
                node = Some(child);
                continue;
            }
            let mut current = n;
            loop {
                if let Some(sibling) = sibling_of(dom, current) {
                    node = Some(sibling);
                    continue 'outer;
                }
                let parent = dom.parent(current);
                match parent {
                    None => return None,
                    Some(p) if p == self.root || p == self.current => return None,
                    Some(p) => current = p,
                }
            }
        }
        None
    }

    /// `firstChild()`.
    pub fn first_child(&mut self, dom: &mut Dom, filter: Filter<'_>) -> Option<NodeId> {
        self.traverse_children(dom, filter, true)
    }

    /// `lastChild()`.
    pub fn last_child(&mut self, dom: &mut Dom, filter: Filter<'_>) -> Option<NodeId> {
        self.traverse_children(dom, filter, false)
    }

    fn traverse_siblings(
        &mut self,
        dom: &mut Dom,
        mut filter: Filter<'_>,
        next: bool,
    ) -> Option<NodeId> {
        let mut node = self.current;
        if node == self.root {
            return None;
        }
        loop {
            let mut sibling = if next {
                dom.next_sibling(node)
            } else {
                dom.previous_sibling(node)
            };
            while let Some(s) = sibling {
                node = s;
                let result = self.filter(dom, &mut filter, node);
                if result == FilterResult::Accept {
                    self.current = node;
                    return Some(node);
                }
                sibling = if next {
                    dom.first_child(node)
                } else {
                    dom.last_child(node)
                };
                if result == FilterResult::Reject || sibling.is_none() {
                    sibling = if next {
                        dom.next_sibling(node)
                    } else {
                        dom.previous_sibling(node)
                    };
                }
            }
            node = dom.parent(node)?;
            if node == self.root {
                return None;
            }
            if self.filter(dom, &mut filter, node) == FilterResult::Accept {
                return None;
            }
        }
    }

    /// `nextSibling()`.
    pub fn next_sibling(&mut self, dom: &mut Dom, filter: Filter<'_>) -> Option<NodeId> {
        self.traverse_siblings(dom, filter, true)
    }

    /// `previousSibling()`.
    pub fn previous_sibling(&mut self, dom: &mut Dom, filter: Filter<'_>) -> Option<NodeId> {
        self.traverse_siblings(dom, filter, false)
    }

    /// `previousNode()`.
    pub fn previous_node(&mut self, dom: &mut Dom, mut filter: Filter<'_>) -> Option<NodeId> {
        let mut node = self.current;
        while node != self.root {
            let mut sibling = dom.previous_sibling(node);
            while let Some(s) = sibling {
                node = s;
                let mut result = self.filter(dom, &mut filter, node);
                while result != FilterResult::Reject
                    && let Some(last) = dom.last_child(node)
                {
                    node = last;
                    result = self.filter(dom, &mut filter, node);
                }
                if result == FilterResult::Accept {
                    self.current = node;
                    return Some(node);
                }
                sibling = dom.previous_sibling(node);
            }
            if node == self.root {
                return None;
            }
            node = dom.parent(node)?;
            if self.filter(dom, &mut filter, node) == FilterResult::Accept {
                self.current = node;
                return Some(node);
            }
        }
        None
    }

    /// `nextNode()`.
    pub fn next_node(&mut self, dom: &mut Dom, mut filter: Filter<'_>) -> Option<NodeId> {
        let mut node = self.current;
        let mut result = FilterResult::Accept;
        loop {
            while result != FilterResult::Reject
                && let Some(child) = dom.first_child(node)
            {
                node = child;
                result = self.filter(dom, &mut filter, node);
                if result == FilterResult::Accept {
                    self.current = node;
                    return Some(node);
                }
            }
            let mut temporary = Some(node);
            let mut found = false;
            while let Some(t) = temporary {
                if t == self.root {
                    return None;
                }
                if let Some(sibling) = dom.next_sibling(t) {
                    node = sibling;
                    found = true;
                    break;
                }
                temporary = dom.parent(t);
            }
            if !found {
                return None;
            }
            result = self.filter(dom, &mut filter, node);
            if result == FilterResult::Accept {
                self.current = node;
                return Some(node);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// root(a(a1, a2), b, c(c1))
    fn tree() -> (Dom, NodeId, Vec<NodeId>) {
        let mut dom = Dom::new();
        let doc = dom.document();
        let root = dom.create_element(doc, "div").unwrap();
        let mut nodes = Vec::new();
        for name in ["a", "a1", "a2", "b", "c", "c1"] {
            nodes.push(dom.create_element(doc, name).unwrap());
        }
        dom.append_child(root, nodes[0]).unwrap();
        dom.append_child(nodes[0], nodes[1]).unwrap();
        dom.append_child(nodes[0], nodes[2]).unwrap();
        dom.append_child(root, nodes[3]).unwrap();
        dom.append_child(root, nodes[4]).unwrap();
        dom.append_child(nodes[4], nodes[5]).unwrap();
        (dom, root, nodes)
    }

    #[test]
    fn node_iterator_walks_and_survives_removal() {
        let (mut dom, root, n) = tree();
        let it = dom.create_node_iterator(root, show::ALL);
        assert_eq!(dom.node_iterator_next(it, None), Some(root));
        assert_eq!(dom.node_iterator_next(it, None), Some(n[0]));
        assert_eq!(dom.node_iterator_next(it, None), Some(n[1]));
        // Removing the reference's ancestor moves the reference.
        dom.remove(n[0]);
        assert_eq!(dom.node_iterator_reference(it), Some((root, false)));
        assert_eq!(dom.node_iterator_next(it, None), Some(n[3]));
        assert_eq!(dom.node_iterator_previous(it, None), Some(n[3]));
        assert_eq!(dom.node_iterator_previous(it, None), Some(root));
        assert_eq!(dom.node_iterator_previous(it, None), None);
    }

    #[test]
    fn node_iterator_filters() {
        let (mut dom, root, n) = tree();
        let it = dom.create_node_iterator(root, show::ELEMENT);
        let mut skip_a = |dom: &mut Dom, node: NodeId| {
            if dom.local_name(node) == Some("a") {
                FilterResult::Skip
            } else {
                FilterResult::Accept
            }
        };
        let mut seen = Vec::new();
        while let Some(node) = dom.node_iterator_next(it, Some(&mut skip_a)) {
            seen.push(node);
        }
        assert_eq!(seen, vec![root, n[1], n[2], n[3], n[4], n[5]]);
    }

    #[test]
    fn tree_walker_navigation() {
        let (mut dom, root, n) = tree();
        let mut walker = TreeWalker::new(root, show::ELEMENT);
        assert_eq!(walker.first_child(&mut dom, None), Some(n[0]));
        assert_eq!(walker.next_sibling(&mut dom, None), Some(n[3]));
        assert_eq!(walker.next_sibling(&mut dom, None), Some(n[4]));
        assert_eq!(walker.next_sibling(&mut dom, None), None);
        assert_eq!(walker.last_child(&mut dom, None), Some(n[5]));
        assert_eq!(walker.parent_node(&mut dom, None), Some(n[4]));
        assert_eq!(walker.previous_node(&mut dom, None), Some(n[3]));
        assert_eq!(walker.previous_node(&mut dom, None), Some(n[2]));
        assert_eq!(walker.previous_node(&mut dom, None), Some(n[1]));
        assert_eq!(walker.previous_node(&mut dom, None), Some(n[0]));
        assert_eq!(walker.previous_node(&mut dom, None), Some(root));
        assert_eq!(walker.previous_node(&mut dom, None), None);
        let mut order = Vec::new();
        while let Some(node) = walker.next_node(&mut dom, None) {
            order.push(node);
        }
        assert_eq!(order, n);
    }

    #[test]
    fn tree_walker_reject_skips_subtree() {
        let (mut dom, root, n) = tree();
        let mut walker = TreeWalker::new(root, show::ALL);
        let mut reject_a = |dom: &mut Dom, node: NodeId| {
            if dom.local_name(node) == Some("a") {
                FilterResult::Reject
            } else {
                FilterResult::Accept
            }
        };
        let mut order = Vec::new();
        while let Some(node) = walker.next_node(&mut dom, Some(&mut reject_a)) {
            order.push(node);
        }
        assert_eq!(order, vec![n[3], n[4], n[5]]);
        let mut skip_a = |dom: &mut Dom, node: NodeId| {
            if dom.local_name(node) == Some("a") {
                FilterResult::Skip
            } else {
                FilterResult::Accept
            }
        };
        let mut walker = TreeWalker::new(root, show::ALL);
        assert_eq!(walker.first_child(&mut dom, Some(&mut skip_a)), Some(n[1]));
    }
}
