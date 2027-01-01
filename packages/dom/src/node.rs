//! Node identities, names and the compact per-node data stored in the arena.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use bmux_css::properties::PropertyDeclarationBlock;
use bmux_css::selectors::ElementState;

use crate::forms::FormState;

/// Node generations stay below this (2^20): packed ids ([`NodeId::to_bits`]) leave their
/// top 12 bits zero for hosts to namespace them (a page's frames).
pub const GENERATION_LIMIT: u32 = 1 << 20;

/// A generational reference to a node in a [`crate::Dom`].
///
/// The index names an arena slot and the generation counts how many nodes have lived in that
/// slot, so an id kept after its node was freed is detected as stale instead of naming a later
/// node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId {
    index: u32,
    generation: NonZeroU32,
}

impl NodeId {
    pub(crate) const fn new(index: u32, generation: NonZeroU32) -> Self {
        Self { index, generation }
    }

    /// The arena slot.
    #[must_use]
    pub const fn index(self) -> usize {
        self.index as usize
    }

    /// The slot's generation when this id was issued.
    #[must_use]
    pub const fn generation(self) -> u32 {
        self.generation.get()
    }

    /// The id packed into 64 bits (generation in the high half): a stable opaque key, for
    /// example a style map key or a facade `NodeId`. Generations stay below
    /// [`GENERATION_LIMIT`], so the top 12 bits are always zero.
    #[must_use]
    pub const fn to_bits(self) -> u64 {
        ((self.generation.get() as u64) << 32) | self.index as u64
    }

    /// Unpack [`NodeId::to_bits`]; `None` when the generation half is zero.
    #[must_use]
    pub const fn from_bits(bits: u64) -> Option<Self> {
        #[allow(clippy::cast_possible_truncation)]
        // Splitting a u64 into its two 32-bit halves.
        let (index, generation) = (bits as u32, (bits >> 32) as u32);
        match NonZeroU32::new(generation) {
            Some(generation) => Some(Self { index, generation }),
            None => None,
        }
    }
}

/// The DOM `nodeType` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u16)]
pub enum NodeType {
    /// `ELEMENT_NODE`
    Element = 1,
    /// `ATTRIBUTE_NODE` (attributes are not arena nodes; listed for completeness).
    Attribute = 2,
    /// `TEXT_NODE`
    Text = 3,
    /// `CDATA_SECTION_NODE`
    CDataSection = 4,
    /// `PROCESSING_INSTRUCTION_NODE`
    ProcessingInstruction = 7,
    /// `COMMENT_NODE`
    Comment = 8,
    /// `DOCUMENT_NODE`
    Document = 9,
    /// `DOCUMENT_TYPE_NODE`
    DocumentType = 10,
    /// `DOCUMENT_FRAGMENT_NODE` (also shadow roots)
    DocumentFragment = 11,
}

/// An interned string (local names, prefixes, ids, classes). Resolve it with
/// [`crate::Dom::atom`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Atom(pub(crate) u32);

/// A string interner. Strings are never freed while the arena lives.
#[derive(Debug, Clone, Default)]
pub(crate) struct Interner {
    strings: Vec<Arc<str>>,
    map: BTreeMap<Arc<str>, u32>,
    /// The bytes of the strings, with their entries.
    bytes: usize,
}

impl Interner {
    pub(crate) fn intern(&mut self, text: &str) -> Atom {
        if let Some(&index) = self.map.get(text) {
            return Atom(index);
        }
        let index = u32::try_from(self.strings.len()).expect("fewer than 2^32 atoms");
        let shared: Arc<str> = Arc::from(text);
        // (An entry in each list, and the counts of the shared string.)
        self.bytes += text.len() + 2 * size_of::<Arc<str>>() + 3 * size_of::<usize>();
        self.strings.push(shared.clone());
        self.map.insert(shared, index);
        Atom(index)
    }

    /// The atom of `text`, if anything has that name.
    pub(crate) fn find(&self, text: &str) -> Option<Atom> {
        self.map.get(text).copied().map(Atom)
    }

