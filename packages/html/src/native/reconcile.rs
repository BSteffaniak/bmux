//! Reconciling a live document with a new parse of its source (streaming documents).
//!
//! The new source is parsed into a second document of the same arena; nodes whose kind,
//! tag, namespace and attributes are unchanged are kept (changed text is updated in place),
//! mismatching subtrees are replaced by the new parse's nodes, and the scratch document is
//! freed. Unchanged nodes keep their ids, styles and layout caches.

use bmux_dom::{Dom as Arena, NodeData, NodeId as Id};
use bmux_html_parser::ParseOpts;
use bmux_html_parser::encoding::Encoding;

/// Replace the main document's content with a parse of `source`.
pub fn replace(dom: &mut Arena, source: &str) {
    let opts = ParseOpts {
        transport_encoding: Some(Encoding::Utf8),
        ..super::parse::options(false)
    };
    let scratch = dom.parse_html_document(source.as_bytes(), opts);
    let live = dom.document();
    // (A list, not recursion: scripts can have nested the live tree deeper than the stack.)
    let mut pairs = vec![(live, scratch)];
    while let Some((live, fresh)) = pairs.pop() {
        reconcile_children(dom, live, fresh, &mut pairs);
    }
    let _ = dom.free(scratch);
}

/// Whether two nodes can be kept as one (their children are reconciled separately).
fn same_shape(dom: &Arena, a: Id, b: Id) -> bool {
    match (&dom.node(a).data, &dom.node(b).data) {
        (NodeData::Element(x), NodeData::Element(y)) => {
            x.name.ns == y.name.ns
                && dom.local_name(a) == dom.local_name(b)
                && x.attrs.len() == y.attrs.len()
                && dom
                    .attribute_names(a)
                    .iter()
                    .all(|name| dom.get_attribute(a, name) == dom.get_attribute(b, name))
        }
        (NodeData::Text(_), NodeData::Text(_))
        | (NodeData::Comment(_), NodeData::Comment(_))
        | (NodeData::Doctype(_), NodeData::Doctype(_)) => true,
        _ => false,
    }
}

/// Reconciles the children of two kept nodes; those kept in turn go to `pairs`.
fn reconcile_children(dom: &mut Arena, live: Id, fresh: Id, pairs: &mut Vec<(Id, Id)>) {
    let old: Vec<Id> = dom.children(live).collect();
    let new: Vec<Id> = dom.children(fresh).collect();
    for (index, &incoming) in new.iter().enumerate() {
        match old.get(index) {
            Some(&current) if same_shape(dom, current, incoming) => {
                let text = match &dom.node(incoming).data {
                    NodeData::Text(text) | NodeData::Comment(text) => Some(text.clone()),
                    _ => None,
                };
                if let Some(text) = text {
                    if dom.node(current).character_data() != Some(text.as_str()) {
                        dom.set_data(current, &text);
                    }
                } else {
                    pairs.push((current, incoming));
                }
            }
            Some(&current) => {
                let _ = dom.insert_before(live, incoming, Some(current));
                dom.remove(current);
                let _ = dom.free(current);
            }
            None => {
                let _ = dom.insert_before(live, incoming, None);
            }
        }
    }
    for &extra in old.iter().skip(new.len()) {
        dom.remove(extra);
        let _ = dom.free(extra);
    }
}
