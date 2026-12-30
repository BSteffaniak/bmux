//! The deterministic simulator backend.
//!
//! It parses with a small tolerant tokenizer, keeps the DOM in an ordered
//! arena, records every DOM operation, dispatches events as the DOM standard
//! says, and lays documents out with fixed metrics: blocks stack one row per line, text wraps at word boundaries using
//! BMUX cell widths, bordered boxes take one cell per edge, lists indent two
//! cells, and tables split their width evenly. It has no CSS cascade beyond
//! tag defaults and a few inline `style` properties.
//!
//! Consumers test against it so their tests do not depend on a real engine's
//! behavior or build time.

mod documents;
mod events;
mod iterators;
mod parse;
mod ranges;
mod select;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::assets::AssetLoader;
use crate::models::{
    Anchor, BorderEdge, Borders, CellPoint, CellRect, ComputedStyle, Dirty, DispatchFlags,
    DispatchInit, DispatchStep, ErrorKind, EventTargetId, FocusRole, Focusable, HtmlError,
    IslandId, IslandKind, IslandSource, LayoutBox, LayoutSnapshot, LineStyle, LinkRegion,
    ListenOptions, NodeId, NodeInit, PixelSize, QualifiedAttribute, RasterImage, RasterIsland,
    Rgba, Rule, RuleAxis, TextCluster, TextRun, TextRunKind, TextStyle, Viewport,
};
use crate::raster::scale_pixels;
use crate::seams::{
    Boundary, Dom, IslandContent, LayoutEngine, NodeKind, Page, Rasterizer, SVG_NAMESPACE,
    StyleEngine,
};
use crate::snapshot::{DEFAULT_BAND_ROWS, index_bands};

use parse::Parsed;
use select::SelectorList;

/// Cells a range input's track takes.
const RANGE_CELLS: u32 = 12;

/// A DOM operation recorded by the simulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomOperation {
    /// An element was created.
    CreateElement {
        /// The new node.
        node: NodeId,
        /// Its tag.
        tag: String,
    },
    /// A text node was created.
    CreateText {
        /// The new node.
        node: NodeId,
        /// Its text.
        text: String,
    },
    /// A node was inserted.
    Insert {
        /// The new parent.
        parent: NodeId,
        /// The inserted node.
        child: NodeId,
        /// The sibling it was inserted before.
        before: Option<NodeId>,
    },
    /// A node was detached.
    Remove {
        /// The node.
        node: NodeId,
    },
    /// An attribute was set.
    SetAttribute {
        /// The element.
        node: NodeId,
        /// Attribute name.
        name: String,
        /// New value.
        value: String,
    },
    /// An attribute was removed.
    RemoveAttribute {
        /// The element.
        node: NodeId,
        /// Attribute name.
        name: String,
    },
    /// A node's text content was replaced.
    SetText {
        /// The node.
        node: NodeId,
        /// The new text.
        text: String,
    },
    /// An inline style property was set.
    SetStyle {
        /// The element.
        node: NodeId,
        /// Property name.
        property: String,
        /// New value.
        value: String,
    },
    /// A node was released by its last reference.
    Release {
        /// The node.
        node: NodeId,
        /// Nodes freed as a result (a released detached subtree).
        freed: usize,
    },
}

/// A shared, inspectable record of DOM operations.
pub type OperationLog = Arc<Mutex<Vec<DomOperation>>>;

/// Simulator options.
#[derive(Debug, Clone, Default)]
pub struct SimulatorOptions {
    /// Where DOM operations are recorded, when inspected.
    pub log: Option<OperationLog>,
}

#[derive(Debug, Clone)]
struct SimNode {
    kind: NodeKind,
    /// The document it belongs to.
    document: u64,
    tag: String,
    /// The prefix of its name.
    prefix: String,
    /// The element's namespace when not HTML.
    namespace: Option<String>,
    attrs: Vec<(String, String)>,
    /// The namespaces of attributes that have one, by their names.
    attr_namespaces: BTreeMap<String, String>,
    text: String,
    parent: Option<u64>,
    children: Vec<u64>,
    /// The fragment with the contents, of a template; of a document, the one that the
    /// contents of its templates belong to.
    contents: Option<u64>,
    /// The template that this fragment has the contents of, or the document that this one is
    /// for the templates' contents of.
    host: Option<u64>,
    style: BTreeMap<String, String>,
}

impl SimNode {
    const fn new(kind: NodeKind) -> Self {
        Self {
            kind,
            document: DOCUMENT,
            tag: String::new(),
            prefix: String::new(),
            namespace: None,
            attrs: Vec::new(),
            attr_namespaces: BTreeMap::new(),
            text: String::new(),
            parent: None,
            children: Vec::new(),
            contents: None,
            host: None,
            style: BTreeMap::new(),
        }
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .or_else(|| {
                // The tokenizer lower-cases parsed attribute names; foreign
                // (SVG) names such as `viewBox` still find them.
                self.namespace.as_ref()?;
                self.attrs
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
            })
            .map(|(_, value)| value.as_str())
    }
}

/// A document in the simulator.
#[derive(Debug)]
pub struct SimulatorPage {
    nodes: BTreeMap<u64, SimNode>,
    next: u64,
    log: Option<OperationLog>,
    assets: AssetLoader,
    images: BTreeMap<u64, Result<Vec<u8>, String>>,
    rects: Vec<(NodeId, CellRect)>,
    islands: BTreeMap<IslandId, IslandContent>,
    events: events::Events,
    iterators: iterators::Iterators,
    ranges: ranges::Ranges,
    /// See [`Dom::take_inserted_frames`].
    inserted_frames: Vec<NodeId>,
    /// The elements whose contents are still to be added, the innermost last.
    parsing: Vec<Open>,
    /// The script that the parse stopped at first, until it is asked for.
    script: Option<NodeId>,
    dirty: bool,
}

/// An element that the parser is in.
#[derive(Debug)]
struct Open {
    parent: u64,
    /// That of its children.
    namespace: Option<String>,
    nodes: std::vec::IntoIter<Parsed>,
}

const DOCUMENT: u64 = 0;

impl SimulatorPage {
    /// Parse `source` into a simulator document.
    #[must_use]
    pub fn load(source: &str, assets: AssetLoader, options: &SimulatorOptions) -> Self {
        let mut page = Self::load_pausing(source, assets, options);
        while page.next_parser_script().is_some() {}
        page
    }

    /// As [`Self::load`], but the parse stops at the first script;
    /// [`Page::next_parser_script`] drives it on.
    #[must_use]
    pub fn load_pausing(source: &str, assets: AssetLoader, options: &SimulatorOptions) -> Self {
        let mut page = Self {
            nodes: BTreeMap::from([(DOCUMENT, SimNode::new(NodeKind::Document))]),
            next: 1,
            log: options.log.clone(),
            assets,
            images: BTreeMap::new(),
            rects: Vec::new(),
            islands: BTreeMap::new(),
            events: events::Events::default(),
            iterators: iterators::Iterators::default(),
            ranges: ranges::Ranges::default(),
            inserted_frames: Vec::new(),
            parsing: vec![Open {
                parent: DOCUMENT,
                namespace: None,
                nodes: parse::parse_document(source).into_iter(),
            }],
            script: None,
            dirty: true,
        };
        page.script = page.parse_on();
        page
    }

    /// Build a parsed node, with what is in it, whose parent is in `namespace` (`None` for HTML).
    fn build(&mut self, parsed: Parsed, namespace: Option<&str>) -> u64 {
        let (id, inner, children) = self.make(parsed, namespace);
        let into = self.contents(id).unwrap_or(id);
        for child in children {
            let child = self.build(child, inner.as_deref());
            self.attach(into, child, None);
        }
        id
    }

    /// Make a parsed node: its id, the namespace of its children, and those.
    fn make(
        &mut self,
        parsed: Parsed,
        namespace: Option<&str>,
    ) -> (u64, Option<String>, Vec<Parsed>) {
        let kind = match &parsed {
            Parsed::Element { .. } => NodeKind::Element,
            Parsed::Text(_) => NodeKind::Text,
            Parsed::Comment(_) => NodeKind::Comment,
        };
        let id = self.alloc(kind);
        let mut node = SimNode::new(kind);
        let mut inner = None;
        let mut inside = Vec::new();
        match parsed {
            Parsed::Element {
                tag,
                attrs,
                children,
            } => {
                let namespace = if tag == "svg" {
                    Some(SVG_NAMESPACE)
                } else {
                    namespace
                };
                node.namespace = namespace.map(ToString::to_string);
                // HTML inside SVG starts again at `foreignObject`.
                if !tag.eq_ignore_ascii_case("foreignobject") {
                    inner.clone_from(&node.namespace);
                }
                node.tag = tag;
                node.attrs = attrs;
                inside = children;
            }
            Parsed::Text(text) | Parsed::Comment(text) => node.text = text,
        }
        self.nodes.insert(id, node);
        self.add_contents(id);
        (id, inner, inside)
    }

