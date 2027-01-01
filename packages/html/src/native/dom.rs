//! The `Dom` seam over `bmux_dom::Dom`.
//!
//! The facade's `NodeId(u64)` is `bmux_dom::NodeId::to_bits()`, so ids are never reused within
//! a document (generations make a freed slot's next id differ).

use crate::models::{ErrorKind, HtmlError, NodeId, NodeInit, QualifiedAttribute};
use crate::seams::{Boundary, Dom, HTML_NAMESPACE, NodeKind};
use bmux_dom::{
    BoundaryPoint, Dom as Arena, DomError, IteratorId, NodeData, NodeId as Id, RangeId,
};

/// The native engine's document behind the `bmux_html::Dom` seam.
#[derive(Debug, Default)]
pub struct NativeDom {
    /// The arena; its main document is the page.
    pub dom: Arena,
    /// Adopted stylesheet text of shadow roots (`adoptedStyleSheets`), by shadow root id
    /// bits.
    pub adopted: std::collections::BTreeMap<u64, Vec<String>>,
    /// Bumped whenever `adopted` changes.
    pub adopted_generation: u64,
    /// The bytes of the text in `adopted`.
    adopted_bytes: usize,
}

impl NativeDom {
    /// The arena node a facade id names, if it is alive.
    pub fn id(&self, node: NodeId) -> Option<Id> {
        Id::from_bits(node.0).filter(|&id| self.dom.is_alive(id))
    }

    fn require(&self, node: NodeId) -> Result<Id, HtmlError> {
        self.id(node)
            .ok_or_else(|| HtmlError::new(ErrorKind::NotFound, format!("no node {node}")))
    }
}

impl NativeDom {
    /// The arena node a facade id names, if it can hold parsed markup.
    fn markup_parent(&self, node: NodeId) -> Result<Id, HtmlError> {
        let id = self.require(node)?;
        if !self.dom.node(id).is_element() && !self.dom.node(id).is_shadow_root() {
            return Err(error(DomError::InvalidNodeType));
        }
        Ok(id)
    }
}

pub const fn ext(id: Id) -> NodeId {
    NodeId(id.to_bits())
}

fn error(err: DomError) -> HtmlError {
    HtmlError::new(ErrorKind::NotFound, err.to_string())
}

impl Dom for NativeDom {
    fn document(&self) -> NodeId {
        ext(self.dom.document())
    }

    fn parent(&self, node: NodeId) -> Option<NodeId> {
        self.id(node).and_then(|id| self.dom.parent(id)).map(ext)
    }

    fn children(&self, node: NodeId) -> Vec<NodeId> {
        self.id(node)
            .map_or_default(|id| self.dom.children(id).map(ext).collect())
    }

    fn hyphenated(&self, root: NodeId) -> Vec<NodeId> {
        let found = self
            .id(root)
            .map_or_default(|id| self.dom.hyphenated_elements(id));
        found.into_iter().map(ext).collect()
    }

    fn first_child(&self, node: NodeId) -> Option<NodeId> {
        self.dom.first_child(self.id(node)?).map(ext)
    }

    fn last_child(&self, node: NodeId) -> Option<NodeId> {
        self.dom.last_child(self.id(node)?).map(ext)
    }

    fn next_sibling(&self, node: NodeId) -> Option<NodeId> {
        self.dom.next_sibling(self.id(node)?).map(ext)
    }

    fn previous_sibling(&self, node: NodeId) -> Option<NodeId> {
        self.dom.previous_sibling(self.id(node)?).map(ext)
    }

    fn node_iterator(&mut self, root: NodeId) -> u64 {
        // (The filter and what is shown are the scripts'.)
        self.id(root)
            .map_or(0, |root| self.dom.create_node_iterator(root, u32::MAX).0)
    }

    fn node_iterator_at(&self, iterator: u64) -> Option<(NodeId, bool)> {
        self.dom
            .node_iterator_reference(IteratorId(iterator))
            .map(|(node, before)| (ext(node), before))
    }

    fn move_node_iterator(&mut self, iterator: u64, node: NodeId, before: bool) {
        if let Some(node) = self.id(node) {
            self.dom
                .move_node_iterator(IteratorId(iterator), node, before);
        }
    }

    fn drop_node_iterator(&mut self, iterator: u64) {
        self.dom.release_node_iterator(IteratorId(iterator));
    }

    fn create_range(&mut self, node: NodeId) -> u64 {
        let node = self.id(node).unwrap_or_else(|| self.dom.document());
        self.dom.create_range(node).0
    }

    fn range(&self, range: u64) -> Option<(Boundary, Boundary)> {
        let start = self.dom.range_start(RangeId(range)).ok()?;
        let end = self.dom.range_end(RangeId(range)).ok()?;
        Some(((ext(start.node), start.offset), (ext(end.node), end.offset)))
    }