    pub(crate) const fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn get(&self, text: &str) -> Option<Atom> {
        self.map.get(text).map(|&index| Atom(index))
    }

    pub(crate) fn resolve(&self, atom: Atom) -> &str {
        &self.strings[atom.0 as usize]
    }
}

/// The HTML namespace URL.
pub const HTML_NS: &str = "http://www.w3.org/1999/xhtml";
/// The SVG namespace URL.
pub const SVG_NS: &str = "http://www.w3.org/2000/svg";
/// The `MathML` namespace URL.
pub const MATHML_NS: &str = "http://www.w3.org/1998/Math/MathML";
/// The `XLink` namespace URL.
pub const XLINK_NS: &str = "http://www.w3.org/1999/xlink";
/// The XML namespace URL.
pub const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";
/// The XMLNS namespace URL.
pub const XMLNS_NS: &str = "http://www.w3.org/2000/xmlns/";

/// A namespace: the well-known ones inline, any other URL interned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Ns {
    /// No namespace (the null namespace).
    #[default]
    None,
    /// HTML.
    Html,
    /// SVG.
    Svg,
    /// `MathML`.
    MathMl,
    /// `XLink`.
    XLink,
    /// XML.
    Xml,
    /// XMLNS.
    Xmlns,
    /// Any other namespace URL.
    Other(Atom),
}

impl Ns {
    pub(crate) fn from_url(url: &str, atoms: &mut Interner) -> Self {
        match url {
            "" => Self::None,
            HTML_NS => Self::Html,
            SVG_NS => Self::Svg,
            MATHML_NS => Self::MathMl,
            XLINK_NS => Self::XLink,
            XML_NS => Self::Xml,
            XMLNS_NS => Self::Xmlns,
            other => Self::Other(atoms.intern(other)),
        }
    }

    pub(crate) fn lookup_url(url: &str, atoms: &Interner) -> Option<Self> {
        Some(match url {
            "" => Self::None,
            HTML_NS => Self::Html,
            SVG_NS => Self::Svg,
            MATHML_NS => Self::MathMl,
            XLINK_NS => Self::XLink,
            XML_NS => Self::Xml,
            XMLNS_NS => Self::Xmlns,
            other => Self::Other(atoms.get(other)?),
        })
    }

    pub(crate) fn url(self, atoms: &Interner) -> &str {
        match self {
            Self::None => "",
            Self::Html => HTML_NS,
            Self::Svg => SVG_NS,
            Self::MathMl => MATHML_NS,
            Self::XLink => XLINK_NS,
            Self::Xml => XML_NS,
            Self::Xmlns => XMLNS_NS,
            Self::Other(atom) => atoms.resolve(atom),
        }
    }

    pub(crate) const fn from_parser(ns: bmux_html_parser::Namespace) -> Self {
        use bmux_html_parser::Namespace as P;
        match ns {
            P::None => Self::None,
            P::Html => Self::Html,
            P::Svg => Self::Svg,
            P::MathMl => Self::MathMl,
            P::XLink => Self::XLink,
            P::Xml => Self::Xml,
            P::Xmlns => Self::Xmlns,
        }
    }
}

/// An element's or attribute's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QualName {
    /// The namespace.
    pub ns: Ns,
    /// The prefix, if any.
    pub prefix: Option<Atom>,
    /// The local name.
    pub local: Atom,
}

/// An attribute stored inline on its element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    /// The name.
    pub name: QualName,
    /// The value.
    pub value: String,
}

/// A shadow root's mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ShadowRootMode {
    /// `open`: `element.shadowRoot` exposes it.
    #[default]
    Open,
    /// `closed`.
    Closed,
}

/// A shadow root's slot assignment mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum SlotAssignmentMode {
    /// Slottables are assigned by name.
    #[default]
    Named,
    /// Slottables are assigned with `slot.assign()`.
    Manual,
}

