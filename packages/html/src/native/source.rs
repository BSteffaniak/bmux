//! The page as `bmux_layout` sees it: elements with their prepared styles, text nodes,
//! generated content (`::marker`, `::before`, `::after`), replaced elements with natural
//! sizes, line breaks and table spans.

use std::collections::BTreeMap;

use bmux_css::properties::ComputedValues;
use bmux_dom::{Dom as Arena, NodeData as ArenaData, NodeId as Id};
use bmux_layout::input::{
    ElementData, ElementKind, LayoutSource, NodeData, NodeKey, PseudoKind, ReplacedContent,
    TableSpans,
};

use super::style::{Generated, Styles, generated_key, split_key};

/// The layout input over the page's arena and styles.
pub struct Source<'a> {
    /// The arena.
    pub dom: &'a Arena,
    /// Prepared styles and generated content.
    pub styles: &'a Styles,
    /// Natural sizes of replaced elements, by element id bits.
    pub replaced: &'a BTreeMap<u64, ReplacedContent>,
    /// The style of nodes that have none (they generate no boxes).
    pub hidden: &'a ComputedValues,
    /// Lay out with the page's cascaded values instead of the cell-normalized ones (script
    /// geometry in CSS px).
    pub geometry: bool,
}

/// Whether an element's children are hidden by a closed `<details>` (all but its summary).
fn closed_details(dom: &Arena, element: Id) -> bool {
    dom.is_html_element(element, "details") && dom.get_attribute(element, "open").is_none()
}

