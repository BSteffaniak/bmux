//! A small owned arena DOM that implements [`TreeSink`], for tests, tools and
//! serialization.

use std::fmt::Write as _;
use std::num::NonZeroU32;

use crate::serialize::{SerializeNode, SerializeTree};
use crate::sink::{ElementFlags, TreeSink};
use crate::types::{Attribute, Namespace, ParseError, QualName, QuirksMode};

/// A node index in a [`Dom`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(NonZeroU32);

impl NodeId {
    /// The node's index in the arena (the document is 0).
    #[must_use]
    pub const fn index(self) -> usize {
        (self.0.get() - 1) as usize
    }

    fn from_index(index: usize) -> Self {
        let raw = u32::try_from(index + 1).expect("fewer than 2^32 nodes");
        Self(NonZeroU32::new(raw).expect("index + 1 is nonzero"))
    }
}

/// What a node is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeData {
    /// The document.
    Document,
    /// A document fragment (template contents).
    Fragment,
    /// A DOCTYPE.
    Doctype {
        /// The name.
        name: String,
        /// The public identifier.
        public_id: String,
        /// The system identifier.
        system_id: String,
    },
    /// An element.
    Element {
        /// The name.
        name: QualName,
        /// Attributes in source order.
        attrs: Vec<Attribute>,
        /// A template's contents fragment.
        template_contents: Option<NodeId>,
    },
    /// Text.
    Text(String),
    /// A comment.
    Comment(String),
    /// A processing instruction.
    ProcessingInstruction {
        /// The target.
        target: String,
        /// The data.
        data: String,
    },
}

/// A node: its data and tree links.
#[derive(Debug, Clone)]
pub struct Node {
    /// The node's data.
    pub data: NodeData,
    /// The parent.
    pub parent: Option<NodeId>,
    /// The first child.
    pub first_child: Option<NodeId>,
    /// The last child.
    pub last_child: Option<NodeId>,
    /// The previous sibling.
    pub prev_sibling: Option<NodeId>,
    /// The next sibling.
    pub next_sibling: Option<NodeId>,
}

/// An arena document. Nodes are never freed; detached nodes simply have no parent.
#[derive(Debug, Clone)]
pub struct Dom {
    nodes: Vec<Node>,
    /// The document mode.
    pub quirks_mode: QuirksMode,
    /// Parse errors, when collected ([`Dom::collect_errors`]).
    pub errors: Vec<ParseError>,
    collect_errors: bool,
}

impl Default for Dom {
    fn default() -> Self {
        Self::new()
    }
}

impl Dom {
    /// An empty document.
    #[must_use]
    pub fn new() -> Self {
        Self {
            nodes: vec![Node {
                data: NodeData::Document,
                parent: None,
                first_child: None,
                last_child: None,
                prev_sibling: None,
                next_sibling: None,
            }],
            quirks_mode: QuirksMode::NoQuirks,
            errors: Vec::new(),
            collect_errors: false,
        }
    }

    /// Keep the parse errors the parser reports in [`Dom::errors`].
    #[must_use]
    pub const fn collect_errors(mut self, collect: bool) -> Self {
        self.collect_errors = collect;
        self
    }

    /// The document node.
    #[must_use]
    pub fn root(&self) -> NodeId {
        NodeId::from_index(0)
    }

