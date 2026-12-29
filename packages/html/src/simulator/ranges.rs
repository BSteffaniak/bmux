//! The two ends of the scripts' ranges, which move when the tree or the text changes, and the
//! changes of a part of a text.

use std::collections::BTreeMap;

use crate::models::NodeId;
use crate::seams::{Boundary, Dom as _, NodeKind};

use super::SimulatorPage;

/// All ranges, by their numbers.
#[derive(Debug, Default)]
pub(super) struct Ranges {
    ends: BTreeMap<u64, [Boundary; 2]>,
    last: u64,
}

impl Ranges {
    pub(super) fn add(&mut self, node: NodeId) -> u64 {
        self.last += 1;
        self.ends.insert(self.last, [(node, 0); 2]);
        self.last
    }

    pub(super) fn at(&self, number: u64) -> Option<(Boundary, Boundary)> {
        self.ends.get(&number).map(|&ends| ends.into())
    }

    pub(super) fn set(&mut self, number: u64, start: Boundary, end: Boundary) {
        if let Some(ends) = self.ends.get_mut(&number) {
            *ends = [start, end];
        }
    }

    pub(super) fn remove(&mut self, number: u64) {
        self.ends.remove(&number);
    }

    /// Forget those at a node that is freed.
    pub(super) fn forget(&mut self, node: NodeId) {
        self.ends
            .retain(|_, ends| ends.iter().all(|&(at, _)| at != node));
    }

    fn each(&mut self, mut change: impl FnMut(&mut Boundary)) {
        self.ends.values_mut().flatten().for_each(&mut change);
    }

    /// A child was inserted at `index` of `parent`.
    pub(super) fn inserted(&mut self, parent: NodeId, index: usize) {
        self.each(|(node, offset)| {
            if *node == parent && *offset > index {
                *offset += 1;
            }
        });
    }
}

/// Where the UTF-16 offset `offset` is in `text`, in bytes.
fn byte_of(text: &str, offset: usize) -> usize {
    let mut units = 0;
    text.char_indices()
        .find(|&(_, character)| {
            let is_there = units >= offset;
            units += character.len_utf16();
            is_there
        })
        .map_or(text.len(), |(at, _)| at)
}

impl SimulatorPage {
    fn index(&self, node: NodeId) -> usize {
        self.parent(node)
            .and_then(|parent| self.children(parent).iter().position(|&at| at == node))
            .unwrap_or(0)
    }

    /// `removed` is about to leave its parent.
    pub(super) fn ranges_before_removal(&mut self, removed: NodeId) {
        let Some(parent) = self
            .parent(removed)
            .filter(|_| !self.ranges.ends.is_empty())
        else {
            return;
        };
        let index = self.index(removed);
        let mut ranges = std::mem::take(&mut self.ranges);
        ranges.each(|end| {
            if self.holds(removed, end.0) {
                *end = (parent, index);
            } else if end.0 == parent && end.1 > index {
                end.1 -= 1;
            }
        });
        self.ranges = ranges;
    }

    /// Replace `count` units of a node's text from `offset` on.
    pub(super) fn replace_text(&mut self, id: NodeId, offset: usize, count: usize, data: &str) {
        let Some(node) = self.nodes.get_mut(&id.0) else {
            return;
        };
        let count = count.min(node.text.encode_utf16().count().saturating_sub(offset));
        let (from, to) = (
            byte_of(&node.text, offset),
            byte_of(&node.text, offset + count),
        );
        node.text.replace_range(from..to, data);
        self.dirty = true;
        let added = data.encode_utf16().count();
        self.ranges.each(|(node, at)| {
            if *node != id || *at <= offset {
                return;
            }
            *at = if *at <= offset + count {
                offset
            } else {
                *at + added - count
            };
        });
    }

    /// Move what is after `offset` of a text into a new one after it, which is given.
    pub(super) fn split(&mut self, id: NodeId, offset: usize) -> Option<NodeId> {
        let node = self.nodes.get(&id.0)?;
        let units: Vec<u16> = node.text.encode_utf16().collect();
        let rest = String::from_utf16_lossy(units.get(offset..)?);
        let (kind, document) = (node.kind, node.document);
        let new = NodeId(self.alloc(kind));
        if let Some(node) = self.nodes.get_mut(&new.0) {
            node.text = rest;
            node.document = document;
        }
        if let Some(parent) = self.parent(id) {
            let next = self.next_sibling(id);
            self.attach(parent.0, new.0, next.map(|next| next.0));
            let index = self.index(id);
            self.ranges.each(|(node, at)| {
                if *node == id && *at > offset {
                    (*node, *at) = (new, *at - offset);
                } else if *node == parent && *at == index + 1 {
                    *at += 1;
                }
            });
        }
        self.replace_text(id, offset, usize::MAX - offset, "");
        Some(new)
    }

    /// Join the texts below `root` that are next to each other, and remove empty ones.
    pub(super) fn join_texts(&mut self, root: NodeId) {
        let mut parents = vec![root];
        while let Some(parent) = parents.pop() {
            let children = self.children(parent);
            let is_text = |page: &Self, node| page.kind(node) == Some(NodeKind::Text);
            let mut at = 0;
            while let Some(&first) = children.get(at) {
                at += 1;
                if !is_text(self, first) {
                    parents.push(first);
                    continue;
                }
                let mut length = self.text_content(first).encode_utf16().count();
                if length == 0 {
                    self.detach(first.0);
                    continue;
                }
                let following: Vec<(NodeId, String)> = children[at..]
                    .iter()
                    .take_while(|&&node| is_text(self, node))
                    .map(|&node| (node, self.text_content(node)))
                    .collect();
                let data: String = following.iter().map(|(_, text)| text.as_str()).collect();
                // (Empty ones after it are removed in their turn.)
                if data.is_empty() {
                    continue;
                }
                at += following.len();
                self.replace_text(first, length, 0, &data);
                let index = self.index(first) + 1;
                for (n, (child, text)) in following.iter().enumerate() {
                    self.ranges.each(|(node, at)| {
                        if node == child {
                            (*node, *at) = (first, *at + length);
                        } else if *node == parent && *at == index + n {
                            (*node, *at) = (first, length);
                        }
                    });
                    length += text.encode_utf16().count();
                }
                for (child, _) in following {
                    self.detach(child.0);
                }
            }
        }
    }
}
