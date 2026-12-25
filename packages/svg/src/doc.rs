//! The internal SVG document model shared by standalone parsing and inline SVG.
//!
//! Both inputs (an XML [`crate::xml::Document`] or a `bmux_dom` subtree) are lowered into a
//! [`Doc`]: an arena of SVG elements and text runs with namespaced attributes normalized to
//! plain names (`xlink:href` becomes `href`). [`Doc::finish`] then applies the CSS cascade
//! (presentation attributes, `<style>` sheets and `style` attributes) so every property is
//! stored as a specified value on its element, and expands `<use>` by cloning the
//! referenced subtree under it (with cycle protection), so inheritance walks the parent
//! chain exactly as rendering needs.

use std::collections::BTreeMap;

use crate::css;
use crate::{Error, Limits};

/// The SVG namespace.
pub const SVG_NS: &str = "http://www.w3.org/2000/svg";
/// The `XLink` namespace.
pub const XLINK_NS: &str = "http://www.w3.org/1999/xlink";

pub type NodeId = usize;

#[derive(Debug, Clone)]
pub enum Kind {
    Element {
        tag: String,
        attrs: BTreeMap<String, String>,
    },
    Text(String),
}

#[derive(Debug, Clone)]
pub struct DNode {
    pub parent: Option<NodeId>,
    pub children: Vec<NodeId>,
    /// Its index among its parent's `children`.
    pub position: usize,
    pub kind: Kind,
    /// For a node cloned under a `<use>`, the node it was cloned from.
    pub origin: Option<NodeId>,
}

/// The arena document.
#[derive(Debug, Clone, Default)]
pub struct Doc {
    pub nodes: Vec<DNode>,
    /// Element ids to (original, uncloned) nodes.
    pub ids: BTreeMap<String, NodeId>,
    max_nodes: usize,
}

/// Properties whose value inherits from the parent when not specified.
const INHERITED: &[&str] = &[
    "clip-rule",
    "color",
    "color-interpolation",
    "color-interpolation-filters",
    "color-rendering",
    "cursor",
    "direction",
    "dominant-baseline",
    "fill",
    "fill-opacity",
    "fill-rule",
    "font",
    "font-family",
    "font-feature-settings",
    "font-kerning",
    "font-size",
    "font-size-adjust",
    "font-stretch",
    "font-style",
    "font-variant",
    "font-variation-settings",
    "font-weight",
    "glyph-orientation-horizontal",
    "glyph-orientation-vertical",
    "image-rendering",
    "letter-spacing",
    "marker-start",
    "marker-mid",
    "marker-end",
    "paint-order",
    "pointer-events",
    "shape-rendering",
    "stroke",
    "stroke-dasharray",
    "stroke-dashoffset",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-opacity",
    "stroke-width",
    "text-anchor",
    "text-rendering",
    "visibility",
    "white-space",
    "word-spacing",
    "writing-mode",
    "xml:space",
    "xml:lang",
];

/// Whether `name` is an inherited property.
pub fn is_inherited(name: &str) -> bool {
    INHERITED.contains(&name)
}

/// Properties CSS may set (presentation attributes plus SVG 2 geometry properties).
const CSS_PROPERTIES: &[&str] = &[
    "alignment-baseline",
    "baseline-shift",
    "clip",
    "clip-path",
    "clip-rule",
    "color",
    "color-interpolation",
    "color-interpolation-filters",
    "color-rendering",
    "cursor",
    "direction",
    "display",
    "dominant-baseline",
    "fill",
    "fill-opacity",
    "fill-rule",
    "filter",
    "flood-color",
    "flood-opacity",
    "font-family",
    "font-feature-settings",
    "font-kerning",
    "font-size",
    "font-size-adjust",
    "font-stretch",
    "font-style",
    "font-variant",
    "font-variation-settings",
    "font-weight",
    "glyph-orientation-horizontal",
    "glyph-orientation-vertical",
    "image-rendering",
    "letter-spacing",
    "lighting-color",
    "marker-end",
    "marker-mid",
    "marker-start",
    "mask",
    "mask-type",
    "opacity",
    "overflow",
    "paint-order",
    "pointer-events",
    "shape-rendering",
    "stop-color",
    "stop-opacity",
    "stroke",
    "stroke-dasharray",
    "stroke-dashoffset",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-opacity",
    "stroke-width",
    "text-anchor",
    "text-decoration",
    "text-rendering",
    "transform",
    "transform-box",
    "transform-origin",
    "unicode-bidi",
    "visibility",
    "white-space",
    "word-spacing",
    "writing-mode",
];

/// Whether CSS may set `name` on SVG elements.
pub fn is_css_property(name: &str) -> bool {
    CSS_PROPERTIES.binary_search(&name).is_ok()
}

