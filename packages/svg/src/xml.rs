//! A small, bounded XML 1.0 parser with namespaces, written for SVG documents.
//!
//! It reads elements, attributes, character data, CDATA sections, character and entity
//! references, comments, processing instructions and a `DOCTYPE` with an internal subset.
//! Internal general entities (`<!ENTITY name "value">`) are expanded, including entities
//! whose replacement text contains markup; external entities, parameter entities and
//! validation are ignored. Namespaces are resolved per *Namespaces in XML 1.0*.
//!
//! Every resource is bounded by [`XmlLimits`] (node count, nesting depth and entity
//! expansion size), so hostile input such as "billion laughs" fails with an error instead
//! of exhausting memory. The parser never panics.

use std::collections::BTreeMap;
use std::fmt;

/// The XML namespace (`xml:` prefix).
pub const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";
/// The namespace of `xmlns` attributes.
pub const XMLNS_NAMESPACE: &str = "http://www.w3.org/2000/xmlns/";

/// Resource bounds for parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XmlLimits {
    /// Most nodes (elements plus text runs) in the document.
    pub max_nodes: usize,
    /// Deepest element nesting.
    pub max_depth: usize,
    /// Most bytes produced by entity expansion in total.
    pub max_entity_bytes: usize,
}

impl Default for XmlLimits {
    fn default() -> Self {
        Self {
            max_nodes: 1_000_000,
            max_depth: 256,
            max_entity_bytes: 4 << 20,
        }
    }
}

/// A parse error with its location in the source (1-based line and column).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlError {
    /// What went wrong.
    pub message: String,
    /// Line of the error.
    pub line: u32,
    /// Column of the error (in characters).
    pub column: u32,
}

impl fmt::Display for XmlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}:{}", self.message, self.line, self.column)
    }
}

impl std::error::Error for XmlError {}

/// An attribute with its resolved namespace (empty for no namespace).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribute {
    /// Namespace URL, empty for none.
    pub namespace: String,
    /// Local name.
    pub local: String,
    /// Normalized value with references expanded.
    pub value: String,
}

/// An element with its resolved namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// Namespace URL, empty for none.
    pub namespace: String,
    /// Local name.
    pub local: String,
    /// Attributes in document order (namespace declarations excluded).
    pub attributes: Vec<Attribute>,
}

impl Element {
    /// The value of the attribute `local` in `namespace` (empty for none).
    #[must_use]
    pub fn attribute(&self, namespace: &str, local: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|a| a.namespace == namespace && a.local == local)
            .map(|a| a.value.as_str())
    }
}

/// What a node holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind {
    /// An element.
    Element(Element),
    /// Character data (adjacent text and CDATA are merged).
    Text(String),
}

/// One node of the document arena.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// The parent element, `None` for the root element.
    pub parent: Option<usize>,
    /// Child node indices in order.
    pub children: Vec<usize>,
    /// The node's content.
    pub kind: NodeKind,
}

/// A parsed document: an arena whose node 0 is the root element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    /// All nodes; index 0 is the root element.
    pub nodes: Vec<Node>,
}

impl Document {
    /// The root element's index (always 0).
    #[must_use]
    pub const fn root(&self) -> usize {
        0
    }

    /// The element at `index`, if it is one.
    #[must_use]
    pub fn element(&self, index: usize) -> Option<&Element> {
        match &self.nodes.get(index)?.kind {
            NodeKind::Element(e) => Some(e),
            NodeKind::Text(_) => None,
        }
    }
}