    fn set_range(&mut self, range: u64, start: Boundary, end: Boundary) {
        if let (Some(from), Some(to)) = (self.id(start.0), self.id(end.0)) {
            self.dom.place_range(
                RangeId(range),
                BoundaryPoint::new(from, start.1),
                BoundaryPoint::new(to, end.1),
            );
        }
    }

    fn drop_range(&mut self, range: u64) {
        self.dom.release_range(RangeId(range));
    }

    fn replace_data(&mut self, node: NodeId, offset: usize, count: usize, data: &str) {
        if let Some(id) = self.id(node) {
            let _ = self.dom.replace_data(id, offset, count, data);
        }
    }

    fn split_text(&mut self, node: NodeId, offset: usize) -> Option<NodeId> {
        let id = self.id(node)?;
        self.dom.split_text(id, offset).ok().map(ext)
    }

    fn normalize(&mut self, node: NodeId) {
        if let Some(id) = self.id(node) {
            self.dom.normalize(id);
        }
    }

    fn template_contents(&self, node: NodeId) -> Option<NodeId> {
        let id = self.id(node)?;
        match &self.dom.node(id).data {
            NodeData::Element(data) => data.template_contents.map(ext),
            NodeData::Document(_) => self.dom.template_owner(id).map(ext),
            _ => None,
        }
    }

    fn node_document(&self, node: NodeId) -> Option<NodeId> {
        self.id(node).map(|id| ext(self.dom.node_document(id)))
    }

    fn is_in_document(&self, node: NodeId) -> bool {
        self.id(node).is_some_and(|id| self.dom.is_in_document(id))
    }

    fn create_document(&mut self, html: bool) -> NodeId {
        ext(self.dom.create_document(html))
    }

    fn parse_document(&mut self, html: &str, shadow_roots: bool) -> NodeId {
        ext(self.dom.parse_html_text(html, shadow_roots))
    }

    fn adopt(&mut self, node: NodeId, document: NodeId) {
        if let (Some(node), Some(document)) = (self.id(node), self.id(document)) {
            let _ = self.dom.adopt_node(document, node);
        }
    }

    fn create_node(&mut self, document: NodeId, init: NodeInit<'_>) -> Option<NodeId> {
        let document = self.id(document)?;
        let node = match init {
            NodeInit::Doctype {
                name,
                public_id,
                system_id,
            } => self
                .dom
                .create_document_type(document, name, public_id, system_id),
            NodeInit::ProcessingInstruction { target, data } => self
                .dom
                .create_processing_instruction(document, target, data),
            NodeInit::CData(data) => self.dom.create_cdata_section(document, data),
        };
        node.ok().map(ext)
    }

    fn names(&self, node: NodeId) -> Vec<String> {
        let Some(id) = self.id(node) else {
            return Vec::new();
        };
        match &self.dom.node(id).data {
            NodeData::Element(_) => [self.dom.prefix(id), self.dom.local_name(id)]
                .map(|name| name.unwrap_or_default().to_string())
                .to_vec(),
            NodeData::Doctype(data) => vec![
                data.name.clone(),
                data.public_id.clone(),
                data.system_id.clone(),
            ],
            NodeData::ProcessingInstruction { target, .. } => vec![target.clone()],
            NodeData::ShadowRoot(data) => vec![
                match data.mode {
                    bmux_dom::ShadowRootMode::Open => "open",
                    bmux_dom::ShadowRootMode::Closed => "closed",
                }
                .to_string(),
            ],
            NodeData::Document(data)
                if data.quirks_mode == bmux_html_parser::QuirksMode::Quirks =>
            {
                vec!["BackCompat".to_string()]
            }
            NodeData::Document(_) => vec!["CSS1Compat".to_string()],
            _ => Vec::new(),
        }
    }

    fn attributes(&self, node: NodeId) -> Vec<QualifiedAttribute> {
        self.id(node).map_or_default(|id| {
            let attributes = self.dom.attributes(id).iter();
            attributes
                .map(|attribute| QualifiedAttribute {
                    name: self.dom.attr_qualified_name(attribute),
                    namespace: self
                        .dom
                        .attr_namespace(attribute)
                        .unwrap_or_default()
                        .to_string(),
                    value: attribute.value.clone(),
                })
                .collect()
        })
    }

    fn set_attribute_ns(
        &mut self,
        node: NodeId,
        namespace: &str,
        name: &str,
        value: &str,
    ) -> Result<(), HtmlError> {
        let id = self.require(node)?;
        let namespace = Some(namespace).filter(|namespace| !namespace.is_empty());
        self.dom
            .set_attribute_ns(id, namespace, name, value)
            .map_err(|error| HtmlError::new(ErrorKind::NotFound, error.name()))
    }