#[cfg(test)]
thread_local! {
    /// Children [`box_children`] went through.
    pub static LISTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The children of `element` that generate boxes, in flat-tree order.
pub fn box_children(dom: &Arena, element: Id, out: &mut Vec<Id>) {
    #[cfg(test)]
    LISTED.set(LISTED.get() + dom.children(element).count());
    let children: Vec<Id> = if dom.shadow_root(element).is_some() || dom.is_slot(element) {
        dom.flat_tree_children(element)
    } else {
        dom.children(element).collect()
    };
    if closed_details(dom, element) {
        if let Some(summary) = children
            .iter()
            .copied()
            .find(|&child| dom.is_html_element(child, "summary"))
        {
            out.push(summary);
        }
        return;
    }
    if dom.is_html_element(element, "select") {
        return;
    }
    for child in children {
        match dom.node(child).data {
            ArenaData::Element(_) | ArenaData::Text(_) | ArenaData::CData(_) => out.push(child),
            _ => {}
        }
    }
}

/// Whether [`box_children`] of `parent` lists `child`, without listing them all.
pub fn is_box_child(dom: &Arena, parent: Id, child: Id) -> bool {
    if !matches!(
        dom.node(child).data,
        ArenaData::Element(_) | ArenaData::Text(_) | ArenaData::CData(_)
    ) || dom.is_html_element(parent, "select")
        || !dom.is_flat_tree_child(parent, child)
    {
        return false;
    }
    // A closed `<details>` shows only its first summary.
    !closed_details(dom, parent)
        || (dom.is_html_element(child, "summary")
            && !std::iter::successors(dom.previous_sibling(child), |&at| dom.previous_sibling(at))
                .any(|at| dom.is_html_element(at, "summary")))
}

/// Table spans from `colspan` / `rowspan` / `span`.
fn spans(dom: &Arena, element: Id) -> TableSpans {
    let number = |name: &str, default: u32| {
        dom.get_attribute(element, name)
            .and_then(|value| value.trim().parse::<u32>().ok())
            .unwrap_or(default)
    };
    match dom.local_name(element) {
        Some("td" | "th") => TableSpans {
            colspan: number("colspan", 1).clamp(1, 1000),
            rowspan: number("rowspan", 1).min(65_534),
        },
        Some("col" | "colgroup") => TableSpans {
            colspan: number("span", 1).clamp(1, 1000),
            rowspan: 1,
        },
        _ => TableSpans::default(),
    }
}

impl LayoutSource for Source<'_> {
    fn root(&self) -> Option<NodeKey> {
        let root = self.dom.document_element(self.dom.document())?;
        self.styles.get(root).map(|_| NodeKey(root.to_bits()))
    }

    fn propagates_overflow(&self) -> bool {
        true
    }

    fn body(&self) -> Option<NodeKey> {
        let root = self.dom.document_element(self.dom.document())?;
        if !self.dom.is_html_element(root, "html") {
            return None;
        }
        self.dom
            .element_children(root)
            .find(|&child| self.dom.is_html_element(child, "body"))
            .map(|body| NodeKey(body.to_bits()))
    }

    fn parent(&self, key: NodeKey) -> Option<NodeKey> {
        let (id, generated) = split_key(key.0);
        let id = id.filter(|&id| self.dom.is_alive(id))?;
        if let Some(generated) = generated {
            // Generated text belongs to its pseudo-element, which belongs to the element.
            let parent = match generated {
                Generated::BeforeText => generated_key(id, Generated::Before),
                Generated::AfterText => generated_key(id, Generated::After),
                Generated::MarkerText => generated_key(id, Generated::Marker),
                _ => id.to_bits(),
            };
            return Some(NodeKey(parent));
        }
        if self.dom.in_top_layer(id) {
            return self.root();
        }
        let parent = self.dom.flat_tree_parent(id)?;
        self.dom
            .node(parent)
            .is_element()
            .then_some(NodeKey(parent.to_bits()))
    }

    fn previous_sibling(&self, key: NodeKey) -> Option<Option<NodeKey>> {
        let (id, generated) = split_key(key.0);
        let id = id.filter(|&id| self.dom.is_alive(id))?;
        if generated.is_some() || self.dom.flat_tree_used() || !self.dom.top_layer().is_empty() {
            return None;
        }
        let parent = self.dom.parent(id)?;
        if closed_details(self.dom, parent) || self.dom.is_html_element(parent, "select") {
            return None;
        }
        // The children `box_children` lists (elements and text), then the generated
        // `::before` and marker boxes, which come first.
        let mut at = self.dom.node(id).prev_sibling;
        while let Some(before) = at {
            if matches!(
                self.dom.node(before).data,
                ArenaData::Element(_) | ArenaData::Text(_) | ArenaData::CData(_)
            ) {
                return Some(Some(NodeKey(before.to_bits())));
            }
            at = self.dom.node(before).prev_sibling;
        }
        Some(None)
    }

    fn node(&self, key: NodeKey) -> NodeData<'_> {
        let (id, generated) = split_key(key.0);
        let Some(id) = id.filter(|&id| self.dom.is_alive(id)) else {
            return NodeData::Text("");
        };
        if let Some(generated) = generated {
            if generated.is_text() {
                return NodeData::Text(
                    self.styles.generated.get(&key.0).map_or("", String::as_str),
                );
            }
            let entry = self.styles.get(id);
            let (style, pseudo) = match generated {
                Generated::Before => (entry.and_then(|e| e.before.as_ref()), PseudoKind::Before),
                Generated::After => (entry.and_then(|e| e.after.as_ref()), PseudoKind::After),
                Generated::Backdrop => (
                    entry.and_then(|e| e.backdrop.as_deref()),
                    PseudoKind::Backdrop,
                ),
                _ => (entry.and_then(|e| e.marker.as_ref()), PseudoKind::Marker),
            };
            let mut data = ElementData::new(style.unwrap_or(self.hidden));
            data.pseudo = Some(pseudo);
            return NodeData::Element(data);
        }
        match &self.dom.node(id).data {
            ArenaData::Text(text) | ArenaData::CData(text) => NodeData::Text(text),
            ArenaData::Element(_) => {
                let Some(entry) = self.styles.get(id) else {
                    return NodeData::Element(ElementData::new(self.hidden));
                };
                let style = if self.geometry {
                    &*entry.source
                } else {
                    &entry.layout
                };
                let mut data = ElementData::new(style);
                if let Some(content) = self.replaced.get(&id.to_bits()) {
                    data.kind = ElementKind::Replaced(*content);
                } else if self.dom.is_html_element(id, "br") {
                    data.kind = ElementKind::LineBreak;
                }
                data.spans = spans(self.dom, id);
                NodeData::Element(data)
            }
            _ => NodeData::Text(""),
        }
    }

    fn children(&self, key: NodeKey, out: &mut Vec<NodeKey>) {
        let (id, generated) = split_key(key.0);
        let Some(id) = id.filter(|&id| self.dom.is_alive(id)) else {
            return;
        };
        if let Some(generated) = generated {
            if !generated.is_text() && generated != Generated::Backdrop {
                let text = generated_key(id, generated.text());
                if self
                    .styles
                    .generated
                    .get(&text)
                    .is_some_and(|t| !t.is_empty())
                {
                    out.push(NodeKey(text));
                }
            }
            return;
        }
        if !self.dom.node(id).is_element() || self.replaced.contains_key(&id.to_bits()) {
            return;
        }
        let Some(entry) = self.styles.get(id) else {
            return;
        };
        if entry.layout.is_display_none() {
            return;
        }
        let has_text = |kind: Generated| {
            self.styles
                .generated
                .get(&generated_key(id, kind))
                .is_some_and(|text| !text.is_empty())
        };
        if entry.marker.as_ref().is_some_and(|m| !m.is_display_none())
            && has_text(Generated::MarkerText)
        {
            out.push(NodeKey(generated_key(id, Generated::Marker)));
        }
        if entry.before.as_ref().is_some_and(|s| !s.is_display_none())
            && self
                .styles
                .generated
                .contains_key(&generated_key(id, Generated::BeforeText))
        {
            out.push(NodeKey(generated_key(id, Generated::Before)));
        }
        let mut children = Vec::new();
        box_children(self.dom, id, &mut children);
        if !self.dom.top_layer().is_empty() {
            children.retain(|&child| !self.dom.in_top_layer(child));
        }
        out.extend(children.into_iter().map(|child| NodeKey(child.to_bits())));
        if entry.after.as_ref().is_some_and(|s| !s.is_display_none())
            && self
                .styles
                .generated
                .contains_key(&generated_key(id, Generated::AfterText))
        {
            out.push(NodeKey(generated_key(id, Generated::After)));
        }
        if self.dom.top_layer().is_empty() || self.root() != Some(key) {
            return;
        }
        // The top layer: over everything, wherever its elements are in the document. They are
        // laid out in the viewport, and nothing around them clips or moves them.
        for entry in self.dom.top_layer() {
            let element = entry.element;
            let Some(style) = self.styles.get(element) else {
                continue;
            };
            if style.layout.is_display_none() {
                continue;
            }
            if style
                .backdrop
                .as_ref()
                .is_some_and(|b| !b.is_display_none())
            {
                out.push(NodeKey(generated_key(element, Generated::Backdrop)));
            }
            out.push(NodeKey(element.to_bits()));
        }
    }
}