    /// Give an HTML template the fragment for its contents.
    fn add_contents(&mut self, id: u64) {
        let is_template = |node: &SimNode| node.tag == "template" && node.namespace.is_none();
        if self.nodes.get(&id).is_some_and(is_template) {
            let contents = self.alloc(NodeKind::Fragment);
            let document = self.nodes.get(&id).map_or(DOCUMENT, |node| node.document);
            let document = self.contents_document(document);
            if let Some(node) = self.nodes.get_mut(&contents) {
                node.host = Some(id);
                node.document = document;
            }
            if let Some(node) = self.nodes.get_mut(&id) {
                node.contents = Some(contents);
            }
        }
    }

    fn contents(&self, id: u64) -> Option<u64> {
        self.nodes.get(&id)?.contents
    }

    /// Add nodes of the source up to the next script that the parser would run, which is given,
    /// or to the end.
    fn parse_on(&mut self) -> Option<NodeId> {
        while let Some(open) = self.parsing.last_mut() {
            let parent = open.parent;
            let next = open.nodes.next();
            // (Nothing goes into what a script released.)
            let Some(parsed) = next.filter(|_| self.nodes.contains_key(&parent)) else {
                self.parsing.pop();
                continue;
            };
            let namespace = open.namespace.clone();
            let tag = match &parsed {
                Parsed::Element { tag, .. } => tag.as_str(),
                _ => "",
            };
            let is_script = tag == "script";
            // (Scripts in a template do not run.)
            if is_script || tag == "template" {
                let id = self.build(parsed, namespace.as_deref());
                self.attach(parent, id, None);
                if is_script {
                    self.load_images();
                    return Some(NodeId(id));
                }
                continue;
            }
            let (id, namespace, children) = self.make(parsed, namespace.as_deref());
            self.attach(parent, id, None);
            self.parsing.push(Open {
                parent: id,
                namespace,
                nodes: children.into_iter(),
            });
        }
        self.load_images();
        None
    }

    fn alloc(&mut self, kind: NodeKind) -> u64 {
        let id = self.next;
        self.next += 1;
        self.nodes.insert(id, SimNode::new(kind));
        id
    }

    fn record(&self, operation: DomOperation) {
        if let Some(log) = &self.log {
            log.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(operation);
        }
    }

    fn attach(&mut self, parent: u64, child: u64, before: Option<u64>) {
        self.detach(child);
        if let Some(document) = self.nodes.get(&parent).map(|node| node.document) {
            self.adopt_into(child, document);
        }
        if let Some(node) = self.nodes.get_mut(&child) {
            node.parent = Some(parent);
        }
        if let Some(node) = self.nodes.get_mut(&parent) {
            let at = before
                .and_then(|before| node.children.iter().position(|&id| id == before))
                .unwrap_or(node.children.len());
            node.children.insert(at, child);
            self.ranges.inserted(NodeId(parent), at);
        }
        if self.connected(child) {
            let mut inside = vec![child];
            self.descendants(child, &mut inside);
            inside.retain(|id| self.nodes[id].tag == "iframe");
            self.inserted_frames.extend(inside.into_iter().map(NodeId));
        }
        self.dirty = true;
    }

    fn detach(&mut self, child: u64) {
        let parent = self.nodes.get(&child).and_then(|node| node.parent);
        if parent.is_some() {
            self.iterators_before_removal(NodeId(child));
            self.ranges_before_removal(NodeId(child));
        }
        if let Some(parent) = parent
            && let Some(node) = self.nodes.get_mut(&parent)
        {
            node.children.retain(|&id| id != child);
        }
        if let Some(node) = self.nodes.get_mut(&child) {
            node.parent = None;
        }
        self.dirty = true;
    }

    fn element(&self, id: NodeId) -> Result<&SimNode, HtmlError> {
        self.nodes
            .get(&id.0)
            .filter(|node| node.kind == NodeKind::Element)
            .ok_or_else(|| HtmlError::new(ErrorKind::NotFound, format!("no element {id}")))
    }

    fn connected(&self, id: u64) -> bool {
        let mut current = Some(id);
        while let Some(at) = current {
            if at == DOCUMENT {
                return true;
            }
            current = self.nodes.get(&at).and_then(|node| node.parent);
        }
        false
    }

    fn descendants(&self, root: u64, out: &mut Vec<u64>) {
        if let Some(node) = self.nodes.get(&root) {
            for &child in &node.children {
                out.push(child);
                self.descendants(child, out);
            }
        }
    }

    fn load_images(&mut self) {
        let mut all = Vec::new();
        self.descendants(DOCUMENT, &mut all);
        for id in all {
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            if node.tag == "img"
                && !self.images.contains_key(&id)
                && let Some(src) = node.attr("src")
            {
                let result = self
                    .assets
                    .fetch_for(src, bmux_web_fetch::Destination::Image)
                    .map_err(|error| error.message);
                self.images.insert(id, result);
            }
        }
    }

    fn text_of(&self, id: u64, out: &mut String) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        match node.kind {
            NodeKind::Text | NodeKind::CData => out.push_str(&node.text),
            NodeKind::Element | NodeKind::Document | NodeKind::Fragment => {
                for &child in &node.children {
                    self.text_of(child, out);
                }
            }
            _ => {}
        }
    }

    fn outer_html(&self, id: u64, out: &mut String) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        match node.kind {
            NodeKind::Text => out.push_str(&escape(&node.text)),
            NodeKind::Element => {
                out.push('<');
                out.push_str(&node.tag);
                for (name, value) in &node.attrs {
                    let _ = write!(out, " {name}=\"{}\"", escape(value));
                }
                out.push('>');
                for &child in &node.children {
                    self.outer_html(child, out);
                }
                let _ = write!(out, "</{}>", node.tag);
            }
            _ => {}
        }
    }

    fn style_of(&self, id: u64, inherited: &ComputedStyle) -> ComputedStyle {
        let mut style = ComputedStyle {
            text: TextStyle {
                underline: false,
                strikethrough: false,
                overline: false,
                ..inherited.text
            },
            opacity_milli: 1000,
            ..ComputedStyle::default()
        };
        // Decorations propagate to descendants.
        style.text.underline = inherited.text.underline;
        style.text.strikethrough = inherited.text.strikethrough;
        let Some(node) = self.nodes.get(&id) else {
            return style;
        };
        match node.tag.as_str() {
            "b" | "strong" | "th" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "summary" => {
                style.text.bold = true;
            }
            "i" | "em" | "cite" | "var" => style.text.italic = true,
            "u" | "ins" | "a" => style.text.underline = true,
            "s" | "del" | "strike" => style.text.strikethrough = true,
            "code" | "pre" | "kbd" | "samp" | "tt" => style.text.monospace = true,
            _ => {}
        }
        if node.attr("border").is_some_and(|value| value != "0") && node.tag == "table" {
            style.borders = solid_borders();
        }
        let mut declarations: Vec<(String, String)> =
            node.attr("style").map_or_default(parse_declarations);
        declarations.extend(node.style.iter().map(|(k, v)| (k.clone(), v.clone())));
        for (property, value) in declarations {
            match property.as_str() {
                "color" => style.text.color = parse_color(&value),
                "background" | "background-color" => style.background = parse_color(&value),
                "font-weight" => {
                    style.text.bold =
                        value == "bold" || value.parse::<u32>().is_ok_and(|w| w >= 600);
                }
                "font-style" => style.text.italic = value == "italic" || value == "oblique",
                "text-decoration" | "text-decoration-line" => {
                    style.text.underline |= value.contains("underline");
                    style.text.strikethrough |= value.contains("line-through");
                }
                "border" => {
                    if value != "none" && value != "0" {
                        style.borders = solid_borders();
                        if value.contains("dashed") {
                            for edge in edges_mut(&mut style.borders) {
                                edge.line = LineStyle::Dashed;
                            }
                        }
                    }
                }
                "border-radius" => style.borders.rounded = [true; 4],
                "visibility" if value == "hidden" => {
                    style.visibility = crate::models::Visibility::Hidden;
                }
                _ => {}
            }
        }
        style
    }

    fn display(&self, id: u64) -> Display {
        let Some(node) = self.nodes.get(&id) else {
            return Display::None;
        };
        match node.kind {
            NodeKind::Text => return Display::Inline,
            NodeKind::Element => {}
            _ => return Display::None,
        }
        let declared = node
            .attr("style")
            .map_or_default(parse_declarations)
            .into_iter()
            .chain(node.style.iter().map(|(k, v)| (k.clone(), v.clone())))
            .filter(|(property, _)| property == "display")
            .map(|(_, value)| value)
            .next_back();
        if declared.as_deref() != Some("none")
            && node.attr("hidden").is_none()
            && matches!(node.tag.as_str(), "img" | "svg" | "canvas")
        {
            return Display::Island;
        }
        match declared.as_deref() {
            Some("none") => return Display::None,
            Some("block") => return Display::Block,
            Some("inline" | "inline-block") => return Display::Inline,
            _ => {}
        }
        if node.attr("hidden").is_some() {
            return Display::None;
        }
        match node.tag.as_str() {
            "head" | "script" | "style" | "title" | "template" | "meta" | "link" | "base" => {
                Display::None
            }
            "table" => Display::Table,
            "br" => Display::Break,
            "html" | "body" | "div" | "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "ul"
            | "ol" | "li" | "pre" | "blockquote" | "section" | "article" | "header" | "footer"
            | "nav" | "main" | "aside" | "figure" | "figcaption" | "details" | "summary" | "hr"
            | "dl" | "dt" | "dd" | "form" | "fieldset" | "address"
            // Controls (and their labels) take their own line in the
            // simulator's fixed metrics.
            | "input" | "select" | "textarea" | "button" | "label" => Display::Block,
            _ => Display::Inline,
        }
    }
}