/// The data of a shadow root.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
// The shadow root flags of the DOM Standard.
pub struct ShadowRootData {
    /// The host element.
    pub host: NodeId,
    /// The mode.
    pub mode: ShadowRootMode,
    /// `delegatesFocus`.
    pub delegates_focus: bool,
    /// The slot assignment mode.
    pub slot_assignment: SlotAssignmentMode,
    /// `clonable`.
    pub clonable: bool,
    /// `serializable`.
    pub serializable: bool,
    /// Created by the parser from `<template shadowrootmode>`.
    pub declarative: bool,
    /// Available to element internals.
    pub available_to_element_internals: bool,
}

/// The data of a document node.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
// The document flags of the DOM and HTML standards.
pub struct DocumentData {
    /// An HTML document (as opposed to an XML document).
    pub is_html: bool,
    /// The document mode.
    pub quirks_mode: QuirksMode,
    /// The content type.
    pub content_type: String,
    /// The document URL.
    pub url: String,
    /// Whether the document has a browsing context (a window is its event parent).
    pub has_browsing_context: bool,
    /// Whether the parser may attach declarative shadow roots.
    pub allow_declarative_shadow_roots: bool,
    /// The document's inert template contents owner document, once created.
    pub(crate) template_owner: Option<NodeId>,
    /// The document whose template contents owner document this is.
    pub(crate) template_owner_of: Option<NodeId>,
    /// How many other nodes belong to this document (not counted for the main document).
    pub(crate) nodes: usize,
    /// The focused element.
    pub(crate) focused: Option<NodeId>,
    /// The hovered element.
    pub(crate) hovered: Option<NodeId>,
    /// The element being activated (`:active`).
    pub(crate) active: Option<NodeId>,
    /// The selection's range.
    pub(crate) selection: crate::range::SelectionData,
}

/// A document's mode.
pub use bmux_html_parser::QuirksMode;

/// A DOCTYPE's data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctypeData {
    /// The name.
    pub name: String,
    /// The public identifier.
    pub public_id: String,
    /// The system identifier.
    pub system_id: String,
}

/// Script element flags the parser and the host use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScriptFlags {
    /// Inserted by the parser.
    pub parser_inserted: bool,
    /// *Already started*: the script will never run (fragment parsing, cut-off input) or ran.
    pub already_started: bool,
}

/// The data of an element.
#[derive(Debug, Clone)]
pub struct ElementData {
    /// The qualified name.
    pub name: QualName,
    /// Attributes in order.
    pub attrs: Vec<Attr>,
    /// The cached `id` attribute.
    pub id: Option<Atom>,
    /// The cached class list (the `class` attribute split on ASCII whitespace, deduplicated).
    pub classes: Vec<Atom>,
    /// The parsed `style` attribute.
    pub style: Option<Arc<PropertyDeclarationBlock>>,
    /// A template's contents.
    pub template_contents: Option<NodeId>,
    /// The attached shadow root.
    pub shadow_root: Option<NodeId>,
    /// User-action state set by the host (`:hover`, `:active`, `:focus`, ...).
    pub user_state: ElementState,
    /// Whether a custom element is defined (`:defined`). Non-custom elements always are.
    pub defined: bool,
    /// Form-associated state for `input`, `textarea`, `select` and `option`.
    pub form: Option<Box<FormState>>,
    /// Script flags (for `script` elements).
    pub script: ScriptFlags,
    /// The form owner the parser associated.
    pub form_owner: Option<NodeId>,
}

