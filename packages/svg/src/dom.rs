//! Lowering an inline `<svg>` from a `bmux_dom` document into the internal model.

use std::collections::BTreeMap;

use bmux_dom::Dom;
use bmux_dom::node::{NodeId as DomId, NodeType};

use crate::doc::{Doc, NodeId, SVG_NS, XLINK_NS};
use crate::{Error, Limits};

/// Split a qualified attribute name into a namespace and local name the way an HTML
/// parser leaves foreign attributes (`xlink:href`, `xml:space`).
fn attribute_name(qualified: &str) -> Option<String> {
    match qualified.split_once(':') {
        Some(("xlink", local)) => Doc::attribute_name(XLINK_NS, local),
        Some(("xml", local)) => Doc::attribute_name(crate::xml::XML_NAMESPACE, local),
        Some(_) => None,
        None if qualified == "xmlns" => None,
        None => Some(qualified.to_owned()),
    }
}

pub fn from_dom(dom: &Dom, svg: DomId, limits: &Limits) -> Result<Doc, Error> {
    if dom.namespace_uri(svg) != Some(SVG_NS) || dom.local_name(svg) != Some("svg") {
        return Err(Error::NotAnSvg);
    }
    let mut doc = Doc::new(limits);
    let mut stack: Vec<(DomId, Option<NodeId>, usize)> = vec![(svg, None, 0)];
    while let Some((node, parent, depth)) = stack.pop() {
        if depth > limits.max_depth.saturating_mul(4) {
            return Err(Error::ElementsLimitReached);
        }
        match dom.node_type(node) {
            NodeType::Element => {
                if dom.namespace_uri(node) != Some(SVG_NS) {
                    continue;
                }
                let Some(local) = dom.local_name(node) else {
                    continue;
                };
                let mut attrs = BTreeMap::new();
                for a in dom.attributes(node) {
                    if let Some(name) = attribute_name(&dom.attr_qualified_name(a)) {
                        attrs.insert(name, a.value.clone());
                    }
                }
                let id = doc.push_element(parent, local, attrs)?;
                for c in dom.children(node).collect::<Vec<DomId>>().into_iter().rev() {
                    stack.push((c, Some(id), depth + 1));
                }
            }
            NodeType::Text | NodeType::CDataSection => {
                if let (Some(p), Some(text)) = (parent, dom.data(node)) {
                    doc.push_text(p, text)?;
                }
            }
            _ => {}
        }
    }
    Ok(doc)
}