impl Doc {
    pub const fn new(limits: &Limits) -> Self {
        Self {
            nodes: Vec::new(),
            ids: BTreeMap::new(),
            max_nodes: limits.max_elements,
        }
    }

    fn push(
        &mut self,
        parent: Option<NodeId>,
        kind: Kind,
        origin: Option<NodeId>,
    ) -> Result<NodeId, Error> {
        if self.nodes.len() >= self.max_nodes {
            return Err(Error::ElementsLimitReached);
        }
        let id = self.nodes.len();
        let position = parent.map_or(0, |p| self.nodes[p].children.len());
        self.nodes.push(DNode {
            parent,
            children: Vec::new(),
            position,
            kind,
            origin,
        });
        if let Some(p) = parent {
            self.nodes[p].children.push(id);
        }
        Ok(id)
    }

    /// Append an SVG element. Attribute names must already be normalized.
    pub fn push_element(
        &mut self,
        parent: Option<NodeId>,
        tag: &str,
        attrs: BTreeMap<String, String>,
    ) -> Result<NodeId, Error> {
        let id_attr = attrs.get("id").cloned();
        let id = self.push(
            parent,
            Kind::Element {
                tag: tag.to_owned(),
                attrs,
            },
            None,
        )?;
        if let Some(name) = id_attr
            && !name.is_empty()
        {
            self.ids.entry(name).or_insert(id);
        }
        Ok(id)
    }

    /// Append a text run (merged with a preceding text sibling).
    pub fn push_text(&mut self, parent: NodeId, text: &str) -> Result<(), Error> {
        if let Some(&last) = self.nodes[parent].children.last()
            && let Kind::Text(t) = &mut self.nodes[last].kind
        {
            t.push_str(text);
            return Ok(());
        }
        self.push(Some(parent), Kind::Text(text.to_owned()), None)?;
        Ok(())
    }

    /// Normalize namespaced attributes into the plain names used internally. Returns
    /// `None` for attributes SVG ignores.
    pub fn attribute_name(namespace: &str, local: &str) -> Option<String> {
        match namespace {
            "" => Some(local.to_owned()),
            XLINK_NS if local == "href" => Some("xlink:href".to_owned()),
            crate::xml::XML_NAMESPACE if local == "space" || local == "lang" => {
                Some(format!("xml:{local}"))
            }
            _ => None,
        }
    }

    /// Resolve `xlink:href` into `href` (plain `href` wins) on every element.
    fn normalize_hrefs(&mut self) {
        for node in &mut self.nodes {
            if let Kind::Element { attrs, .. } = &mut node.kind
                && let Some(v) = attrs.remove("xlink:href")
            {
                attrs.entry("href".to_owned()).or_insert(v);
            }
        }
    }

    /// Apply the cascade and expand `<use>` elements.
    pub fn finish(&mut self, user_css: Option<&str>, limits: &Limits) -> Result<(), Error> {
        self.normalize_hrefs();
        css::cascade(self, user_css);
        self.expand_uses(limits)
    }

    pub fn tag(&self, id: NodeId) -> Option<&str> {
        match &self.nodes.get(id)?.kind {
            Kind::Element { tag, .. } => Some(tag),
            Kind::Text(_) => None,
        }
    }

    pub fn is(&self, id: NodeId, tag: &str) -> bool {
        self.tag(id) == Some(tag)
    }

    pub fn attrs(&self, id: NodeId) -> Option<&BTreeMap<String, String>> {
        match &self.nodes.get(id)?.kind {
            Kind::Element { attrs, .. } => Some(attrs),
            Kind::Text(_) => None,
        }
    }

    pub fn attrs_mut(&mut self, id: NodeId) -> Option<&mut BTreeMap<String, String>> {
        match &mut self.nodes.get_mut(id)?.kind {
            Kind::Element { attrs, .. } => Some(attrs),
            Kind::Text(_) => None,
        }
    }

    /// An element's own attribute.
    pub fn attr(&self, id: NodeId, name: &str) -> Option<&str> {
        self.attrs(id)?.get(name).map(String::as_str)
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.nodes.get(id)?.parent
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        self.nodes.get(id).map_or(&[], |n| n.children.as_slice())
    }

    /// Element children only.
    pub fn element_children(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.children(id)
            .iter()
            .copied()
            .filter(|&c| self.tag(c).is_some())
    }

    /// The property `name` as it applies to `id`: its own specified value, the inherited
    /// value for inherited properties, and `inherit` resolved through the parent chain.
    /// Returns the node that specified it too.
    pub fn find(&self, id: NodeId, name: &str) -> Option<(NodeId, &str)> {
        let inherited = is_inherited(name);
        let mut current = Some(id);
        while let Some(n) = current {
            match self.attr(n, name).map(str::trim) {
                Some("inherit") => {}
                Some(v) => return Some((n, v)),
                None if inherited => {}
                None => return None,
            }
            current = self.parent(n);
        }
        None
    }