/// Parse `text` as an XML document.
///
/// # Errors
///
/// Returns an [`XmlError`] when the document is not well-formed, uses an undeclared
/// namespace prefix or exceeds `limits`.
pub fn parse(text: &str, limits: &XmlLimits) -> Result<Document, XmlError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut builder = Builder {
        source: text,
        nodes: Vec::new(),
        entities: BTreeMap::new(),
        namespaces: vec![vec![
            ("xml".to_owned(), XML_NAMESPACE.to_owned()),
            ("xmlns".to_owned(), XMLNS_NAMESPACE.to_owned()),
        ]],
        limits: *limits,
        expanded: 0,
    };
    let mut cur = Cursor::new(text, 0);
    builder.prolog(&mut cur)?;
    if !cur.starts_with("<") {
        return Err(builder.error(&cur, "expected a root element"));
    }
    builder.element(&mut cur, None, 0, 0)?;
    builder.misc(&mut cur)?;
    if !cur.at_end() {
        return Err(builder.error(&cur, "content after the root element"));
    }
    Ok(Document {
        nodes: builder.nodes,
    })
}

/// Decode document bytes: UTF-8 (with or without a BOM) or UTF-16 with a BOM.
///
/// # Errors
///
/// Returns an error for invalid UTF-8 or UTF-16.
pub fn decode(bytes: &[u8]) -> Result<String, XmlError> {
    let err = |m: &str| XmlError {
        message: m.to_owned(),
        line: 1,
        column: 1,
    };
    let utf16 = |data: &[u8], le: bool| -> Result<String, XmlError> {
        let units: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes(*c)
                } else {
                    u16::from_be_bytes(*c)
                }
            })
            .collect();
        String::from_utf16(&units).map_err(|_| err("invalid UTF-16"))
    };
    if let Some(rest) = bytes.strip_prefix(&[0xff, 0xfe]) {
        return utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xfe, 0xff]) {
        return utf16(rest, false);
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    String::from_utf8(bytes.to_vec()).map_err(|_| err("invalid UTF-8"))
}

#[derive(Clone)]
struct Cursor<'a> {
    s: &'a str,
    pos: usize,
    /// Offset of `s` within the top-level source, for error locations; `usize::MAX` when
    /// `s` is entity replacement text.
    base: usize,
}

impl<'a> Cursor<'a> {
    const fn new(s: &'a str, base: usize) -> Self {
        Self { s, pos: 0, base }
    }

    const fn at_end(&self) -> bool {
        self.pos >= self.s.len()
    }

    fn rest(&self) -> &'a str {
        self.s.get(self.pos..).unwrap_or("")
    }

    fn starts_with(&self, p: &str) -> bool {
        self.rest().starts_with(p)
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, p: &str) -> bool {
        if self.starts_with(p) {
            self.pos += p.len();
            true
        } else {
            false
        }
    }

    fn skip_ws(&mut self) -> bool {
        let start = self.pos;
        while let Some(c) = self.peek() {
            if matches!(c, ' ' | '\t' | '\r' | '\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
        self.pos > start
    }

    /// Advance past `end`, returning the text before it.
    fn until(&mut self, end: &str) -> Option<&'a str> {
        let rest = self.rest();
        let i = rest.find(end)?;
        self.pos += i + end.len();
        rest.get(..i)
    }

    fn name(&mut self) -> Option<&'a str> {
        let rest = self.rest();
        let mut len = 0;
        for (i, c) in rest.char_indices() {
            let ok = if i == 0 {
                is_name_start(c)
            } else {
                is_name_char(c)
            };
            if !ok {
                break;
            }
            len = i + c.len_utf8();
        }
        if len == 0 {
            return None;
        }
        self.pos += len;
        rest.get(..len)
    }
}

const fn is_name_start(c: char) -> bool {
    matches!(c, ':' | 'A'..='Z' | '_' | 'a'..='z' | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}'
        | '\u{F8}'..='\u{2FF}' | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}'
        | '\u{200C}'..='\u{200D}' | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}'
        | '\u{3001}'..='\u{D7FF}' | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}'
        | '\u{10000}'..='\u{EFFFF}')
}

const fn is_name_char(c: char) -> bool {
    is_name_start(c)
        || matches!(c, '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}')
}