/// What a node is.
#[derive(Debug, Clone)]
pub enum NodeData {
    /// A document.
    Document(Box<DocumentData>),
    /// A DOCTYPE.
    Doctype(Box<DoctypeData>),
    /// A document fragment; `host` is the template element for template contents.
    Fragment {
        /// The template whose contents this is.
        host: Option<NodeId>,
    },
    /// A shadow root.
    ShadowRoot(Box<ShadowRootData>),
    /// An element.
    Element(Box<ElementData>),
    /// A text node.
    Text(String),
    /// A CDATA section (XML documents only).
    CData(String),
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

/// Per-node flag bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NodeFlags(pub u16);

impl NodeFlags {
    /// The node's shadow-including root is a document.
    pub const CONNECTED: Self = Self(1);
    /// The node's own style must be recomputed.
    pub const STYLE_DIRTY: Self = Self(1 << 1);
    /// Every descendant's style must be recomputed.
    pub const SUBTREE_STYLE_DIRTY: Self = Self(1 << 2);
    /// Some descendant has a style dirty bit set.
    pub const DESCENDANT_STYLE_DIRTY: Self = Self(1 << 3);
    /// The node's layout must be recomputed.
    pub const LAYOUT_DIRTY: Self = Self(1 << 4);
    /// Some descendant needs layout.
    pub const DESCENDANT_LAYOUT_DIRTY: Self = Self(1 << 5);
    /// A child-list change of this node is queued for invalidation.
    pub const CHILDREN_CHANGED_PENDING: Self = Self(1 << 6);
    /// This element and every later element sibling are style dirty (subtree included).
    pub const LATER_SIBLINGS_DIRTY: Self = Self(1 << 7);
    /// An attribute of this (connected) element changed since the last layout (set with
    /// `LAYOUT_DIRTY`, so layout can tell attribute changes from child changes).
    pub const ATTRIBUTES_DIRTY: Self = Self(1 << 8);
    /// The node's (flat tree) children changed since the last layout: nodes were inserted or
    /// removed, a shadow root attached or a slot's assignment changed (set with
    /// `LAYOUT_DIRTY`, so layout can tell child list changes from style changes).
    pub const CHILDREN_DIRTY: Self = Self(1 << 9);
    /// The node was linked into a parent at some point (linking it again moves it; see
    /// [`crate::Dom::order_version`]).
    pub const EVER_LINKED: Self = Self(1 << 10);
    /// The node is below a document (not across a shadow root), so its root is its owner.
    pub const IN_DOCUMENT: Self = Self(1 << 11);
    /// The node is below a shadow root.
    pub const IN_SHADOW_TREE: Self = Self(1 << 12);

    /// Whether every bit of `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether any bit of `other` is set.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub(crate) const fn set(&mut self, other: Self, on: bool) {
        if on {
            self.0 |= other.0;
        } else {
            self.0 &= !other.0;
        }
    }
}

/// A node in the arena: its data, its tree links and its node document.
#[derive(Debug, Clone)]
pub struct Node {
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
    /// The node document (a document is its own).
    pub owner: NodeId,
    /// Flag bits.
    pub flags: NodeFlags,
    /// The data.
    pub data: NodeData,
}

impl Node {
    /// The `nodeType`.
    #[must_use]
    pub const fn node_type(&self) -> NodeType {
        match self.data {
            NodeData::Document(_) => NodeType::Document,
            NodeData::Doctype(_) => NodeType::DocumentType,
            NodeData::Fragment { .. } | NodeData::ShadowRoot(_) => NodeType::DocumentFragment,
            NodeData::Element(_) => NodeType::Element,
            NodeData::Text(_) => NodeType::Text,
            NodeData::CData(_) => NodeType::CDataSection,
            NodeData::Comment(_) => NodeType::Comment,
            NodeData::ProcessingInstruction { .. } => NodeType::ProcessingInstruction,
        }
    }

    /// The element data, if this is an element.
    #[must_use]
    pub fn element(&self) -> Option<&ElementData> {
        match &self.data {
            NodeData::Element(data) => Some(data),
            _ => None,
        }
    }

    pub(crate) fn element_mut(&mut self) -> Option<&mut ElementData> {
        match &mut self.data {
            NodeData::Element(data) => Some(data),
            _ => None,
        }
    }