    /// Shorthand for the value of [`Doc::find`].
    pub fn prop(&self, id: NodeId, name: &str) -> Option<&str> {
        self.find(id, name).map(|(_, v)| v)
    }

    /// The element an IRI or `url(#id)` reference names.
    pub fn resolve_ref(&self, reference: &str) -> Option<NodeId> {
        let id = crate::values::parse_iri(reference)?;
        self.ids.get(id).copied()
    }

    /// The element `href` names on `id`.
    pub fn href(&self, id: NodeId) -> Option<NodeId> {
        let href = self.attr(id, "href")?;
        let target = href.trim().strip_prefix('#')?;
        self.ids.get(target).copied()
    }

    /// Whether `ancestor` is `id` or one of its ancestors.
    pub fn is_ancestor(&self, ancestor: NodeId, id: NodeId) -> bool {
        let mut current = Some(id);
        while let Some(n) = current {
            if n == ancestor {
                return true;
            }
            current = self.parent(n);
        }
        false
    }

    fn depth(&self, id: NodeId) -> usize {
        let mut d = 0;
        let mut current = self.parent(id);
        while let Some(n) = current {
            d += 1;
            current = self.parent(n);
        }
        d
    }

    /// Clone the referenced element under each `<use>`.
    fn expand_uses(&mut self, limits: &Limits) -> Result<(), Error> {
        let mut i = 0;
        let mut expansions = 0usize;
        while i < self.nodes.len() {
            if self.is(i, "use")
                && self.nodes[i].children.is_empty()
                && let Some(target) = self.href(i)
                && self.tag(target).is_some()
                && !self.use_cycle(i, target)
            {
                expansions += 1;
                if expansions > limits.max_use_expansions {
                    return Err(Error::ElementsLimitReached);
                }
                if self.depth(i) >= limits.max_depth {
                    i += 1;
                    continue;
                }
                self.clone_subtree(target, i)?;
            }
            i += 1;
        }
        Ok(())
    }

    /// Whether cloning `target` under the `<use>` `at` would recurse.
    fn use_cycle(&self, at: NodeId, target: NodeId) -> bool {
        let mut current = Some(at);
        while let Some(n) = current {
            if n == target || self.nodes[n].origin == Some(target) {
                return true;
            }
            current = self.parent(n);
        }
        // A target containing a `use` that points back at one of our ancestors is caught
        // when that inner `use` is expanded; a target containing `at` itself recurses.
        self.is_ancestor(target, at)
            || self.nodes[at]
                .origin
                .is_some_and(|o| self.is_ancestor(target, o))
    }

    fn clone_subtree(&mut self, source: NodeId, parent: NodeId) -> Result<(), Error> {
        let kind = self.nodes[source].kind.clone();
        let origin = self.nodes[source].origin.unwrap_or(source);
        let id = self.push(Some(parent), kind, Some(origin))?;
        let children = self.nodes[source].children.clone();
        for c in children {
            self.clone_subtree(c, id)?;
        }
        Ok(())
    }

    /// The concatenated text of `id`'s descendants.
    pub fn text_content(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.collect_text(id, &mut out);
        out
    }

    fn collect_text(&self, id: NodeId, out: &mut String) {
        match &self.nodes[id].kind {
            Kind::Text(t) => out.push_str(t),
            Kind::Element { .. } => {
                for &c in &self.nodes[id].children {
                    self.collect_text(c, out);
                }
            }
        }
    }
}

/// Lower an XML document into a [`Doc`]. Elements outside the SVG namespace are dropped
/// with their subtrees.
pub fn from_xml(xml: &crate::xml::Document, limits: &Limits) -> Result<Doc, Error> {
    let root = xml.element(0).ok_or(Error::NotAnSvg)?;
    if root.namespace != SVG_NS || root.local != "svg" {
        return Err(Error::NotAnSvg);
    }
    let mut doc = Doc::new(limits);
    let mut stack: Vec<(usize, Option<NodeId>)> = vec![(0, None)];
    while let Some((xi, parent)) = stack.pop() {
        match &xml.nodes[xi].kind {
            crate::xml::NodeKind::Element(e) => {
                if e.namespace != SVG_NS {
                    continue;
                }
                let mut attrs = BTreeMap::new();
                for a in &e.attributes {
                    if let Some(name) = Doc::attribute_name(&a.namespace, &a.local) {
                        attrs.insert(name, a.value.clone());
                    }
                }
                let id = doc.push_element(parent, &e.local, attrs)?;
                for &c in xml.nodes[xi].children.iter().rev() {
                    stack.push((c, Some(id)));
                }
            }
            crate::xml::NodeKind::Text(t) => {
                if let Some(p) = parent {
                    doc.push_text(p, t)?;
                }
            }
        }
    }
    Ok(doc)
}
