//! Reconciling a document with a new parse of its source.
//!
//! A streaming page is parsed again in full for every update: html5ever closes
//! open elements itself, and implied tags, misnested formatting and foster
//! parenting can restructure earlier nodes, so a new source is not guaranteed
//! to extend the old tree. [`plan`] walks the live tree and the new parse
//! together and keeps every node whose tag, namespace and attributes are
//! unchanged; text that changed is updated in place, and only mismatching
//! subtrees are replaced. Kept nodes stay clean, so the next style and layout
//! pass only visits the changed spine.

use blitz_dom::{BaseDocument, DocumentMutator, NodeData, NodeId};

/// One change to the live tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Set the text of a live text or comment node.
    SetText(NodeId, String),
    /// Replace a live node with a copy of a new node.
    Replace(NodeId, NodeId),
    /// Remove a live node.
    Remove(NodeId),
    /// Append a copy of a new node to a live parent.
    Append(NodeId, NodeId),
}

/// Whether two nodes can be kept as one: the same kind, and for elements the
/// same name and attributes (their children are compared separately).
fn same_shell(live: &blitz_dom::Node, new: &blitz_dom::Node) -> bool {
    match (&live.data, &new.data) {
        (NodeData::Element(live), NodeData::Element(new)) => {
            live.name == new.name && *live.attrs == *new.attrs
        }
        (NodeData::Text(_), NodeData::Text(_))
        | (NodeData::Comment { .. }, NodeData::Comment { .. })
        | (NodeData::Document(_), NodeData::Document(_)) => true,
        _ => false,
    }
}

/// The text of a text or comment node.
fn text(node: &blitz_dom::Node) -> Option<&str> {
    match &node.data {
        NodeData::Text(text) => Some(&text.content),
        NodeData::Comment { contents } => Some(contents),
        _ => None,
    }
}

/// Children that are part of the parsed tree (anonymous layout blocks are not).
fn tree_children(doc: &BaseDocument, id: NodeId) -> Vec<NodeId> {
    doc.get_node(id)
        .map(|node| {
            node.children
                .iter()
                .copied()
                .filter(|child| {
                    doc.get_node(*child)
                        .is_some_and(|node| !matches!(node.data, NodeData::AnonymousBlock(_)))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The changes that turn the children of `live` (in `live_doc`) into those of
/// `new` (in `new_doc`), depth first.
pub fn plan(
    live_doc: &BaseDocument,
    live: NodeId,
    new_doc: &BaseDocument,
    new: NodeId,
    ops: &mut Vec<Op>,
) {
    let live_children = tree_children(live_doc, live);
    let new_children = tree_children(new_doc, new);
    for index in 0..live_children.len().max(new_children.len()) {
        match (live_children.get(index), new_children.get(index)) {
            (Some(&live_child), Some(&new_child)) => {
                let (Some(live_node), Some(new_node)) =
                    (live_doc.get_node(live_child), new_doc.get_node(new_child))
                else {
                    continue;
                };
                if !same_shell(live_node, new_node) {
                    ops.push(Op::Replace(live_child, new_child));
                    continue;
                }
                match (text(live_node), text(new_node)) {
                    (Some(old), Some(text)) if old != text => {
                        ops.push(Op::SetText(live_child, text.to_owned()));
                    }
                    (Some(_), Some(_)) => {}
                    _ => plan(live_doc, live_child, new_doc, new_child, ops),
                }
            }
            (Some(&live_child), None) => ops.push(Op::Remove(live_child)),
            (None, Some(&new_child)) => ops.push(Op::Append(live, new_child)),
            (None, None) => {}
        }
    }
}

/// Every node of the subtree at `id`, `id` included.
pub fn subtree(doc: &BaseDocument, id: NodeId, out: &mut Vec<NodeId>) {
    out.push(id);
    if let Some(node) = doc.get_node(id) {
        for &child in &node.children {
            subtree(doc, child, out);
        }
    }
}

/// A copy of the node `id` of `from`, children included, created detached by
/// `mutator`. `None` for node kinds a parse does not produce in a tree.
fn import(mutator: &mut DocumentMutator<'_>, from: &BaseDocument, id: NodeId) -> Option<NodeId> {
    let node = from.get_node(id)?;
    match &node.data {
        NodeData::Element(element) => {
            let copy = mutator.create_element(element.name.clone(), element.attrs.to_vec());
            for &child in &node.children {
                if let Some(child) = import(mutator, from, child) {
                    mutator.append_children(copy, &[child]);
                }
            }
            Some(copy)
        }
        NodeData::Text(text) => Some(mutator.create_text_node(&text.content)),
        NodeData::Comment { contents } => Some(mutator.create_comment_node(contents)),
        NodeData::Document(_) | NodeData::AnonymousBlock(_) => None,
    }
}

/// Apply `ops` to the live document through `mutator`, copying new nodes from
/// `from`.
pub fn apply(mutator: &mut DocumentMutator<'_>, from: &BaseDocument, ops: Vec<Op>) {
    for op in ops {
        match op {
            Op::SetText(id, text) => mutator.set_node_text(id, &text),
            Op::Replace(old, new) => {
                if let Some(copy) = import(mutator, from, new) {
                    mutator.insert_nodes_before(old, &[copy]);
                }
                mutator.remove_and_drop_node(old);
            }
            Op::Remove(id) => {
                mutator.remove_and_drop_node(id);
            }
            Op::Append(parent, new) => {
                if let Some(copy) = import(mutator, from, new) {
                    mutator.append_children(parent, &[copy]);
                }
            }
        }
    }
}