    /// A node.
    #[must_use]
    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id.index()]
    }

    /// The number of nodes ever created.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether the arena holds only the document node.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.nodes.len() == 1
    }

    /// A node's children in order.
    pub fn children(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let mut next = self.node(id).first_child;
        std::iter::from_fn(move || {
            let current = next?;
            next = self.node(current).next_sibling;
            Some(current)
        })
    }

    fn push(&mut self, data: NodeData) -> NodeId {
        let id = NodeId::from_index(self.nodes.len());
        self.nodes.push(Node {
            data,
            parent: None,
            first_child: None,
            last_child: None,
            prev_sibling: None,
            next_sibling: None,
        });
        id
    }

    fn detach(&mut self, id: NodeId) {
        let node = &self.nodes[id.index()];
        let (parent, prev, next) = (node.parent, node.prev_sibling, node.next_sibling);
        let Some(parent) = parent else {
            return;
        };
        match prev {
            Some(prev) => self.nodes[prev.index()].next_sibling = next,
            None => self.nodes[parent.index()].first_child = next,
        }
        match next {
            Some(next) => self.nodes[next.index()].prev_sibling = prev,
            None => self.nodes[parent.index()].last_child = prev,
        }
        let node = &mut self.nodes[id.index()];
        node.parent = None;
        node.prev_sibling = None;
        node.next_sibling = None;
    }

    fn attach(&mut self, parent: NodeId, before: Option<NodeId>, child: NodeId) {
        self.detach(child);
        let prev = before.map_or_else(
            || self.nodes[parent.index()].last_child,
            |before| self.nodes[before.index()].prev_sibling,
        );
        {
            let node = &mut self.nodes[child.index()];
            node.parent = Some(parent);
            node.prev_sibling = prev;
            node.next_sibling = before;
        }
        match prev {
            Some(prev) => self.nodes[prev.index()].next_sibling = Some(child),
            None => self.nodes[parent.index()].first_child = Some(child),
        }
        match before {
            Some(before) => self.nodes[before.index()].prev_sibling = Some(child),
            None => self.nodes[parent.index()].last_child = Some(child),
        }
    }

    /// The html5lib tree-construction test dump of `node`'s children.
    #[must_use]
    pub fn test_dump(&self, node: NodeId) -> String {
        let mut out = String::new();
        for child in self.children(node) {
            self.dump_node(child, 1, &mut out);
        }
        out
    }

    fn dump_node(&self, id: NodeId, depth: usize, out: &mut String) {
        let indent = "  ".repeat(depth - 1);
        out.push_str("| ");
        out.push_str(&indent);
        match &self.node(id).data {
            NodeData::Document | NodeData::Fragment => out.push_str("#fragment"),
            NodeData::Doctype {
                name,
                public_id,
                system_id,
            } => {
                if public_id.is_empty() && system_id.is_empty() {
                    let _ = write!(out, "<!DOCTYPE {name}>");
                } else {
                    let _ = write!(out, "<!DOCTYPE {name} \"{public_id}\" \"{system_id}\">");
                }
            }
            NodeData::Element {
                name,
                attrs,
                template_contents,
            } => {
                let prefix = match name.ns {
                    Namespace::Svg => "svg ",
                    Namespace::MathMl => "math ",
                    _ => "",
                };
                let _ = write!(out, "<{prefix}{}>", name.local);
                let mut sorted: Vec<(String, &str)> = attrs
                    .iter()
                    .map(|attr| {
                        let prefix = match attr.name.ns {
                            Namespace::XLink => "xlink ",
                            Namespace::Xml => "xml ",
                            Namespace::Xmlns => "xmlns ",
                            _ => "",
                        };
                        (format!("{prefix}{}", attr.name.local), attr.value.as_str())
                    })
                    .collect();
                sorted.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
                for (attr_name, value) in sorted {
                    let _ = write!(out, "\n| {indent}  {attr_name}=\"{value}\"");
                }
                if let Some(contents) = template_contents {
                    let _ = write!(out, "\n| {indent}  content");
                    for child in self.children(*contents) {
                        out.push('\n');
                        self.dump_node(child, depth + 2, out);
                        out.pop();
                    }
                }
            }
            NodeData::Text(text) => {
                let _ = write!(out, "\"{text}\"");
            }
            NodeData::Comment(text) => {
                let _ = write!(out, "<!-- {text} -->");
            }
            NodeData::ProcessingInstruction { target, data } => {
                let _ = write!(out, "<?{target} {data}?>");
            }
        }
        out.push('\n');
        for child in self.children(id) {
            self.dump_node(child, depth + 1, out);
        }
    }
}

impl TreeSink for Dom {
    type Handle = NodeId;

    fn document(&self) -> NodeId {
        self.root()
    }

    fn create_element(
        &mut self,
        name: QualName,
        attrs: Vec<Attribute>,
        flags: ElementFlags,
    ) -> NodeId {
        let template_contents = flags.template.then(|| self.push(NodeData::Fragment));
        self.push(NodeData::Element {
            name,
            attrs,
            template_contents,
        })
    }