    fn template_host(&self, node: NodeId) -> Option<NodeId> {
        let id = self.id(node)?;
        match &self.dom.node(id).data {
            NodeData::Fragment { host } => host.map(ext),
            NodeData::Document(_) => self.dom.template_owner_of(id).map(ext),
            _ => None,
        }
    }

    fn kind(&self, node: NodeId) -> Option<NodeKind> {
        let id = self.id(node)?;
        Some(match self.dom.node(id).data {
            NodeData::Document(_) => NodeKind::Document,
            NodeData::Element(_) => NodeKind::Element,
            NodeData::Text(_) => NodeKind::Text,
            NodeData::CData(_) => NodeKind::CData,
            NodeData::Comment(_) => NodeKind::Comment,
            NodeData::Doctype(_) => NodeKind::Doctype,
            NodeData::ProcessingInstruction { .. } => NodeKind::ProcessingInstruction,
            NodeData::Fragment { .. } | NodeData::ShadowRoot(_) => NodeKind::Fragment,
        })
    }

    fn tag_name(&self, node: NodeId) -> Option<String> {
        self.id(node)
            .and_then(|id| self.dom.local_name(id))
            .map(ToString::to_string)
    }

    fn attribute(&self, node: NodeId, name: &str) -> Option<String> {
        self.id(node)
            .and_then(|id| self.dom.get_attribute(id, name))
    }

    fn attribute_names(&self, node: NodeId) -> Vec<String> {
        self.id(node)
            .map_or_default(|id| self.dom.attribute_names(id))
    }

    fn text_content(&self, node: NodeId) -> String {
        self.id(node).map_or_else(String::new, |id| {
            self.dom
                .text_content(id)
                .unwrap_or_else(|| self.dom.descendant_text_content(id))
        })
    }

    fn element_by_id(&self, id: &str) -> Option<NodeId> {
        self.dom.get_element_by_id(self.dom.document(), id).map(ext)
    }

    fn named_elements(&self, name: &str) -> Vec<NodeId> {
        self.dom.named_elements(name).into_iter().map(ext).collect()
    }

    fn query_selector_all(&self, selector: &str) -> Result<Vec<NodeId>, HtmlError> {
        self.query_selector_all_in(self.document(), selector)
    }

    fn query_selector_all_in(
        &self,
        root: NodeId,
        selector: &str,
    ) -> Result<Vec<NodeId>, HtmlError> {
        let root = self.require(root)?;
        let found = self
            .dom
            .query_selector_all(root, selector)
            .map_err(|_| HtmlError::new(ErrorKind::NotFound, format!("bad selector {selector}")))?;
        Ok(found.into_iter().map(ext).collect())
    }

    fn query_selector_in(&self, root: NodeId, selector: &str) -> Result<Option<NodeId>, HtmlError> {
        let root = self.require(root)?;
        let found = self
            .dom
            .query_selector(root, selector)
            .map_err(|_| HtmlError::new(ErrorKind::NotFound, format!("bad selector {selector}")))?;
        Ok(found.map(ext))
    }

    fn matches(&self, node: NodeId, selector: &str) -> Result<bool, HtmlError> {
        let id = self.require(node)?;
        self.dom
            .matches(id, selector)
            .map_err(|_| HtmlError::new(ErrorKind::NotFound, format!("bad selector {selector}")))
    }

    fn create_element(&mut self, tag: &str) -> NodeId {
        let document = self.dom.document();
        let id = self
            .dom
            .create_element(document, tag)
            .or_else(|_| self.dom.create_element(document, "span"))
            .unwrap_or(document);
        ext(id)
    }

    fn create_element_ns(&mut self, namespace: &str, tag: &str) -> NodeId {
        let document = self.dom.document();
        self.dom
            .create_element_ns(document, Some(namespace), tag)
            .map_or_else(|_| self.create_element(tag), ext)
    }

    fn create_text(&mut self, text: &str) -> NodeId {
        let document = self.dom.document();
        ext(self.dom.create_text(document, text))
    }

    fn create_comment(&mut self, text: &str) -> NodeId {
        let document = self.dom.document();
        ext(self.dom.create_comment(document, text))
    }

    fn insert_before(
        &mut self,
        parent: NodeId,
        child: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), HtmlError> {
        let parent = self.require(parent)?;
        let child = self.require(child)?;
        let before = before.map(|b| self.require(b)).transpose()?;
        self.dom
            .insert_before(parent, child, before)
            .map(|_| ())
            .map_err(error)
    }

    fn remove(&mut self, node: NodeId) -> Result<(), HtmlError> {
        let id = self.require(node)?;
        self.dom.remove(id);
        Ok(())
    }

    fn set_attribute(&mut self, node: NodeId, name: &str, value: &str) -> Result<(), HtmlError> {
        let id = self.require(node)?;
        self.dom.set_attribute(id, name, value).map_err(error)
    }