struct RawAttr<'a> {
    prefix: Option<&'a str>,
    local: &'a str,
    value: String,
}

struct Builder<'s> {
    source: &'s str,
    nodes: Vec<Node>,
    entities: BTreeMap<String, String>,
    namespaces: Vec<Vec<(String, String)>>,
    limits: XmlLimits,
    expanded: usize,
}

/// Deepest entity-within-entity expansion.
const MAX_ENTITY_DEPTH: usize = 16;

impl Builder<'_> {
    fn error(&self, cur: &Cursor<'_>, message: &str) -> XmlError {
        let offset = if cur.base == usize::MAX {
            0
        } else {
            cur.base + cur.pos
        };
        let before = self
            .source
            .get(..offset.min(self.source.len()))
            .unwrap_or("");
        let line = before.matches('\n').count() + 1;
        let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        XmlError {
            message: message.to_owned(),
            line: u32::try_from(line).unwrap_or(u32::MAX),
            column: u32::try_from(column).unwrap_or(u32::MAX),
        }
    }

    fn prolog(&mut self, cur: &mut Cursor<'_>) -> Result<(), XmlError> {
        if cur.starts_with("<?xml") && cur.until("?>").is_none() {
            return Err(self.error(cur, "unterminated XML declaration"));
        }
        loop {
            cur.skip_ws();
            if cur.starts_with("<!--") {
                self.comment(cur)?;
            } else if cur.starts_with("<?") {
                self.pi(cur)?;
            } else if cur.starts_with("<!DOCTYPE") {
                self.doctype(cur)?;
            } else {
                return Ok(());
            }
        }
    }

    fn misc(&self, cur: &mut Cursor<'_>) -> Result<(), XmlError> {
        loop {
            cur.skip_ws();
            if cur.starts_with("<!--") {
                self.comment(cur)?;
            } else if cur.starts_with("<?") {
                self.pi(cur)?;
            } else {
                return Ok(());
            }
        }
    }

    fn comment(&self, cur: &mut Cursor<'_>) -> Result<(), XmlError> {
        cur.eat("<!--");
        cur.until("-->")
            .map(|_| ())
            .ok_or_else(|| self.error(cur, "unterminated comment"))
    }

    fn pi(&self, cur: &mut Cursor<'_>) -> Result<(), XmlError> {
        cur.eat("<?");
        cur.until("?>")
            .map(|_| ())
            .ok_or_else(|| self.error(cur, "unterminated processing instruction"))
    }

    fn doctype(&mut self, cur: &mut Cursor<'_>) -> Result<(), XmlError> {
        cur.eat("<!DOCTYPE");
        loop {
            match cur.peek() {
                None => return Err(self.error(cur, "unterminated DOCTYPE")),
                Some('>') => {
                    cur.bump();
                    return Ok(());
                }
                Some('[') => {
                    cur.bump();
                    self.internal_subset(cur)?;
                }
                Some(q @ ('"' | '\'')) => {
                    cur.bump();
                    let mut buf = [0u8; 4];
                    if cur.until(q.encode_utf8(&mut buf)).is_none() {
                        return Err(self.error(cur, "unterminated DOCTYPE literal"));
                    }
                }
                Some(_) => {
                    cur.bump();
                }
            }
        }
    }

    fn internal_subset(&mut self, cur: &mut Cursor<'_>) -> Result<(), XmlError> {
        loop {
            cur.skip_ws();
            if cur.eat("]") {
                return Ok(());
            }
            if cur.at_end() {
                return Err(self.error(cur, "unterminated DOCTYPE internal subset"));
            }
            if cur.starts_with("<!--") {
                self.comment(cur)?;
            } else if cur.starts_with("<?") {
                self.pi(cur)?;
            } else if cur.eat("<!ENTITY") {
                self.entity_decl(cur)?;
            } else if cur.eat("<!") {
                // ELEMENT, ATTLIST, NOTATION: skip to the closing '>' outside literals.
                self.skip_decl(cur)?;
            } else if cur.eat("%") {
                if cur.until(";").is_none() {
                    return Err(self.error(cur, "bad parameter entity reference"));
                }
            } else {
                return Err(self.error(cur, "unexpected content in DOCTYPE"));
            }
        }
    }

    fn skip_decl(&self, cur: &mut Cursor<'_>) -> Result<(), XmlError> {
        loop {
            match cur.bump() {
                None => return Err(self.error(cur, "unterminated declaration")),
                Some('>') => return Ok(()),
                Some(q @ ('"' | '\'')) => {
                    let mut buf = [0u8; 4];
                    if cur.until(q.encode_utf8(&mut buf)).is_none() {
                        return Err(self.error(cur, "unterminated literal"));
                    }
                }
                Some(_) => {}
            }
        }
    }

    fn entity_decl(&mut self, cur: &mut Cursor<'_>) -> Result<(), XmlError> {
        cur.skip_ws();
        let parameter = cur.eat("%");
        cur.skip_ws();
        let Some(name) = cur.name() else {
            return Err(self.error(cur, "expected an entity name"));
        };
        let name = name.to_owned();
        cur.skip_ws();
        let value = match cur.peek() {
            Some(q @ ('"' | '\'')) => {
                cur.bump();
                let mut buf = [0u8; 4];
                let Some(raw) = cur.until(q.encode_utf8(&mut buf)) else {
                    return Err(self.error(cur, "unterminated entity value"));
                };
                Some(self.expand_char_refs(raw, cur)?)
            }
            _ => None,
        };
        self.skip_decl(cur)?;
        if !parameter && let Some(value) = value {
            // The first declaration binds (XML 1.0 §4.2).
            self.entities.entry(name).or_insert(value);
        }
        Ok(())
    }

    /// Expand character references only (entity values keep general entity references).
    fn expand_char_refs(&self, raw: &str, cur: &Cursor<'_>) -> Result<String, XmlError> {
        let mut out = String::with_capacity(raw.len());
        let mut rest = raw;
        while let Some(i) = rest.find("&#") {
            out.push_str(&rest[..i]);
            let after = &rest[i + 2..];
            let Some(end) = after.find(';') else {
                return Err(self.error(cur, "bad character reference"));
            };
            let ch = char_ref(&after[..end])
                .ok_or_else(|| self.error(cur, "bad character reference"))?;
            out.push(ch);
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    fn push_node(
        &mut self,
        cur: &Cursor<'_>,
        parent: Option<usize>,
        kind: NodeKind,
    ) -> Result<usize, XmlError> {
        if self.nodes.len() >= self.limits.max_nodes {
            return Err(self.error(cur, "too many nodes"));
        }
        let index = self.nodes.len();
        self.nodes.push(Node {
            parent,
            children: Vec::new(),
            kind,
        });
        if let Some(p) = parent {
            self.nodes[p].children.push(index);
        }
        Ok(index)
    }

    fn resolve_prefix(&self, prefix: Option<&str>) -> Option<String> {
        let key = prefix.unwrap_or("");
        for scope in self.namespaces.iter().rev() {
            if let Some((_, uri)) = scope.iter().rev().find(|(p, _)| p == key) {
                return Some(uri.clone());
            }
        }
        // The default namespace is "no namespace" unless declared.
        prefix.is_none().then(String::new)
    }

    #[allow(clippy::too_many_lines)] // One linear pipeline; splitting it obscures the data flow.
    fn element(
        &mut self,
        cur: &mut Cursor<'_>,
        parent: Option<usize>,
        depth: usize,
        entity_depth: usize,
    ) -> Result<(), XmlError> {
        if depth >= self.limits.max_depth {
            return Err(self.error(cur, "elements nested too deeply"));
        }
        cur.eat("<");
        let Some(qname) = cur.name() else {
            return Err(self.error(cur, "expected an element name"));
        };
        let mut raw_attrs: Vec<RawAttr<'_>> = Vec::new();
        let mut scope: Vec<(String, String)> = Vec::new();
        let empty;
        loop {
            let had_ws = cur.skip_ws();
            if cur.eat("/>") {
                empty = true;
                break;
            }
            if cur.eat(">") {
                empty = false;
                break;
            }
            if !had_ws {
                return Err(self.error(cur, "expected whitespace before an attribute"));
            }
            let Some(name) = cur.name() else {
                return Err(self.error(cur, "expected an attribute name"));
            };
            cur.skip_ws();
            if !cur.eat("=") {
                return Err(self.error(cur, "expected '=' after an attribute name"));
            }
            cur.skip_ws();
            let Some(q @ ('"' | '\'')) = cur.bump() else {
                return Err(self.error(cur, "expected a quoted attribute value"));
            };
            let mut buf = [0u8; 4];
            let Some(raw) = cur.until(q.encode_utf8(&mut buf)) else {
                return Err(self.error(cur, "unterminated attribute value"));
            };
            if raw.contains('<') {
                return Err(self.error(cur, "'<' in an attribute value"));
            }
            let value = self.attr_value(raw, cur, 0)?;
            let (prefix, local) = split_qname(name);
            if prefix.is_none() && local == "xmlns" {
                scope.push((String::new(), value));
            } else if prefix == Some("xmlns") {
                scope.push((local.to_owned(), value));
            } else {
                if raw_attrs
                    .iter()
                    .any(|a| a.prefix == prefix && a.local == local)
                {
                    return Err(self.error(cur, "duplicate attribute"));
                }
                raw_attrs.push(RawAttr {
                    prefix,
                    local,
                    value,
                });
            }
        }
        self.namespaces.push(scope);
        let (prefix, local) = split_qname(qname);
        let Some(namespace) = self.resolve_prefix(prefix) else {
            return Err(self.error(cur, "undeclared namespace prefix"));
        };
        let mut attributes = Vec::with_capacity(raw_attrs.len());
        for a in raw_attrs {
            let namespace = match a.prefix {
                None => String::new(),
                Some(p) => self
                    .resolve_prefix(Some(p))
                    .ok_or_else(|| self.error(cur, "undeclared attribute namespace prefix"))?,
            };
            attributes.push(Attribute {
                namespace,
                local: a.local.to_owned(),
                value: a.value,
            });
        }
        let index = self.push_node(
            cur,
            parent,
            NodeKind::Element(Element {
                namespace,
                local: local.to_owned(),
                attributes,
            }),
        )?;
        if !empty {
            self.content(cur, index, depth + 1, entity_depth)?;
            if !cur.eat("</") {
                return Err(self.error(cur, "unclosed element"));
            }
            let Some(end) = cur.name() else {
                return Err(self.error(cur, "expected a closing tag name"));
            };
            if end != qname {
                return Err(self.error(cur, "mismatched closing tag"));
            }
            cur.skip_ws();
            if !cur.eat(">") {
                return Err(self.error(cur, "expected '>'"));
            }
        }
        self.namespaces.pop();
        Ok(())
    }

    fn push_text(&mut self, cur: &Cursor<'_>, parent: usize, text: &str) -> Result<(), XmlError> {
        if text.is_empty() {
            return Ok(());
        }
        if let Some(&last) = self.nodes[parent].children.last()
            && let NodeKind::Text(existing) = &mut self.nodes[last].kind
        {
            existing.push_str(text);
            return Ok(());
        }
        self.push_node(cur, Some(parent), NodeKind::Text(text.to_owned()))?;
        Ok(())
    }

    /// Element content up to (not including) the closing tag, or to the end of `cur` for
    /// entity replacement text.
    fn content(
        &mut self,
        cur: &mut Cursor<'_>,
        parent: usize,
        depth: usize,
        entity_depth: usize,
    ) -> Result<(), XmlError> {
        let mut text = String::new();
        loop {
            let rest = cur.rest();
            let stop = rest.find(['<', '&']).unwrap_or(rest.len());
            text.push_str(&rest[..stop]);
            cur.pos += stop;
            if cur.at_end() {
                self.push_text(cur, parent, &normalize_newlines(&text))?;
                return Ok(());
            }
            if cur.starts_with("</") {
                self.push_text(cur, parent, &normalize_newlines(&text))?;
                return Ok(());
            }
            if cur.starts_with("<![CDATA[") {
                cur.eat("<![CDATA[");
                let Some(data) = cur.until("]]>") else {
                    return Err(self.error(cur, "unterminated CDATA section"));
                };
                text.push_str(data);
            } else if cur.starts_with("<!--") {
                self.comment(cur)?;
            } else if cur.starts_with("<?") {
                self.pi(cur)?;
            } else if cur.starts_with("<") {
                self.push_text(cur, parent, &normalize_newlines(&text))?;
                text.clear();
                self.element(cur, Some(parent), depth, entity_depth)?;
            } else {
                // A reference.
                cur.eat("&");
                let Some(name) = cur.until(";") else {
                    return Err(self.error(cur, "unterminated reference"));
                };
                if let Some(num) = name.strip_prefix('#') {
                    let ch =
                        char_ref(num).ok_or_else(|| self.error(cur, "bad character reference"))?;
                    text.push(ch);
                } else if let Some(ch) = predefined(name) {
                    text.push(ch);
                } else if let Some(value) = self.entities.get(name).cloned() {
                    self.charge(cur, value.len())?;
                    if entity_depth >= MAX_ENTITY_DEPTH {
                        return Err(self.error(cur, "entities nested too deeply"));
                    }
                    if value.contains(['<', '&']) {
                        self.push_text(cur, parent, &normalize_newlines(&text))?;
                        text.clear();
                        let mut sub = Cursor::new(&value, usize::MAX);
                        self.content(&mut sub, parent, depth, entity_depth + 1)?;
                        if !sub.at_end() {
                            return Err(self.error(cur, "unbalanced markup in an entity"));
                        }
                    } else {
                        text.push_str(&value);
                    }
                } else {
                    return Err(self.error(cur, "undefined entity"));
                }
            }
        }
    }

    fn charge(&mut self, cur: &Cursor<'_>, bytes: usize) -> Result<(), XmlError> {
        self.expanded = self.expanded.saturating_add(bytes);
        if self.expanded > self.limits.max_entity_bytes {
            return Err(self.error(cur, "entity expansion limit exceeded"));
        }
        Ok(())
    }

    /// Attribute value normalization (XML 1.0 §3.3.3) for CDATA attributes.
    fn attr_value(
        &mut self,
        raw: &str,
        cur: &Cursor<'_>,
        entity_depth: usize,
    ) -> Result<String, XmlError> {
        let mut out = String::with_capacity(raw.len());
        let mut rest = raw;
        loop {
            let stop = rest.find('&').unwrap_or(rest.len());
            for c in rest[..stop].chars() {
                out.push(if matches!(c, '\t' | '\n' | '\r') {
                    ' '
                } else {
                    c
                });
            }
            rest = &rest[stop..];
            if rest.is_empty() {
                return Ok(out);
            }
            let Some(end) = rest.find(';') else {
                return Err(self.error(cur, "unterminated reference in an attribute"));
            };
            let name = &rest[1..end];
            rest = &rest[end + 1..];
            if let Some(num) = name.strip_prefix('#') {
                out.push(char_ref(num).ok_or_else(|| self.error(cur, "bad character reference"))?);
            } else if let Some(ch) = predefined(name) {
                out.push(ch);
            } else if let Some(value) = self.entities.get(name).cloned() {
                self.charge(cur, value.len())?;
                if entity_depth >= MAX_ENTITY_DEPTH || value.contains('<') {
                    return Err(self.error(cur, "bad entity in an attribute"));
                }
                let expanded = self.attr_value(&value, cur, entity_depth + 1)?;
                out.push_str(&expanded);
            } else {
                return Err(self.error(cur, "undefined entity"));
            }
        }
    }
}

fn split_qname(name: &str) -> (Option<&str>, &str) {
    match name.split_once(':') {
        Some((p, l)) if !p.is_empty() && !l.is_empty() => (Some(p), l),
        _ => (None, name),
    }
}

fn normalize_newlines(text: &str) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.to_owned()
    }
}