    fn create_comment(&mut self, text: &str) -> NodeId {
        self.push(NodeData::Comment(text.to_string()))
    }

    fn create_processing_instruction(&mut self, target: &str, data: &str) -> NodeId {
        self.push(NodeData::ProcessingInstruction {
            target: target.to_string(),
            data: data.to_string(),
        })
    }

    fn append_doctype(&mut self, name: &str, public_id: &str, system_id: &str) {
        let doctype = self.push(NodeData::Doctype {
            name: name.to_string(),
            public_id: public_id.to_string(),
            system_id: system_id.to_string(),
        });
        self.attach(self.root(), None, doctype);
    }

    fn insert(&mut self, parent: &NodeId, before: Option<&NodeId>, child: &NodeId) {
        self.attach(*parent, before.copied(), *child);
    }

    fn insert_text(&mut self, parent: &NodeId, before: Option<&NodeId>, text: &str) {
        let prev = before.map_or_else(
            || self.node(*parent).last_child,
            |before| self.node(*before).prev_sibling,
        );
        if let Some(prev) = prev
            && let NodeData::Text(existing) = &mut self.nodes[prev.index()].data
        {
            existing.push_str(text);
            return;
        }
        let node = self.push(NodeData::Text(text.to_string()));
        self.attach(*parent, before.copied(), node);
    }

    fn parent(&self, node: &NodeId) -> Option<NodeId> {
        self.node(*node).parent
    }

    fn same_node(&self, a: &NodeId, b: &NodeId) -> bool {
        a == b
    }

    fn template_contents(&self, template: &NodeId) -> NodeId {
        match &self.node(*template).data {
            NodeData::Element {
                template_contents: Some(contents),
                ..
            } => *contents,
            _ => *template,
        }
    }

    fn add_attributes_if_missing(&mut self, element: &NodeId, attrs: Vec<Attribute>) {
        if let NodeData::Element {
            attrs: existing, ..
        } = &mut self.nodes[element.index()].data
        {
            for attr in attrs {
                if !existing.iter().any(|e| e.name == attr.name) {
                    existing.push(attr);
                }
            }
        }
    }

    fn remove_from_parent(&mut self, node: &NodeId) {
        self.detach(*node);
    }

    fn reparent_children(&mut self, from: &NodeId, to: &NodeId) {
        while let Some(child) = self.node(*from).first_child {
            self.attach(*to, None, child);
        }
    }

    fn set_quirks_mode(&mut self, mode: QuirksMode) {
        self.quirks_mode = mode;
    }

    fn parse_error(&mut self, error: ParseError) {
        if self.collect_errors {
            self.errors.push(error);
        }
    }

    fn element_popped(&mut self, element: &NodeId) {
        if self.is_html(*element, "option") {
            self.option_children_parsed(*element);
        } else if self.is_html(*element, "select") && self.has_attr(*element, "multiple") {
            self.clone_options_into_selectedcontent(*element);
        }
    }
}

/// The `select` / `option` *HTML element children parsed steps* that keep `selectedcontent`
/// elements in sync (HTML §4.10.7, §4.10.10), so parsed trees match browsers'.
impl Dom {
    fn is_html(&self, id: NodeId, local: &str) -> bool {
        matches!(&self.node(id).data, NodeData::Element { name, .. } if name.is_html(local))
    }

    fn has_attr(&self, id: NodeId, attr: &str) -> bool {
        matches!(&self.node(id).data, NodeData::Element { attrs, .. }
            if attrs.iter().any(|a| a.name.ns == Namespace::None && a.name.local == attr))
    }

    /// *Get the nearest ancestor select*.
    fn nearest_select(&self, id: NodeId) -> Option<NodeId> {
        let mut optgroup = false;
        let mut current = self.node(id).parent;
        while let Some(ancestor) = current {
            if ["datalist", "hr", "option", "selectedcontent"]
                .iter()
                .any(|name| self.is_html(ancestor, name))
            {
                return None;
            }
            if self.is_html(ancestor, "optgroup") {
                if optgroup {
                    return None;
                }
                optgroup = true;
            }
            if self.is_html(ancestor, "select") {
                return Some(ancestor);
            }
            current = self.node(ancestor).parent;
        }
        None
    }

