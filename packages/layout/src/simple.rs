//! A small owned [`LayoutSource`] for tests, tools and hosts without a DOM, plus a helper
//! that computes styles from CSS declaration text.

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_css::cascade::{
    ApplicableDeclaration, CascadeInputs, LayerPosition, cascade, cascade_rank,
};
use bmux_css::media::Device;
use bmux_css::properties::{ComputedValues, PropertyDeclarationBlock};
use bmux_css::stylesheet::Origin;

use crate::input::{
    ElementData, ElementKind, LayoutSource, NodeData, NodeKey, PseudoKind, ReplacedContent,
    TableSpans,
};

/// Computes the style of an element from CSS declarations (as in a `style` attribute),
/// inheriting from `parent`.
#[must_use]
pub fn style_from_css(parent: Option<&ComputedValues>, css: &str) -> ComputedValues {
    style_from_css_with(
        parent,
        css,
        &Device::with_viewport(800.0, 600.0),
        parent.is_none(),
    )
}

/// Like [`style_from_css`] with an explicit device and root flag.
#[must_use]
pub fn style_from_css_with(
    parent: Option<&ComputedValues>,
    css: &str,
    device: &Device,
    is_root: bool,
) -> ComputedValues {
    let block = PropertyDeclarationBlock::parse_style_attribute(css);
    let declarations = [
        ApplicableDeclaration {
            block: Arc::new(block.clone()),
            important: false,
            origin: Origin::Author,
            rank: cascade_rank(Origin::Author, false, LayerPosition::StyleAttribute),
            specificity: 0,
            order: 0,
        },
        ApplicableDeclaration {
            block: Arc::new(block),
            important: true,
            origin: Origin::Author,
            rank: cascade_rank(Origin::Author, true, LayerPosition::StyleAttribute),
            specificity: 0,
            order: 1,
        },
    ];
    let registered = BTreeMap::new();
    let inputs = CascadeInputs {
        device,
        parent,
        root: None,
        is_root,
        is_pseudo: false,
        font_metrics: None,
        container: None,
        registered: &registered,
    };
    cascade(&declarations, &inputs)
}

#[derive(Debug, Clone)]
enum SimpleData {
    Element {
        style: ComputedValues,
        kind: ElementKind,
        pseudo: Option<PseudoKind>,
        spans: TableSpans,
    },
    Text(String),
}

#[derive(Debug, Clone)]
struct SimpleNode {
    data: SimpleData,
    parent: Option<NodeKey>,
    children: Vec<NodeKey>,
}

/// An owned document tree.
#[derive(Debug, Clone, Default)]
pub struct SimpleTree {
    nodes: Vec<SimpleNode>,
    root: Option<NodeKey>,
    document: bool,
    body: Option<NodeKey>,
}