    /// The character data of a text, CDATA, comment or processing instruction node.
    #[must_use]
    pub fn character_data(&self) -> Option<&str> {
        match &self.data {
            NodeData::Text(text) | NodeData::CData(text) | NodeData::Comment(text) => Some(text),
            NodeData::ProcessingInstruction { data, .. } => Some(data),
            _ => None,
        }
    }

    pub(crate) const fn character_data_mut(&mut self) -> Option<&mut String> {
        match &mut self.data {
            NodeData::Text(text) | NodeData::CData(text) | NodeData::Comment(text) => Some(text),
            NodeData::ProcessingInstruction { data, .. } => Some(data),
            _ => None,
        }
    }

    /// Whether this is a text node (CDATA sections are text nodes too).
    #[must_use]
    pub const fn is_text(&self) -> bool {
        matches!(self.data, NodeData::Text(_) | NodeData::CData(_))
    }

    /// Whether this is an exclusive text node (not a CDATA section).
    #[must_use]
    pub const fn is_exclusive_text(&self) -> bool {
        matches!(self.data, NodeData::Text(_))
    }

    /// Whether this is an element.
    #[must_use]
    pub const fn is_element(&self) -> bool {
        matches!(self.data, NodeData::Element(_))
    }

    /// Whether this is a document.
    #[must_use]
    pub const fn is_document(&self) -> bool {
        matches!(self.data, NodeData::Document(_))
    }

    /// Whether this is a shadow root.
    #[must_use]
    pub const fn is_shadow_root(&self) -> bool {
        matches!(self.data, NodeData::ShadowRoot(_))
    }

    /// Whether this is a document fragment (including shadow roots).
    #[must_use]
    pub const fn is_fragment(&self) -> bool {
        matches!(
            self.data,
            NodeData::Fragment { .. } | NodeData::ShadowRoot(_)
        )
    }
}

/// The number of UTF-16 code units in `text` (the DOM's string length).
#[must_use]
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// The byte offset of UTF-16 offset `offset` in `text`, or `None` past the end. An offset
/// inside a surrogate pair rounds down to the character's start (Rust strings cannot hold
/// lone surrogates).
#[must_use]
pub fn utf16_to_byte(text: &str, offset: usize) -> Option<usize> {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        if units >= offset {
            return Some(index);
        }
        units += ch.len_utf16();
        if units > offset {
            return Some(index);
        }
    }
    (units >= offset).then_some(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_id_bits_round_trip() {
        let id = NodeId::new(7, NonZeroU32::new(3).unwrap());
        assert_eq!(NodeId::from_bits(id.to_bits()), Some(id));
        assert_eq!(NodeId::from_bits(7), None);
        assert_eq!(id.index(), 7);
        assert_eq!(id.generation(), 3);
    }

    #[test]
    fn interner_dedups() {
        let mut atoms = Interner::default();
        let a = atoms.intern("div");
        assert_eq!(atoms.intern("div"), a);
        assert_ne!(atoms.intern("span"), a);
        assert_eq!(atoms.resolve(a), "div");
        assert_eq!(atoms.get("p"), None);
    }

    #[test]
    fn utf16_offsets() {
        assert_eq!(utf16_len("a😀b"), 4);
        assert_eq!(utf16_to_byte("a😀b", 0), Some(0));
        assert_eq!(utf16_to_byte("a😀b", 1), Some(1));
        assert_eq!(utf16_to_byte("a😀b", 2), Some(1));
        assert_eq!(utf16_to_byte("a😀b", 3), Some(5));
        assert_eq!(utf16_to_byte("a😀b", 4), Some(6));
        assert_eq!(utf16_to_byte("a😀b", 5), None);
    }

    #[test]
    fn namespaces_round_trip() {
        let mut atoms = Interner::default();
        for url in [
            "", HTML_NS, SVG_NS, MATHML_NS, XLINK_NS, XML_NS, XMLNS_NS, "urn:x",
        ] {
            let ns = Ns::from_url(url, &mut atoms);
            assert_eq!(ns.url(&atoms), url);
            assert_eq!(Ns::lookup_url(url, &atoms), Some(ns));
        }
    }
}