    fn descendants(&self, id: NodeId, out: &mut Vec<NodeId>) {
        for child in self.children(id) {
            out.push(child);
            self.descendants(child, out);
        }
    }

    fn select_options(&self, select: NodeId) -> Vec<NodeId> {
        let mut all = Vec::new();
        self.descendants(select, &mut all);
        all.into_iter()
            .filter(|&n| self.is_html(n, "option") && self.nearest_select(n) == Some(select))
            .collect()
    }

    fn selectedcontents(&self, select: NodeId) -> Vec<NodeId> {
        let mut all = Vec::new();
        self.descendants(select, &mut all);
        all.into_iter()
            .filter(|&n| self.is_html(n, "selectedcontent"))
            .collect()
    }

    fn option_children_parsed(&mut self, option: NodeId) {
        let Some(select) = self.nearest_select(option) else {
            return;
        };
        if self.has_attr(select, "multiple") {
            return;
        }
        // The selectedness setting algorithm: the last option with `selected`, else the
        // first option.
        let options = self.select_options(select);
        let selected = options
            .iter()
            .rev()
            .find(|&&o| self.has_attr(o, "selected"))
            .or_else(|| options.first())
            .copied();
        if selected != Some(option) {
            return;
        }
        for target in self.selectedcontents(select) {
            self.replace_children_with_clones(target, &[option]);
        }
    }

    fn clone_options_into_selectedcontent(&mut self, select: NodeId) {
        let options = self.select_options(select);
        for target in self.selectedcontents(select) {
            while let Some(child) = self.node(target).first_child {
                self.detach(child);
            }
            for &option in &options {
                let copy = self.clone_subtree(option);
                self.attach(target, None, copy);
            }
        }
    }

    /// Replace `target`'s children with clones of each source's children.
    fn replace_children_with_clones(&mut self, target: NodeId, sources: &[NodeId]) {
        while let Some(child) = self.node(target).first_child {
            self.detach(child);
        }
        for &source in sources {
            let mut next = self.node(source).first_child;
            while let Some(child) = next {
                next = self.node(child).next_sibling;
                let copy = self.clone_subtree(child);
                self.attach(target, None, copy);
            }
        }
    }

    fn clone_subtree(&mut self, id: NodeId) -> NodeId {
        let data = match &self.node(id).data {
            NodeData::Element { name, attrs, .. } => {
                let (name, attrs) = (name.clone(), attrs.clone());
                let template = name.is_html("template");
                return {
                    let copy = self.create_element(
                        name,
                        attrs,
                        ElementFlags {
                            template,
                            ..ElementFlags::default()
                        },
                    );
                    let mut next = self.node(id).first_child;
                    while let Some(child) = next {
                        next = self.node(child).next_sibling;
                        let child_copy = self.clone_subtree(child);
                        self.attach(copy, None, child_copy);
                    }
                    copy
                };
            }
            other => other.clone(),
        };
        self.push(data)
    }
}

impl SerializeTree for Dom {
    type Node = NodeId;

    fn node(&self, node: NodeId) -> SerializeNode<'_> {
        match &self.node(node).data {
            NodeData::Document | NodeData::Fragment => SerializeNode::Container,
            NodeData::Doctype { name, .. } => SerializeNode::Doctype(name),
            NodeData::Element { name, attrs, .. } => SerializeNode::Element { name, attrs },
            NodeData::Text(text) => SerializeNode::Text(text),
            NodeData::Comment(text) => SerializeNode::Comment(text),
            NodeData::ProcessingInstruction { target, data } => {
                SerializeNode::ProcessingInstruction { target, data }
            }
        }
    }

    fn children(&self, node: NodeId) -> Vec<NodeId> {
        let node = match &self.node(node).data {
            NodeData::Element {
                template_contents: Some(contents),
                ..
            } => *contents,
            _ => node,
        };
        Self::children(self, node).collect()
    }

    fn parent(&self, node: NodeId) -> Option<NodeId> {
        self.node(node).parent
    }
}