const fn edges_mut(borders: &mut Borders) -> [&mut BorderEdge; 4] {
    [
        &mut borders.top,
        &mut borders.right,
        &mut borders.bottom,
        &mut borders.left,
    ]
}

const fn solid_borders() -> Borders {
    let edge = BorderEdge {
        line: LineStyle::Solid,
        color: None,
    };
    Borders {
        top: edge,
        right: edge,
        bottom: edge,
        left: edge,
        rounded: [false; 4],
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn parse_declarations(style: &str) -> Vec<(String, String)> {
    style
        .split(';')
        .filter_map(|declaration| {
            let (property, value) = declaration.split_once(':')?;
            Some((
                property.trim().to_ascii_lowercase(),
                value
                    .trim()
                    .trim_end_matches("!important")
                    .trim()
                    .to_ascii_lowercase(),
            ))
        })
        .collect()
}

fn parse_color(value: &str) -> Option<Rgba> {
    let hex = value.strip_prefix('#')?;
    let digit = |at: usize, len: usize| u8::from_str_radix(hex.get(at..at + len)?, 16).ok();
    match hex.len() {
        3 => Some(Rgba::rgb(
            digit(0, 1)? * 17,
            digit(1, 1)? * 17,
            digit(2, 1)? * 17,
        )),
        6 => Some(Rgba::rgb(digit(0, 2)?, digit(2, 2)?, digit(4, 2)?)),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Display {
    None,
    Block,
    Inline,
    Island,
    Table,
    Break,
}

impl Dom for SimulatorPage {
    fn document(&self) -> NodeId {
        NodeId(DOCUMENT)
    }

    fn parent(&self, node: NodeId) -> Option<NodeId> {
        self.nodes.get(&node.0)?.parent.map(NodeId)
    }

    fn children(&self, node: NodeId) -> Vec<NodeId> {
        self.nodes
            .get(&node.0)
            .map_or_default(|node| node.children.iter().copied().map(NodeId).collect())
    }

    fn node_iterator(&mut self, root: NodeId) -> u64 {
        self.iterators.add(root)
    }

    fn node_iterator_at(&self, iterator: u64) -> Option<(NodeId, bool)> {
        self.iterators.at(iterator)
    }

    fn move_node_iterator(&mut self, iterator: u64, node: NodeId, before: bool) {
        self.iterators.move_to(iterator, node, before);
    }

    fn drop_node_iterator(&mut self, iterator: u64) {
        self.iterators.remove(iterator);
    }

    fn node_document(&self, node: NodeId) -> Option<NodeId> {
        self.nodes.get(&node.0).map(|node| NodeId(node.document))
    }

    fn is_in_document(&self, node: NodeId) -> bool {
        let root = self.root(node.0);
        self.kind(NodeId(root)) == Some(NodeKind::Document)
    }

    fn create_document(&mut self, _html: bool) -> NodeId {
        NodeId(self.new_document())
    }

    fn parse_document(&mut self, html: &str, _shadow_roots: bool) -> NodeId {
        let document = self.new_document();
        let start = html.trim_start().get(..9).unwrap_or_default();
        if !start.eq_ignore_ascii_case("<!doctype")
            && let Some(node) = self.nodes.get_mut(&document)
        {
            node.tag = "quirks".to_string();
        }
        for parsed in parse::parse_whole_document(html) {
            let child = self.build(parsed, None);
            self.attach(document, child, None);
        }
        NodeId(document)
    }

    fn adopt(&mut self, node: NodeId, document: NodeId) {
        self.detach(node.0);
        self.adopt_into(node.0, document.0);
    }

    fn create_node(&mut self, document: NodeId, init: NodeInit<'_>) -> Option<NodeId> {
        self.new_node(document.0, init).map(NodeId)
    }

    fn names(&self, node: NodeId) -> Vec<String> {
        self.nodes.get(&node.0).map_or_default(documents::names)
    }

    fn attributes(&self, node: NodeId) -> Vec<QualifiedAttribute> {
        self.nodes
            .get(&node.0)
            .map_or_default(documents::attributes)
    }

    fn set_attribute_ns(
        &mut self,
        node: NodeId,
        namespace: &str,
        name: &str,
        value: &str,
    ) -> Result<(), HtmlError> {
        let name = self.name_in(node, namespace, name)?;
        self.set_attribute(node, &name, value)
    }

    fn create_range(&mut self, node: NodeId) -> u64 {
        self.ranges.add(node)
    }

    fn range(&self, range: u64) -> Option<(Boundary, Boundary)> {
        self.ranges.at(range)
    }

    fn set_range(&mut self, range: u64, start: Boundary, end: Boundary) {
        self.ranges.set(range, start, end);
    }

    fn drop_range(&mut self, range: u64) {
        self.ranges.remove(range);
    }

    fn replace_data(&mut self, node: NodeId, offset: usize, count: usize, data: &str) {
        self.replace_text(node, offset, count, data);
    }

    fn split_text(&mut self, node: NodeId, offset: usize) -> Option<NodeId> {
        self.split(node, offset)
    }

    fn normalize(&mut self, node: NodeId) {
        self.join_texts(node);
    }

    fn template_contents(&self, node: NodeId) -> Option<NodeId> {
        self.contents(node.0).map(NodeId)
    }

    fn template_host(&self, node: NodeId) -> Option<NodeId> {
        self.nodes.get(&node.0)?.host.map(NodeId)
    }

    fn kind(&self, node: NodeId) -> Option<NodeKind> {
        self.nodes.get(&node.0).map(|node| node.kind)
    }

    fn tag_name(&self, node: NodeId) -> Option<String> {
        self.element(node).ok().map(|node| node.tag.clone())
    }

    fn attribute(&self, node: NodeId, name: &str) -> Option<String> {
        let element = self.element(node).ok()?;
        element
            .attr(&attribute_key(element, name))
            .map(ToString::to_string)
    }

    fn attribute_names(&self, node: NodeId) -> Vec<String> {
        self.element(node)
            .map_or_default(|node| node.attrs.iter().map(|(name, _)| name.clone()).collect())
    }

    fn text_content(&self, node: NodeId) -> String {
        if matches!(
            self.kind(node),
            Some(NodeKind::Comment | NodeKind::ProcessingInstruction)
        ) {
            return self.nodes[&node.0].text.clone();
        }
        let mut out = String::new();
        self.text_of(node.0, &mut out);
        out
    }

    fn element_by_id(&self, id: &str) -> Option<NodeId> {
        let mut all = Vec::new();
        self.descendants(DOCUMENT, &mut all);
        all.into_iter()
            .find(|candidate| {
                self.nodes
                    .get(candidate)
                    .is_some_and(|node| node.attr("id") == Some(id))
            })
            .map(NodeId)
    }

    fn named_elements(&self, name: &str) -> Vec<NodeId> {
        const NAMED: [&str; 5] = ["embed", "form", "iframe", "img", "object"];
        let mut all = Vec::new();
        if !name.is_empty() {
            self.descendants(DOCUMENT, &mut all);
        }
        all.into_iter()
            .filter(|id| {
                self.nodes.get(id).is_some_and(|node| {
                    node.attr("id") == Some(name)
                        || (node.attr("name") == Some(name) && NAMED.contains(&node.tag.as_str()))
                })
            })
            .map(NodeId)
            .collect()
    }

    fn query_selector_all(&self, selector: &str) -> Result<Vec<NodeId>, HtmlError> {
        self.query_selector_all_in(NodeId(DOCUMENT), selector)
    }

    fn query_selector_all_in(
        &self,
        root: NodeId,
        selector: &str,
    ) -> Result<Vec<NodeId>, HtmlError> {
        let list = parse_selector(selector)?;
        let mut all = Vec::new();
        self.descendants(root.0, &mut all);
        Ok(all
            .into_iter()
            .filter(|&id| self.element_matches(&list, id))
            .map(NodeId)
            .collect())
    }

    fn matches(&self, node: NodeId, selector: &str) -> Result<bool, HtmlError> {
        let list = parse_selector(selector)?;
        Ok(self.element_matches(&list, node.0))
    }

    fn namespace(&self, node: NodeId) -> Option<String> {
        let element = self.element(node).ok()?;
        Some(
            element
                .namespace
                .clone()
                .unwrap_or_else(|| crate::seams::HTML_NAMESPACE.to_string()),
        )
    }

    fn create_element_ns(&mut self, namespace: &str, tag: &str) -> NodeId {
        let (prefix, tag) = tag.split_once(':').unwrap_or(("", tag));
        if namespace == crate::seams::HTML_NAMESPACE {
            let id = self.create_element(tag);
            if let Some(node) = self.nodes.get_mut(&id.0) {
                node.prefix = prefix.to_string();
            }
            return id;
        }
        let id = self.alloc(NodeKind::Element);
        if let Some(node) = self.nodes.get_mut(&id) {
            // Foreign elements keep their case (`foreignObject`, `linearGradient`).
            node.tag = tag.to_string();
            node.prefix = prefix.to_string();
            node.namespace = Some(namespace.to_string());
        }
        self.record(DomOperation::CreateElement {
            node: NodeId(id),
            tag: tag.to_string(),
        });
        NodeId(id)
    }

    fn create_comment(&mut self, text: &str) -> NodeId {
        let id = self.alloc(NodeKind::Comment);
        if let Some(node) = self.nodes.get_mut(&id) {
            node.text = text.to_string();
        }
        NodeId(id)
    }

    fn set_inner_html(&mut self, node: NodeId, html: &str) -> Result<(), HtmlError> {
        let element = self.element(node)?;
        let namespace = element.namespace.clone();
        let inner = if element.tag.eq_ignore_ascii_case("foreignobject") {
            None
        } else {
            namespace
        };
        let into = self.contents(node.0).unwrap_or(node.0);
        for child in self.children(NodeId(into)) {
            self.detach(child.0);
        }
        for parsed in parse::parse(html) {
            let child = self.build(parsed, inner.as_deref());
            self.attach(into, child, None);
        }
        self.load_images();
        self.record(DomOperation::SetText {
            node,
            text: html.to_string(),
        });
        Ok(())
    }

    fn take_inserted_frames(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.inserted_frames)
    }

    fn is_connected(&self, node: NodeId) -> bool {
        self.connected(node.0)
    }

    fn create_element(&mut self, tag: &str) -> NodeId {
        let id = self.alloc(NodeKind::Element);
        if let Some(node) = self.nodes.get_mut(&id) {
            node.tag = tag.to_ascii_lowercase();
        }
        self.add_contents(id);
        self.record(DomOperation::CreateElement {
            node: NodeId(id),
            tag: tag.to_ascii_lowercase(),
        });
        NodeId(id)
    }

    fn create_text(&mut self, text: &str) -> NodeId {
        let id = self.alloc(NodeKind::Text);
        if let Some(node) = self.nodes.get_mut(&id) {
            node.text = text.to_string();
        }
        self.record(DomOperation::CreateText {
            node: NodeId(id),
            text: text.to_string(),
        });
        NodeId(id)
    }

    fn insert_before(
        &mut self,
        parent: NodeId,
        child: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), HtmlError> {
        if !self.nodes.contains_key(&parent.0) || !self.nodes.contains_key(&child.0) {
            return Err(HtmlError::new(ErrorKind::NotFound, "no such node"));
        }
        if let Some(before) = before
            && self.parent(before) != Some(parent)
        {
            return Err(HtmlError::new(
                ErrorKind::NotFound,
                format!("{before} is not a child of {parent}"),
            ));
        }
        self.attach(parent.0, child.0, before.map(|node| node.0));
        self.load_images();
        self.record(DomOperation::Insert {
            parent,
            child,
            before,
        });
        Ok(())
    }

    fn remove(&mut self, node: NodeId) -> Result<(), HtmlError> {
        if !self.nodes.contains_key(&node.0) {
            return Err(HtmlError::new(
                ErrorKind::NotFound,
                format!("no node {node}"),
            ));
        }
        self.detach(node.0);
        self.record(DomOperation::Remove { node });
        Ok(())
    }

    fn set_attribute(&mut self, node: NodeId, name: &str, value: &str) -> Result<(), HtmlError> {
        let name = attribute_key(self.element(node)?, name);
        if let Some(element) = self.nodes.get_mut(&node.0) {
            match element.attrs.iter_mut().find(|(key, _)| *key == name) {
                Some(entry) => entry.1 = value.to_string(),
                None => element.attrs.push((name.clone(), value.to_string())),
            }
        }
        if name == "src" {
            self.images.remove(&node.0);
            self.load_images();
        }
        self.dirty = true;
        self.record(DomOperation::SetAttribute {
            node,
            name,
            value: value.to_string(),
        });
        Ok(())
    }

    fn remove_attribute(&mut self, node: NodeId, name: &str) -> Result<(), HtmlError> {
        let name = attribute_key(self.element(node)?, name);
        if let Some(element) = self.nodes.get_mut(&node.0) {
            element.attrs.retain(|(key, _)| *key != name);
            element.attr_namespaces.remove(&name);
        }
        self.dirty = true;
        self.record(DomOperation::RemoveAttribute { node, name });
        Ok(())
    }

    fn set_text_content(&mut self, node: NodeId, text: &str) -> Result<(), HtmlError> {
        let kind = self
            .kind(node)
            .ok_or_else(|| HtmlError::new(ErrorKind::NotFound, format!("no node {node}")))?;
        if matches!(
            kind,
            NodeKind::Text | NodeKind::CData | NodeKind::Comment | NodeKind::ProcessingInstruction
        ) {
            self.replace_text(node, 0, usize::MAX, text);
        } else {
            let children = self.children(node);
            for child in children {
                self.detach(child.0);
            }
            let id = self.alloc(NodeKind::Text);
            if let Some(entry) = self.nodes.get_mut(&id) {
                entry.text = text.to_string();
            }
            self.attach(node.0, id, None);
        }
        self.dirty = true;
        self.record(DomOperation::SetText {
            node,
            text: text.to_string(),
        });
        Ok(())
    }

    fn release(&mut self, node: NodeId) {
        let mut freed = 0;
        let detached_root = self.nodes.get(&node.0).is_some_and(|entry| {
            entry.parent.is_none() && entry.host.is_none() && node.0 != DOCUMENT
        });
        if detached_root && !self.connected(node.0) && !self.has_strays(node.0) {
            let mut subtree = vec![node.0];
            while let Some(id) = subtree.pop() {
                if let Some(entry) = self.nodes.remove(&id) {
                    subtree.extend(entry.children);
                    subtree.extend(entry.contents);
                    self.images.remove(&id);
                    self.events.forget(id);
                    self.ranges.forget(NodeId(id));
                    freed += 1;
                }
            }
        }
        self.record(DomOperation::Release { node, freed });
    }
}

/// How an attribute name is stored: lower case on HTML elements, as given on
/// foreign (SVG) elements, whose attribute names are case-sensitive.
fn attribute_key(element: &SimNode, name: &str) -> String {
    if element.namespace.is_some() {
        name.to_string()
    } else {
        name.to_ascii_lowercase()
    }
}

/// A parsed selector, or the error for unsupported syntax.
fn parse_selector(selector: &str) -> Result<SelectorList, HtmlError> {
    SelectorList::parse(selector).ok_or_else(|| {
        HtmlError::new(
            ErrorKind::NotFound,
            format!("the simulator does not support the selector {selector:?}"),
        )
    })
}

#[derive(Clone, Copy)]
struct SimElement<'page> {
    page: &'page SimulatorPage,
    id: u64,
    node: &'page SimNode,
}

impl select::Element for SimElement<'_> {
    fn tag(&self) -> &str {
        &self.node.tag
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.node.attr(name)
    }

    fn parent(&self) -> Option<Self> {
        let id = self.node.parent?;
        let node = self.page.nodes.get(&id)?;
        (node.kind == NodeKind::Element).then_some(SimElement {
            page: self.page,
            id,
            node,
        })
    }

    fn position(&self) -> (usize, usize) {
        let siblings: Vec<u64> = self
            .node
            .parent
            .and_then(|parent| self.page.nodes.get(&parent))
            .map_or_else(
                || vec![self.id],
                |parent| {
                    parent
                        .children
                        .iter()
                        .copied()
                        .filter(|child| {
                            self.page
                                .nodes
                                .get(child)
                                .is_some_and(|n| n.kind == NodeKind::Element)
                        })
                        .collect()
                },
            );
        let index = siblings.iter().position(|&id| id == self.id).unwrap_or(0);
        (index, siblings.len())
    }
}

impl SimulatorPage {
    fn element_matches(&self, list: &SelectorList, id: u64) -> bool {
        self.nodes.get(&id).is_some_and(|node| {
            node.kind == NodeKind::Element
                && list.matches(SimElement {
                    page: self,
                    id,
                    node,
                })
        })
    }
}

impl StyleEngine for SimulatorPage {
    fn computed_property(&mut self, node: NodeId, property: &str) -> Option<String> {
        self.element(node).ok()?;
        let property = property.to_ascii_lowercase();
        if property == "display" {
            return Some(
                match self.display(node.0) {
                    Display::None => "none",
                    Display::Inline => "inline",
                    Display::Island => "inline-block",
                    Display::Table => "table",
                    Display::Block | Display::Break => "block",
                }
                .to_string(),
            );
        }
        // Inherited properties come from the nearest element declaring them.
        let inherited = matches!(
            property.as_str(),
            "color" | "font-size" | "font-family" | "font-weight" | "font-style" | "visibility"
        );
        let mut current = Some(node.0);
        while let Some(at) = current {
            if let Some((_, value)) = self
                .declarations(at)
                .into_iter()
                .rev()
                .find(|(name, _)| *name == property)
            {
                return Some(value);
            }
            if !inherited {
                break;
            }
            current = self.nodes.get(&at).and_then(|entry| entry.parent);
        }
        Some(
            match property.as_str() {
                "position" => "static",
                "visibility" | "overflow" | "overflow-x" | "overflow-y" => "visible",
                "box-sizing" => "content-box",
                "max-width" | "max-height" => "none",
                "font-size" => "16px",
                "font-family" => "sans-serif",
                "font-weight" => "400",
                "font-style" => "normal",
                "opacity" => "1",
                "color" => "rgb(0, 0, 0)",
                "background-color" => "rgba(0, 0, 0, 0)",
                _ if property.starts_with("padding")
                    || property.starts_with("margin")
                    || property.ends_with("-width") && property.starts_with("border") =>
                {
                    "0px"
                }
                _ => return None,
            }
            .to_string(),
        )
    }

    fn computed_style(&mut self, node: NodeId) -> Option<ComputedStyle> {
        self.element(node).ok()?;
        // Cascade from the root so inherited text attributes are included.
        let mut chain = vec![node.0];
        let mut current = self.nodes.get(&node.0)?.parent;
        while let Some(at) = current {
            chain.push(at);
            current = self.nodes.get(&at)?.parent;
        }
        let mut style = ComputedStyle {
            opacity_milli: 1000,
            ..ComputedStyle::default()
        };
        for id in chain.into_iter().rev() {
            style = self.style_of(id, &style);
        }
        Some(style)
    }

    fn set_style_property(
        &mut self,
        node: NodeId,
        property: &str,
        value: &str,
    ) -> Result<(), HtmlError> {
        self.element(node)?;
        if let Some(element) = self.nodes.get_mut(&node.0) {
            element
                .style
                .insert(property.to_ascii_lowercase(), value.to_ascii_lowercase());
        }
        self.dirty = true;
        self.record(DomOperation::SetStyle {
            node,
            property: property.to_string(),
            value: value.to_string(),
        });
        Ok(())
    }
}

impl SimulatorPage {
    /// The inline declarations of an element: its `style` attribute, then
    /// properties set through [`StyleEngine::set_style_property`].
    fn declarations(&self, id: u64) -> Vec<(String, String)> {
        let Some(node) = self.nodes.get(&id) else {
            return Vec::new();
        };
        let mut declarations: Vec<(String, String)> =
            node.attr("style").map_or_default(parse_declarations);
        declarations.extend(node.style.iter().map(|(k, v)| (k.clone(), v.clone())));
        declarations
    }
}

impl LayoutEngine for SimulatorPage {
    fn needs_layout(&self) -> bool {
        self.dirty
    }

    fn layout(&mut self, viewport: Viewport) -> Result<LayoutSnapshot, HtmlError> {
        let mut flow = Flow {
            page: self,
            viewport,
            snapshot: LayoutSnapshot {
                viewport: Some(viewport),
                ..LayoutSnapshot::default()
            },
            rects: Vec::new(),
            islands: BTreeMap::new(),
            offsets: BTreeMap::new(),
            links: BTreeMap::new(),
        };
        let width = u32::from(viewport.cols).max(1);
        let base = ComputedStyle {
            opacity_milli: 1000,
            ..ComputedStyle::default()
        };
        let height = flow.block_children(DOCUMENT, 0, 0, width, &base, None);
        let mut snapshot = flow.snapshot;
        let rects = flow.rects;
        let islands = flow.islands;
        snapshot.rows = height;
        snapshot.cols = width;
        snapshot.title = self.title();
        // Sequential focus order (HTML 6.6.3): positive `tabindex` ascending, then
        // `tabindex` 0 in tree order, then negative (click-focusable only), ties in
        // tree order. Simulator node ids follow tree order.
        snapshot.focusables.sort_by_key(|focusable| {
            (
                crate::models::tab_order_class(focusable.tab_index),
                focusable.node.0,
            )
        });
        index_bands(&mut snapshot, DEFAULT_BAND_ROWS);
        self.rects = rects;
        self.islands = islands;
        self.dirty = false;
        Ok(snapshot)
    }

    fn node_rect(&self, node: NodeId) -> Option<CellRect> {
        // An element's box, or the union of its text runs for inline elements.
        self.rects
            .iter()
            .filter(|(id, _)| *id == node)
            .map(|(_, rect)| *rect)
            .reduce(|a, b| {
                let (col, row) = (a.col.min(b.col), a.row.min(b.row));
                CellRect::new(
                    col,
                    row,
                    a.right().max(b.right()) - col,
                    a.bottom().max(b.bottom()) - row,
                )
            })
    }

    fn hit_test(&self, point: CellPoint) -> Option<NodeId> {
        // The innermost rectangle wins; among equal ones, the latest painted.
        self.rects
            .iter()
            .enumerate()
            .filter(|(_, (_, rect))| rect.contains(point))
            .min_by_key(|(index, (_, rect))| {
                (
                    u64::from(rect.width) * u64::from(rect.height),
                    usize::MAX - index,
                )
            })
            .map(|(_, (node, _))| *node)
    }
}

impl SimulatorPage {
    fn title(&self) -> Option<String> {
        let mut all = Vec::new();
        self.descendants(DOCUMENT, &mut all);
        let id = all
            .into_iter()
            .find(|id| self.nodes.get(id).is_some_and(|node| node.tag == "title"))?;
        let mut text = String::new();
        self.text_of(id, &mut text);
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        (!text.is_empty()).then_some(text)
    }
}

impl Page for SimulatorPage {
    fn base_url(&self) -> &str {
        self.assets.base()
    }

    /// A full reload: the simulator rebuilds its tree from `source`.
    fn replace_source(&mut self, source: &str) -> Result<(), HtmlError> {
        let options = SimulatorOptions {
            log: self.log.clone(),
        };
        *self = Self::load(source, self.assets.clone(), &options);
        Ok(())
    }

    fn island_content(&self, island: IslandId) -> Result<IslandContent, HtmlError> {
        self.islands
            .get(&island)
            .cloned()
            .ok_or_else(|| HtmlError::new(ErrorKind::NotFound, format!("no island {island}")))
    }

    fn tick(&mut self, _now: Duration) -> Dirty {
        if self.dirty {
            Dirty::LAYOUT
        } else {
            Dirty::CLEAN
        }
    }

    fn next_parser_script(&mut self) -> Option<NodeId> {
        self.script.take().or_else(|| self.parse_on())
    }

    fn parser_write(&mut self, markup: &str) {
        if let Some(open) = self.parsing.last() {
            self.parsing.push(Open {
                parent: open.parent,
                namespace: open.namespace.clone(),
                nodes: parse::parse(markup).into_iter(),
            });
        }
    }

    fn hosts_events(&self) -> bool {
        true
    }

    fn listen(
        &mut self,
        target: EventTargetId,
        event_type: &str,
        callback: u64,
        options: ListenOptions,
    ) -> bool {
        self.add_listener(target, event_type, callback, options)
    }

    fn unlisten(&mut self, target: EventTargetId, event_type: &str, callback: u64, capture: bool) {
        self.remove_listener(target, event_type, callback, capture);
    }

    fn dispatch_begin(
        &mut self,
        target: EventTargetId,
        init: &DispatchInit,
    ) -> Option<(u64, Vec<EventTargetId>)> {
        self.begin_dispatch(target, init)
    }

    fn dispatch_next(&mut self, handle: u64, flags: DispatchFlags) -> Option<DispatchStep> {
        self.next_step(handle, flags)
    }

    fn dispatch_finish(&mut self, handle: u64, flags: DispatchFlags) -> bool {
        self.end_dispatch(handle, flags)
    }
}

/// An inline item waiting to be placed on lines.
#[derive(Debug, Clone)]
struct Inline {
    node: u64,
    text: String,
    style: TextStyle,
    background: Option<Rgba>,
    link: Option<u32>,
    preformatted: bool,
    hard_break: bool,
}

struct Flow<'page> {
    page: &'page SimulatorPage,
    viewport: Viewport,
    snapshot: LayoutSnapshot,
    rects: Vec<(NodeId, CellRect)>,
    islands: BTreeMap<IslandId, IslandContent>,
    offsets: BTreeMap<u64, u32>,
    links: BTreeMap<u64, u32>,
}