fn predefined(name: &str) -> Option<char> {
    Some(match name {
        "lt" => '<',
        "gt" => '>',
        "amp" => '&',
        "apos" => '\'',
        "quot" => '"',
        _ => return None,
    })
}

fn char_ref(num: &str) -> Option<char> {
    let code = if let Some(hex) = num.strip_prefix('x') {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        num.parse::<u32>().ok()?
    };
    char::from_u32(code).filter(|&c| c != '\0')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Document, XmlError> {
        parse(s, &XmlLimits::default())
    }

    #[test]
    fn parses_namespaces_attributes_and_text() {
        let doc = p(r##"<?xml version="1.0"?><!-- c --><svg xmlns="http://www.w3.org/2000/svg" xmlns:xl="http://www.w3.org/1999/xlink" width="1"><use xl:href="#a"/>x &amp; &#65;<![CDATA[<b>]]></svg>"##).unwrap();
        let root = doc.element(0).unwrap();
        assert_eq!(root.namespace, "http://www.w3.org/2000/svg");
        assert_eq!(root.attribute("", "width"), Some("1"));
        let use_el = doc.element(1).unwrap();
        assert_eq!(
            use_el.attribute("http://www.w3.org/1999/xlink", "href"),
            Some("#a")
        );
        assert_eq!(doc.nodes[2].kind, NodeKind::Text("x & A<b>".into()));
    }

    #[test]
    fn expands_internal_entities_with_markup() {
        let doc = p(r#"<!DOCTYPE svg [ <!ENTITY r "<rect width='5'/>"> <!ENTITY c "red"> ]><svg fill="&c;">&r;</svg>"#).unwrap();
        assert_eq!(doc.element(0).unwrap().attribute("", "fill"), Some("red"));
        assert_eq!(doc.element(1).unwrap().local, "rect");
    }

    #[test]
    fn rejects_malformed_and_hostile_input() {
        assert!(p("<svg>").is_err());
        assert!(p("<svg></g>").is_err());
        assert!(p("<a:svg/>").is_err());
        assert!(p("<svg a='1' a='2'/>").is_err());
        assert!(p("").is_err());
        let lol = r#"<!DOCTYPE l [<!ENTITY a "aaaaaaaaaaaaaaaaaaaa"><!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;"><!ENTITY c "&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;"><!ENTITY d "&c;&c;&c;&c;&c;&c;&c;&c;&c;&c;"><!ENTITY e "&d;&d;&d;&d;&d;&d;&d;&d;&d;&d;"><!ENTITY f "&e;&e;&e;&e;&e;&e;&e;&e;&e;&e;"><!ENTITY g "&f;&f;&f;&f;&f;&f;&f;&f;&f;&f;">]><l>&g;</l>"#;
        let limits = XmlLimits {
            max_entity_bytes: 100_000,
            ..XmlLimits::default()
        };
        assert!(parse(lol, &limits).is_err());
        let deep = "<a>".repeat(5000) + &"</a>".repeat(5000);
        assert!(p(&deep).is_err());
    }

    #[test]
    fn decodes_utf16() {
        let text = "<svg/>";
        let mut bytes = vec![0xff, 0xfe];
        for u in text.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode(&bytes).unwrap(), text);
    }
}