    fn remove_attribute(&mut self, node: NodeId, name: &str) -> Result<(), HtmlError> {
        let id = self.require(node)?;
        if !self.dom.node(id).is_element() {
            return Err(error(DomError::InvalidNodeType));
        }
        self.dom.remove_attribute(id, name);
        Ok(())
    }

    fn set_text_content(&mut self, node: NodeId, text: &str) -> Result<(), HtmlError> {
        let id = self.require(node)?;
        self.dom.set_text_content(id, text);
        Ok(())
    }

    fn release(&mut self, node: NodeId) {
        if let Some(id) = self.id(node)
            && self.dom.parent(id).is_none()
            && !self.dom.is_connected(id)
            // (The contents of a template go with it.)
            && self.template_host(node).is_none()
        {
            let _ = self.dom.free(id);
        }
    }

    fn namespace(&self, node: NodeId) -> Option<String> {
        let id = self.id(node)?;
        self.dom.node(id).is_element().then(|| {
            self.dom
                .namespace_uri(id)
                .unwrap_or_else(|| {
                    if self.dom.is_html_namespace(id) {
                        HTML_NAMESPACE
                    } else {
                        ""
                    }
                })
                .to_string()
        })
    }

    fn assign_slot(&mut self, slot: NodeId, nodes: &[NodeId]) {
        let nodes: Vec<_> = nodes.iter().filter_map(|&node| self.id(node)).collect();
        if let Some(slot) = self.id(slot) {
            self.dom.slot_assign(slot, &nodes);
        }
    }

    fn attach_shadow(
        &mut self,
        host: NodeId,
        open: bool,
        manual: bool,
    ) -> Result<NodeId, HtmlError> {
        let id = self.require(host)?;
        let init = bmux_dom::AttachShadowInit {
            mode: if open {
                bmux_dom::ShadowRootMode::Open
            } else {
                bmux_dom::ShadowRootMode::Closed
            },
            slot_assignment: if manual {
                bmux_dom::SlotAssignmentMode::Manual
            } else {
                bmux_dom::SlotAssignmentMode::Named
            },
            ..bmux_dom::AttachShadowInit::default()
        };
        self.dom
            .attach_shadow(id, init)
            .map(ext)
            .map_err(|error| HtmlError::new(ErrorKind::NotFound, error.name()))
    }

    fn shadow_root(&self, host: NodeId) -> Option<NodeId> {
        self.id(host)
            .and_then(|id| self.dom.shadow_root(id))
            .map(ext)
    }

    fn assigned_nodes(&self, slot: NodeId, flatten: bool) -> Vec<NodeId> {
        self.id(slot)
            .map(|id| self.dom.assigned_nodes(id, flatten))
            .unwrap_or_default()
            .into_iter()
            .map(ext)
            .collect()
    }

    fn assigned_slot(&self, node: NodeId) -> Option<NodeId> {
        self.id(node)
            .and_then(|id| self.dom.find_a_slot(id, true))
            .map(ext)
    }

    fn take_slot_changes(&mut self) -> Vec<NodeId> {
        self.dom.take_slot_changes().into_iter().map(ext).collect()
    }

    fn set_adopted_style_sheets(&mut self, root: NodeId, sheets: Vec<String>) {
        if self.adopted.get(&root.0) != Some(&sheets) {
            if sheets.is_empty() {
                self.adopted.remove(&root.0);
            } else {
                self.adopted.insert(root.0, sheets);
            }
            self.adopted_generation += 1;
            self.adopted_bytes = self.adopted.values().flatten().map(String::len).sum();
        }
    }

    fn memory_bytes(&self) -> u64 {
        (self.dom.memory_bytes() + self.adopted_bytes) as u64
    }

    fn set_memory_limit(&mut self, bytes: u64) {
        let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
        self.dom
            .set_memory_limit(bytes.saturating_sub(self.adopted_bytes));
    }

    fn memory_full(&self) -> bool {
        self.dom.memory_full()
    }

    fn set_inner_html(&mut self, node: NodeId, html: &str) -> Result<(), HtmlError> {
        let id = self.markup_parent(node)?;
        self.dom.set_inner_html(id, html).map_err(error)
    }

    fn set_html_unsafe(&mut self, node: NodeId, html: &str) -> Result<(), HtmlError> {
        let id = self.markup_parent(node)?;
        self.dom.set_html_unsafe(id, html).map_err(error)
    }

    fn take_inserted_frames(&mut self) -> Vec<NodeId> {
        let frames = self.dom.take_inserted_frames();
        frames.into_iter().map(ext).collect()
    }

    fn is_connected(&self, node: NodeId) -> bool {
        self.id(node).is_some_and(|id| self.dom.is_connected(id))
    }
}