impl SimpleTree {
    /// An empty tree.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            nodes: Vec::new(),
            root: None,
            document: false,
            body: None,
        }
    }

    /// Makes the root a document's root element (its `overflow` propagates to the viewport)
    /// with an HTML `body` (see [`LayoutSource::propagates_overflow`] and
    /// [`LayoutSource::body`]).
    pub const fn set_document(&mut self, document: bool, body: Option<NodeKey>) {
        self.document = document;
        self.body = body;
    }

    fn add(&mut self, parent: Option<NodeKey>, data: SimpleData) -> NodeKey {
        let key = NodeKey(self.nodes.len() as u64);
        self.nodes.push(SimpleNode {
            data,
            parent,
            children: Vec::new(),
        });
        match parent {
            Some(parent) => {
                if let Some(node) = self.nodes.get_mut(index(parent)) {
                    node.children.push(key);
                }
            }
            None => {
                if self.root.is_none() {
                    self.root = Some(key);
                }
            }
        }
        key
    }

    /// Adds an element.
    pub fn element(&mut self, parent: Option<NodeKey>, style: ComputedValues) -> NodeKey {
        self.add(
            parent,
            SimpleData::Element {
                style,
                kind: ElementKind::Normal,
                pseudo: None,
                spans: TableSpans::default(),
            },
        )
    }

    /// Adds an element of a given kind with pseudo-element and span data.
    pub fn element_with(
        &mut self,
        parent: Option<NodeKey>,
        style: ComputedValues,
        kind: ElementKind,
        pseudo: Option<PseudoKind>,
        spans: TableSpans,
    ) -> NodeKey {
        self.add(
            parent,
            SimpleData::Element {
                style,
                kind,
                pseudo,
                spans,
            },
        )
    }

    /// Adds a replaced element.
    pub fn replaced(
        &mut self,
        parent: Option<NodeKey>,
        style: ComputedValues,
        content: ReplacedContent,
    ) -> NodeKey {
        self.element_with(
            parent,
            style,
            ElementKind::Replaced(content),
            None,
            TableSpans::default(),
        )
    }

    /// Adds a text node.
    pub fn text(&mut self, parent: NodeKey, text: &str) -> NodeKey {
        self.add(Some(parent), SimpleData::Text(text.to_string()))
    }

    /// The style of an element.
    #[must_use]
    pub fn style(&self, node: NodeKey) -> Option<&ComputedValues> {
        match &self.nodes.get(index(node))?.data {
            SimpleData::Element { style, .. } => Some(style),
            SimpleData::Text(_) => None,
        }
    }

    /// Replaces the style of an element.
    pub fn set_style(&mut self, node: NodeKey, new_style: ComputedValues) {
        if let Some(SimpleNode {
            data: SimpleData::Element { style, .. },
            ..
        }) = self.nodes.get_mut(index(node))
        {
            *style = new_style;
        }
    }

    /// Replaces the text of a text node.
    pub fn set_text(&mut self, node: NodeKey, new_text: &str) {
        if let Some(SimpleNode {
            data: SimpleData::Text(text),
            ..
        }) = self.nodes.get_mut(index(node))
        {
            *text = new_text.to_string();
        }
    }

    /// Detaches a node from its parent (it and its subtree stay in the arena, unrendered).
    pub fn detach(&mut self, node: NodeKey) {
        let Some(parent) = self
            .nodes
            .get_mut(index(node))
            .and_then(|n| n.parent.take())
        else {
            return;
        };
        if let Some(parent) = self.nodes.get_mut(index(parent)) {
            parent.children.retain(|&child| child != node);
        }
    }

    /// Inserts a detached node as the child of `parent` at `position` (clamped).
    pub fn insert(&mut self, parent: NodeKey, position: usize, node: NodeKey) {
        self.detach(node);
        if let Some(n) = self.nodes.get_mut(index(node)) {
            n.parent = Some(parent);
        }
        if let Some(parent) = self.nodes.get_mut(index(parent)) {
            let position = position.min(parent.children.len());
            parent.children.insert(position, node);
        }
    }

    /// The children of a node.
    #[must_use]
    pub fn child_keys(&self, node: NodeKey) -> &[NodeKey] {
        self.nodes
            .get(index(node))
            .map_or(&[], |n| n.children.as_slice())
    }
}

#[allow(clippy::cast_possible_truncation)]
// Keys are created from vector indices.
const fn index(key: NodeKey) -> usize {
    key.0 as usize
}

impl LayoutSource for SimpleTree {
    fn root(&self) -> Option<NodeKey> {
        self.root
    }

    fn node(&self, node: NodeKey) -> NodeData<'_> {
        match self.nodes.get(index(node)).map(|n| &n.data) {
            Some(SimpleData::Element {
                style,
                kind,
                pseudo,
                spans,
            }) => NodeData::Element(ElementData {
                style,
                kind: *kind,
                pseudo: *pseudo,
                spans: *spans,
            }),
            Some(SimpleData::Text(text)) => NodeData::Text(text),
            None => NodeData::Text(""),
        }
    }

    fn children(&self, node: NodeKey, out: &mut Vec<NodeKey>) {
        out.extend_from_slice(self.child_keys(node));
    }

    fn propagates_overflow(&self) -> bool {
        self.document
    }

    fn body(&self) -> Option<NodeKey> {
        self.body
    }

    fn parent(&self, node: NodeKey) -> Option<NodeKey> {
        self.nodes.get(index(node))?.parent
    }

    fn previous_sibling(&self, node: NodeKey) -> Option<Option<NodeKey>> {
        let parent = self.nodes.get(index(node))?.parent?;
        let siblings = self.child_keys(parent);
        let at = siblings.iter().position(|&key| key == node)?;
        Some(at.checked_sub(1).map(|before| siblings[before]))
    }
}
