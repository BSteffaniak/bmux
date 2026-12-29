//! Inert documents next to the page's, and the nodes and names only they have.

use crate::models::{ErrorKind, HtmlError, NodeId, NodeInit, QualifiedAttribute};
use crate::seams::NodeKind;

use super::{SimNode, SimulatorPage};

/// The names of a node, as [`crate::seams::Dom::names`] gives them.
pub(super) fn names(node: &SimNode) -> Vec<String> {
    match node.kind {
        NodeKind::Element => vec![node.prefix.clone(), node.tag.clone()],
        // (The identifiers are kept as attributes.)
        NodeKind::Doctype => std::iter::once(node.tag.clone())
            .chain(node.attrs.iter().map(|(_, value)| value.clone()))
            .collect(),
        NodeKind::ProcessingInstruction => vec![node.tag.clone()],
        // (Its tag says whether it lacks a document type.)
        NodeKind::Document => vec![
            if node.tag.is_empty() {
                "CSS1Compat"
            } else {
                "BackCompat"
            }
            .to_string(),
        ],
        _ => Vec::new(),
    }
}

/// The attributes of a node with their namespaces.
pub(super) fn attributes(node: &SimNode) -> Vec<QualifiedAttribute> {
    if node.kind != NodeKind::Element {
        return Vec::new();
    }
    node.attrs
        .iter()
        .map(|(name, value)| QualifiedAttribute {
            name: name.clone(),
            namespace: node.attr_namespaces.get(name).cloned().unwrap_or_default(),
            value: value.clone(),
        })
        .collect()
}

fn is_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(|at: char| at.is_whitespace() || "<>/=&\"'".contains(at))
}

impl SimulatorPage {
    /// A new empty document.
    pub(super) fn new_document(&mut self) -> u64 {
        let id = self.alloc(NodeKind::Document);
        if let Some(node) = self.nodes.get_mut(&id) {
            node.document = id;
        }
        id
    }

    /// The topmost node of the tree that `id` is in.
    pub(super) fn root(&self, mut id: u64) -> u64 {
        while let Some(parent) = self.nodes.get(&id).and_then(|node| node.parent) {
            id = parent;
        }
        id
    }

    /// The document that the contents of the templates of `document` belong to.
    pub(super) fn contents_document(&mut self, document: u64) -> u64 {
        let Some(node) = self.nodes.get(&document) else {
            return document;
        };
        if node.host.is_some() {
            return document;
        }
        if let Some(inert) = node.contents {
            return inert;
        }
        let inert = self.new_document();
        if let Some(node) = self.nodes.get_mut(&inert) {
            node.host = Some(document);
        }
        if let Some(node) = self.nodes.get_mut(&document) {
            node.contents = Some(inert);
        }
        inert
    }

    /// Have a tree belong to `document`.
    pub(super) fn adopt_into(&mut self, root: u64, document: u64) {
        let mut work = vec![(root, document)];
        while let Some((id, document)) = work.pop() {
            let Some(node) = self.nodes.get_mut(&id) else {
                continue;
            };
            if node.document == document || node.kind == NodeKind::Document {
                continue;
            }
            node.document = document;
            work.extend(node.children.iter().map(|&child| (child, document)));
            if let Some(contents) = node.contents {
                let inert = self.contents_document(document);
                work.push((contents, inert));
            }
        }
    }

    /// Whether `id` is a document that nodes elsewhere belong to.
    pub(super) fn has_strays(&self, id: u64) -> bool {
        let Some(node) = self.nodes.get(&id) else {
            return false;
        };
        node.kind == NodeKind::Document
            && self.nodes.iter().any(|(&other, entry)| {
                let is_own = entry.document == id || Some(entry.document) == node.contents;
                is_own && entry.kind != NodeKind::Document && {
                    // (From the contents of a template on to the template.)
                    let mut root = self.root(other);
                    while let Some(host) = self.nodes.get(&root).and_then(|node| node.host) {
                        root = self.root(host);
                    }
                    root != id
                }
            })
    }

    /// A new node of a kind that the parser does not make.
    pub(super) fn new_node(&mut self, document: u64, init: NodeInit<'_>) -> Option<u64> {
        let (kind, name, text) = match init {
            NodeInit::Doctype { name, .. } => (NodeKind::Doctype, name, ""),
            NodeInit::ProcessingInstruction { target, data } => {
                if !is_name(target) || data.contains("?>") {
                    return None;
                }
                (NodeKind::ProcessingInstruction, target, data)
            }
            NodeInit::CData(data) => {
                if data.contains("]]>") {
                    return None;
                }
                (NodeKind::CData, "", data)
            }
        };
        let id = self.alloc(kind);
        if let Some(node) = self.nodes.get_mut(&id) {
            node.document = document;
            node.tag = name.to_string();
            node.text = text.to_string();
            if let NodeInit::Doctype {
                public_id,
                system_id,
                ..
            } = init
            {
                node.attrs = vec![
                    ("public".to_string(), public_id.to_string()),
                    ("system".to_string(), system_id.to_string()),
                ];
            }
        }
        Some(id)
    }

    /// The name that the attribute of an element with `namespace` and the local part of `name`
    /// has or gets; its namespace is noted.
    pub(super) fn name_in(
        &mut self,
        id: NodeId,
        namespace: &str,
        name: &str,
    ) -> Result<String, HtmlError> {
        let element = self.element(id)?;
        let (prefix, local) = name.split_once(':').unwrap_or(("", name));
        let is_declaration = name == "xmlns" || prefix == "xmlns";
        let error = if !is_name(local) || (name.contains(':') && !is_name(prefix)) {
            Some("InvalidCharacterError")
        } else if (!prefix.is_empty() && namespace.is_empty())
            || (prefix == "xml" && namespace != "http://www.w3.org/XML/1998/namespace")
            || is_declaration != (namespace == "http://www.w3.org/2000/xmlns/")
        {
            Some("NamespaceError")
        } else {
            None
        };
        if let Some(error) = error {
            return Err(HtmlError::new(ErrorKind::NotFound, error));
        }
        let found = element.attrs.iter().find(|(key, _)| {
            let its = element.attr_namespaces.get(key).map_or("", String::as_str);
            its == namespace && key.rsplit(':').next() == Some(local)
        });
        let name = found.map_or_else(|| name.to_string(), |(key, _)| key.clone());
        if !namespace.is_empty()
            && let Some(node) = self.nodes.get_mut(&id.0)
        {
            node.attr_namespaces
                .insert(name.clone(), namespace.to_string());
        }
        Ok(name)
    }
}