impl Flow<'_> {
    /// Lay out `parent`'s children as a block flow; returns the height used.
    fn block_children(
        &mut self,
        parent: u64,
        x: u32,
        y: u32,
        width: u32,
        style: &ComputedStyle,
        link: Option<u32>,
    ) -> u32 {
        let children = self
            .page
            .nodes
            .get(&parent)
            .map_or_default(|node| node.children.clone());
        let preformatted = self
            .page
            .nodes
            .get(&parent)
            .is_some_and(|node| node.tag == "pre")
            || style.text.monospace && self.in_pre(parent);
        let mut cursor = y;
        let mut pending: Vec<Inline> = Vec::new();
        for child in children {
            match self.page.display(child) {
                Display::None => {}
                Display::Inline | Display::Break => {
                    self.collect_inline(child, style, link, preformatted, &mut pending);
                }
                Display::Block | Display::Island | Display::Table => {
                    cursor += self.place_inline(parent, &mut pending, x, cursor, width);
                    cursor += self.block(child, x, cursor, width, style, link);
                }
            }
        }
        cursor += self.place_inline(parent, &mut pending, x, cursor, width);
        cursor - y
    }

    fn in_pre(&self, mut id: u64) -> bool {
        loop {
            let Some(node) = self.page.nodes.get(&id) else {
                return false;
            };
            if node.tag == "pre" {
                return true;
            }
            let Some(parent) = node.parent else {
                return false;
            };
            id = parent;
        }
    }

    fn link_for(&mut self, id: u64, inherited: Option<u32>) -> Option<u32> {
        let node = self.page.nodes.get(&id)?;
        if node.tag != "a" {
            return inherited;
        }
        let Some(href) = node.attr("href") else {
            return inherited;
        };
        if let Some(&index) = self.links.get(&id) {
            return Some(index);
        }
        let index = u32::try_from(self.snapshot.links.len()).unwrap_or(u32::MAX);
        self.snapshot.links.push(LinkRegion {
            node: NodeId(id),
            href: self.page.assets.resolve_href(href).into(),
            rects: Vec::new(),
        });
        self.links.insert(id, index);
        Some(index)
    }

    fn collect_inline(
        &mut self,
        id: u64,
        inherited: &ComputedStyle,
        link: Option<u32>,
        preformatted: bool,
        out: &mut Vec<Inline>,
    ) {
        let Some(node) = self.page.nodes.get(&id) else {
            return;
        };
        match node.kind {
            NodeKind::Text => out.push(Inline {
                node: node.parent.unwrap_or(DOCUMENT),
                text: node.text.clone(),
                style: inherited.text,
                background: inherited.background,
                link,
                preformatted,
                hard_break: false,
            }),
            NodeKind::Element => match self.page.display(id) {
                Display::Break => out.push(Inline {
                    node: id,
                    text: String::new(),
                    style: inherited.text,
                    background: None,
                    link,
                    preformatted,
                    hard_break: true,
                }),
                Display::None => {}
                _ => {
                    let mut style = self.page.style_of(id, inherited);
                    if style.background.is_none() {
                        style.background = inherited.background;
                    }
                    let link = self.link_for(id, link);
                    if let Some(index) = link
                        && self.links.get(&id) == Some(&index)
                        && is_focusable(node)
                    {
                        // Rect filled in once the link's runs are placed.
                        self.snapshot.focusables.push(Focusable {
                            node: NodeId(id),
                            rect: CellRect::default(),
                            role: FocusRole::Link,
                            tab_index: tab_index(node),
                        });
                    }
                    let children = node.children.clone();
                    for child in children {
                        self.collect_inline(child, &style, link, preformatted, out);
                    }
                }
            },
            _ => {}
        }
    }

    /// Place pending inline content as wrapped lines; returns rows used.
    // One pass over the items keeps the line cursor, source offsets and
    // pending space in one place.
    #[allow(clippy::too_many_lines)]
    fn place_inline(
        &mut self,
        context: u64,
        pending: &mut Vec<Inline>,
        x: u32,
        y: u32,
        width: u32,
    ) -> u32 {
        if pending.is_empty() {
            return 0;
        }
        let items = std::mem::take(pending);
        let mut source = self.offsets.get(&context).copied().unwrap_or(0);
        let mut row = 0u32;
        let mut col = 0u32;
        let mut line_used = false;
        let mut pending_space: Option<(usize, u32)> = None; // (item, source)
        for (index, item) in items.iter().enumerate() {
            if item.hard_break {
                row += 1;
                col = 0;
                line_used = true;
                pending_space = None;
                continue;
            }
            if item.preformatted {
                for (line_index, line) in item.text.split('\n').enumerate() {
                    if line_index > 0 {
                        row += 1;
                        col = 0;
                    }
                    if !line.is_empty() {
                        let used = self.emit(context, item, line, source, x + col, y + row);
                        col += used;
                        line_used = true;
                    }
                    source += u32::try_from(line.len() + 1).unwrap_or(0);
                }
                continue;
            }
            let mut rest = item.text.as_str();
            while !rest.is_empty() {
                let trimmed = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
                if trimmed.len() != rest.len() {
                    if col > 0 {
                        pending_space = Some((index, source));
                    }
                    source += 1;
                    rest = trimmed;
                    continue;
                }
                let end = rest
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(rest.len());
                let word = &rest[..end];
                let word_width =
                    u32::try_from(bmux_cell_geometry::display_width(word)).unwrap_or(0);
                let space = u32::from(pending_space.is_some() && col > 0);
                if col > 0 && col + space + word_width > width {
                    row += 1;
                    col = 0;
                    pending_space = None;
                }
                if let Some((space_item, space_source)) = pending_space.take()
                    && col > 0
                {
                    col += self.emit(
                        context,
                        &items[space_item],
                        " ",
                        space_source,
                        x + col,
                        y + row,
                    );
                }
                // Break words wider than the line by grapheme.
                let mut piece_start = 0;
                let mut piece_width = 0u32;
                for (offset, grapheme) in grapheme_offsets(word) {
                    let grapheme_width =
                        u32::try_from(bmux_cell_geometry::grapheme_width(grapheme)).unwrap_or(0);
                    if col + piece_width + grapheme_width > width && col + piece_width > 0 {
                        let piece = &word[piece_start..offset];
                        if !piece.is_empty() {
                            self.emit(
                                context,
                                item,
                                piece,
                                source + u32::try_from(piece_start).unwrap_or(0),
                                x + col,
                                y + row,
                            );
                        }
                        row += 1;
                        col = 0;
                        piece_start = offset;
                        piece_width = 0;
                    }
                    piece_width += grapheme_width;
                }
                let piece = &word[piece_start..];
                if !piece.is_empty() {
                    col += self.emit(
                        context,
                        item,
                        piece,
                        source + u32::try_from(piece_start).unwrap_or(0),
                        x + col,
                        y + row,
                    );
                }
                line_used = true;
                source += u32::try_from(word.len()).unwrap_or(0);
                rest = &rest[end..];
            }
        }
        self.offsets.insert(context, source);
        if line_used || col > 0 { row + 1 } else { row }
    }

    /// Emit one run; returns its width.
    fn emit(
        &mut self,
        context: u64,
        item: &Inline,
        text: &str,
        source: u32,
        col: u32,
        row: u32,
    ) -> u32 {
        let mut clusters = Vec::new();
        let mut offset = 0u32;
        for (start, grapheme) in grapheme_offsets(text) {
            let width = u8::try_from(bmux_cell_geometry::grapheme_width(grapheme)).unwrap_or(2);
            let start = u32::try_from(start).unwrap_or(0);
            clusters.push(TextCluster {
                offset,
                width,
                text: start..start + u32::try_from(grapheme.len()).unwrap_or(0),
            });
            offset += u32::from(width);
        }
        let run = TextRun {
            node: NodeId(item.node),
            context: NodeId(context),
            origin: CellPoint::new(col, row),
            text: text.to_string(),
            clusters,
            source: source..source + u32::try_from(text.len()).unwrap_or(0),
            style: item.style,
            background: item.background,
            link: item.link,
            kind: TextRunKind::Content,
            clip: None,
        };
        let rect = run.rect();
        if let Some(link) = item.link
            && let Some(region) = self.snapshot.links.get_mut(link as usize)
        {
            region.rects.push(rect);
            let node = region.node;
            if let Some(focusable) = self
                .snapshot
                .focusables
                .iter_mut()
                .find(|focusable| focusable.node == node && focusable.rect.is_empty())
            {
                focusable.rect = rect;
            }
        }
        self.rects.push((NodeId(item.node), rect));
        self.snapshot.runs.push(run);
        offset
    }

    #[allow(clippy::too_many_lines)]
    // One match over the simulator's fixed block kinds reads best in one place.
    fn block(
        &mut self,
        id: u64,
        x: u32,
        y: u32,
        width: u32,
        inherited: &ComputedStyle,
        link: Option<u32>,
    ) -> u32 {
        let Some(node) = self.page.nodes.get(&id).cloned() else {
            return 0;
        };
        let style = self.page.style_of(id, inherited);
        let link = self.link_for(id, link);
        let display = self.page.display(id);
        let mut height = match display {
            Display::Island => self.island(id, &node, x, y, width, link),
            Display::Table => self.table(id, x, y, width, &style),
            _ if node.tag == "hr" => {
                self.snapshot.rules.push(Rule {
                    axis: RuleAxis::Horizontal,
                    start: CellPoint::new(x, y),
                    length: width,
                    edge: BorderEdge {
                        line: LineStyle::Solid,
                        color: None,
                    },
                    clip: None,
                });
                1
            }
            _ => {
                let border = u32::from(style.borders.any_visible());
                let indent = match node.tag.as_str() {
                    "ul" | "ol" | "blockquote" | "dd" | "summary" => 2,
                    _ => 0,
                };
                let inner_x = x + border + indent;
                let inner_width = width.saturating_sub(2 * border + indent).max(1);
                let mut used = if node.tag == "details" && node.attr("open").is_none() {
                    // A closed disclosure shows only its summary.
                    let summary = node.children.iter().copied().find(|child| {
                        self.page
                            .nodes
                            .get(child)
                            .is_some_and(|n| n.tag == "summary")
                    });
                    summary.map_or(0, |summary| {
                        self.block(summary, inner_x, y + border, inner_width, &style, link)
                    })
                } else {
                    self.block_children(id, inner_x, y + border, inner_width, &style, link)
                };
                if crate::controls::is_range(self.page, NodeId(id)) {
                    let range = crate::controls::range(self.page, NodeId(id));
                    let text = crate::controls::range_text(&range, inner_width.min(RANGE_CELLS));
                    self.control_run(id, &text, inner_x, y + border, style.text);
                    used = used.max(1);
                } else if let Some((text, placeholder)) =
                    crate::controls::display_text(self.page, NodeId(id))
                {
                    let mut text_style = style.text;
                    // Placeholders are told apart from values by slant.
                    text_style.italic |= placeholder;
                    self.control_run(id, &text, inner_x, y + border, text_style);
                    used = used.max(1);
                }
                if node.tag == "li" || node.tag == "summary" {
                    let marker = self.marker(id, &node);
                    let marker_width =
                        u32::try_from(bmux_cell_geometry::display_width(&marker)).unwrap_or(0);
                    let marker_col = if node.tag == "summary" {
                        x
                    } else {
                        x.saturating_sub(marker_width)
                    };
                    self.marker_run(id, &marker, marker_col, y + border, style.text);
                    used = used.max(1);
                }
                if is_focusable(&node) && node.tag != "a" {
                    self.snapshot.focusables.push(Focusable {
                        node: NodeId(id),
                        rect: CellRect::new(x, y, width, used + 2 * border),
                        role: if node.tag == "summary" {
                            FocusRole::Summary
                        } else {
                            FocusRole::Other
                        },
                        tab_index: tab_index(&node),
                    });
                }
                used + 2 * border
            }
        };
        let rect = CellRect::new(x, y, width, height);
        if let Some(name) = node
            .attr("id")
            .or_else(|| (node.tag == "a").then(|| node.attr("name")).flatten())
        {
            self.snapshot.anchors.push(Anchor {
                name: name.into(),
                node: NodeId(id),
                rect,
            });
        }
        if display != Display::Island && (style.background.is_some() || style.borders.any_visible())
        {
            self.snapshot.boxes.push(LayoutBox {
                node: NodeId(id),
                rect,
                style,
                clip: None,
            });
        }
        self.rects.push((NodeId(id), rect));
        if matches!(
            node.tag.as_str(),
            "p" | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "ul"
                | "ol"
                | "pre"
                | "table"
                | "figure"
                | "blockquote"
        ) && !self.inside_list_item(id)
        {
            height += 1;
        }
        height
    }

    fn inside_list_item(&self, id: u64) -> bool {
        self.page
            .nodes
            .get(&id)
            .and_then(|node| node.parent)
            .and_then(|parent| self.page.nodes.get(&parent))
            .is_some_and(|parent| parent.tag == "li")
    }

    fn marker(&self, id: u64, node: &SimNode) -> String {
        if node.tag == "summary" {
            let open = node
                .parent
                .and_then(|parent| self.page.nodes.get(&parent))
                .is_some_and(|parent| parent.attr("open").is_some());
            return if open { "▾ " } else { "▸ " }.to_string();
        }
        let parent = node.parent.and_then(|parent| self.page.nodes.get(&parent));
        if parent.is_some_and(|parent| parent.tag == "ol") {
            let position = parent.map_or(0, |parent| {
                parent
                    .children
                    .iter()
                    .filter(|child| self.page.nodes.get(child).is_some_and(|n| n.tag == "li"))
                    .position(|&child| child == id)
                    .unwrap_or(0)
            });
            format!("{}. ", position + 1)
        } else {
            "• ".to_string()
        }
    }

    fn control_run(&mut self, id: u64, text: &str, col: u32, row: u32, style: TextStyle) {
        self.marker_run(id, text, col, row, style);
        if let Some(run) = self.snapshot.runs.last_mut() {
            run.kind = TextRunKind::Control;
        }
    }

    fn marker_run(&mut self, id: u64, marker: &str, col: u32, row: u32, style: TextStyle) {
        let mut clusters = Vec::new();
        let mut offset = 0;
        for (start, grapheme) in grapheme_offsets(marker) {
            let width = u8::try_from(bmux_cell_geometry::grapheme_width(grapheme)).unwrap_or(1);
            let start = u32::try_from(start).unwrap_or(0);
            clusters.push(TextCluster {
                offset,
                width,
                text: start..start + u32::try_from(grapheme.len()).unwrap_or(0),
            });
            offset += u32::from(width);
        }
        self.snapshot.runs.push(TextRun {
            node: NodeId(id),
            context: NodeId(id),
            origin: CellPoint::new(col, row),
            text: marker.to_string(),
            clusters,
            source: 0..0,
            style,
            background: None,
            link: None,
            kind: TextRunKind::Marker,
            clip: None,
        });
    }

    // Island kind, content, alt text and caption are resolved together.
    #[allow(clippy::too_many_lines)]
    fn island(
        &mut self,
        id: u64,
        node: &SimNode,
        x: u32,
        y: u32,
        width: u32,
        link: Option<u32>,
    ) -> u32 {
        let cell = self.viewport.cell_px;
        let declarations = self.page.declarations(id);
        let px = |name: &str| {
            let parse = |value: &str| {
                value
                    .trim()
                    .trim_end_matches("px")
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite() && *value >= 0.0)
            };
            // A CSS size wins over the attribute (a canvas's attribute is its
            // bitmap size).
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // Finite, non-negative pixel lengths, rounded up to whole pixels.
            declarations
                .iter()
                .rev()
                .find(|(property, _)| property == name)
                .and_then(|(_, value)| parse(value))
                .or_else(|| node.attr(name).and_then(parse))
                .map(|value| value.ceil().min(f64::from(u32::MAX)) as u32)
        };
        let cols = px("width").map_or(width, |w| w.div_ceil(u32::from(cell.width)).clamp(1, width));
        let rows = px("height").map_or(4, |h| h.div_ceil(u32::from(cell.height)).max(1));
        let (kind, content, source) = match node.tag.as_str() {
            "svg" => {
                let mut markup = String::new();
                self.page.outer_html(id, &mut markup);
                (
                    IslandKind::Svg,
                    Some(IslandContent::Svg {
                        source: markup.into(),
                    }),
                    IslandSource::Lazy,
                )
            }
            "canvas" => (
                IslandKind::Canvas,
                None,
                IslandSource::Unavailable {
                    reason: "canvas needs scripts".to_string(),
                },
            ),
            _ => match self.page.images.get(&id) {
                Some(Ok(bytes)) => (
                    IslandKind::Image,
                    Some(IslandContent::Pixels(fingerprint_image(bytes))),
                    IslandSource::Lazy,
                ),
                Some(Err(reason)) => (
                    IslandKind::Image,
                    None,
                    IslandSource::Unavailable {
                        reason: reason.clone(),
                    },
                ),
                None => (
                    IslandKind::Image,
                    None,
                    IslandSource::Unavailable {
                        reason: "no src".to_string(),
                    },
                ),
            },
        };
        let alt = node
            .attr("alt")
            .or_else(|| node.attr("aria-label"))
            .map(ToString::to_string)
            .or_else(|| {
                node.children.iter().find_map(|child| {
                    let child_node = self.page.nodes.get(child)?;
                    (child_node.tag == "title").then(|| {
                        let mut text = String::new();
                        self.page.text_of(*child, &mut text);
                        text
                    })
                })
            })
            .filter(|alt| !alt.trim().is_empty());
        let caption = node
            .parent
            .and_then(|parent| self.page.nodes.get(&parent))
            .filter(|parent| parent.tag == "figure")
            .and_then(|figure| {
                figure.children.iter().find_map(|child| {
                    (self.page.nodes.get(child)?.tag == "figcaption").then(|| {
                        let mut text = String::new();
                        self.page.text_of(*child, &mut text);
                        text.trim().to_string()
                    })
                })
            });
        let island_id = IslandId(id);
        let rect = CellRect::new(x, y, cols, rows);
        if let Some(content) = content {
            self.islands.insert(island_id, content);
        }
        if let Some(link) = link
            && let Some(region) = self.snapshot.links.get_mut(link as usize)
        {
            region.rects.push(rect);
        }
        self.snapshot.islands.push(RasterIsland {
            id: island_id,
            node: NodeId(id),
            rect,
            kind,
            alt,
            caption,
            intrinsic: match (px("width"), px("height")) {
                (Some(w), Some(h)) => Some(PixelSize::new(w, h)),
                _ => None,
            },
            source,
            link,
            clip: None,
        });
        rows
    }

    fn table(&mut self, id: u64, x: u32, y: u32, width: u32, style: &ComputedStyle) -> u32 {
        let mut rows = Vec::new();
        self.collect_rows(id, &mut rows);
        let columns = rows
            .iter()
            .map(|row| self.cells(*row).len())
            .max()
            .unwrap_or(0);
        if columns == 0 {
            return 0;
        }
        let bordered = style.borders.any_visible();
        let columns_u32 = u32::try_from(columns).unwrap_or(1);
        let gutter = u32::from(bordered);
        let inner = width.saturating_sub(gutter * (columns_u32 + 1));
        let column_width = (inner / columns_u32).max(1);
        let mut cursor = y;
        for row in rows {
            let mut height = 1u32;
            let start = cursor + gutter;
            let mut cell_boxes = Vec::new();
            for (index, cell) in self.cells(row).into_iter().enumerate() {
                let index = u32::try_from(index).unwrap_or(0);
                let cell_x = x + gutter + index * (column_width + gutter);
                let cell_style = self.page.style_of(cell, style);
                if bordered {
                    cell_boxes.push(self.snapshot.boxes.len());
                    self.snapshot.boxes.push(LayoutBox {
                        node: NodeId(cell),
                        rect: CellRect::new(cell_x - 1, start - 1, column_width + 2, 0),
                        style: ComputedStyle {
                            borders: style.borders,
                            ..cell_style
                        },
                        clip: None,
                    });
                }
                let used =
                    self.block_children(cell, cell_x, start, column_width, &cell_style, None);
                height = height.max(used);
            }
            // Fix cell heights now the row height is known.
            let row_height = height + 2 * gutter;
            for index in cell_boxes {
                self.snapshot.boxes[index].rect.height = row_height;
            }
            cursor = start + height;
        }
        cursor + gutter - y
    }

    fn collect_rows(&self, id: u64, out: &mut Vec<u64>) {
        let Some(node) = self.page.nodes.get(&id) else {
            return;
        };
        for &child in &node.children {
            match self.page.nodes.get(&child).map(|n| n.tag.as_str()) {
                Some("tr") => out.push(child),
                Some("thead" | "tbody" | "tfoot") => self.collect_rows(child, out),
                _ => {}
            }
        }
    }

    fn cells(&self, row: u64) -> Vec<u64> {
        self.page.nodes.get(&row).map_or_default(|node| {
            node.children
                .iter()
                .copied()
                .filter(|child| {
                    self.page
                        .nodes
                        .get(child)
                        .is_some_and(|n| n.tag == "td" || n.tag == "th")
                })
                .collect()
        })
    }
}

fn is_focusable(node: &SimNode) -> bool {
    match node.tag.as_str() {
        "a" => node.attr("href").is_some(),
        "button" | "input" | "select" | "textarea" | "summary" => true,
        _ => node
            .attr("tabindex")
            .is_some_and(|value| value.parse::<i32>().is_ok_and(|v| v >= 0)),
    }
}

fn tab_index(node: &SimNode) -> i32 {
    node.attr("tabindex")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn grapheme_offsets(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let base = text.as_ptr() as usize;
    bmux_cell_geometry::graphemes(text)
        .map(move |grapheme| (grapheme.as_ptr() as usize - base, grapheme))
}

/// A tiny deterministic image derived from asset bytes, standing in for
/// decoding.
fn fingerprint_image(bytes: &[u8]) -> RasterImage {
    let sum = bytes.iter().fold(0u32, |acc, &byte| {
        acc.wrapping_mul(31).wrapping_add(u32::from(byte))
    });
    let [r, g, b, _] = sum.to_le_bytes();
    RasterImage {
        size: PixelSize::new(2, 2),
        rgba: [r, g, b, 255].repeat(4).into(),
    }
}

/// The simulator's rasterizer: deterministic pixels at the requested size.
#[derive(Debug, Clone, Copy, Default)]
pub struct SimulatorRasterizer;

impl Rasterizer for SimulatorRasterizer {
    fn rasterize(
        &mut self,
        content: &IslandContent,
        size: PixelSize,
    ) -> Result<RasterImage, HtmlError> {
        match content {
            IslandContent::Pixels(image) => Ok(scale_pixels(image, size)),
            IslandContent::PreparedSvg(_) => Err(HtmlError::new(
                ErrorKind::Raster,
                "the simulator draws SVG markup only",
            )),
            IslandContent::Svg { source } => {
                let shade = u8::try_from(source.len() % 200).unwrap_or(0) + 40;
                let pixels = usize::try_from(size.area()).unwrap_or(0);
                Ok(RasterImage {
                    size,
                    rgba: [shade, shade, 255 - shade, 255].repeat(pixels).into(),
                })
            }
        }
    }
}
