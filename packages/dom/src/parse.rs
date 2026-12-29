//! Parsing into and serializing from the DOM.
//!
//! Building the DOM with `bmux_html_parser` ([`DomSink`] implements its `TreeSink`), the HTML
//! serialization algorithm (natively, and through the parser's `SerializeTree`), `innerHTML` /
//! `outerHTML` / `insertAdjacentHTML` / `setHTMLUnsafe` / `getHTML`, declarative shadow roots,
//! and the `option` / `select` children-parsed steps that keep `selectedcontent` in sync.

use std::fmt::Write as _;

use bmux_html_parser::serialize::{SerializeNode, SerializeTree};
use bmux_html_parser::{
    Attribute as PAttribute, ElementFlags, ParseError, ParseOpts, ParseStatus, Parser,
    QualName as PQualName, TreeBuilderOpts, TreeSink,
};

use crate::dom::Dom;
use crate::error::{DomError, DomResult};
use crate::mutation::AdjacentPosition;
use crate::node::{Attr, NodeData, NodeFlags, NodeId, Ns, QualName, ShadowRootMode};
use crate::shadow::AttachShadowInit;
use crate::style::Invalidation;

/// A `TreeSink` building into a document of a [`Dom`].
#[derive(Debug)]
pub struct DomSink<'a> {
    dom: &'a mut Dom,
    document: NodeId,
    /// Parse errors, when collected.
    pub errors: Vec<ParseError>,
    collect_errors: bool,
}

impl<'a> DomSink<'a> {
    /// A sink building into `document`.
    pub const fn new(dom: &'a mut Dom, document: NodeId) -> Self {
        Self {
            dom,
            document,
            errors: Vec::new(),
            collect_errors: false,
        }
    }

    /// Keep parse errors in [`DomSink::errors`].
    #[must_use]
    pub const fn collect_errors(mut self, collect: bool) -> Self {
        self.collect_errors = collect;
        self
    }

    /// The DOM (a script engine mutates it while the parser is paused at a script).
    pub const fn dom(&mut self) -> &mut Dom {
        self.dom
    }

    /// The document being built.
    #[must_use]
    pub const fn document(&self) -> NodeId {
        self.document
    }

    fn convert_name(&mut self, name: &PQualName) -> QualName {
        QualName {
            ns: Ns::from_parser(name.ns),
            prefix: None,
            local: self.dom.intern(name.local.as_str()),
        }
    }

    fn convert_attr(&mut self, attr: &PAttribute) -> Attr {
        Attr {
            name: QualName {
                ns: Ns::from_parser(attr.name.ns),
                prefix: attr.name.prefix.map(|p| self.dom.intern(p)),
                local: self.dom.intern(&attr.name.local),
            },
            value: attr.value.clone(),
        }
    }

    /// The node that stands for each one the memory limit leaves out. It joins no tree, and
    /// nothing joins it.
    fn left_out(&mut self) -> NodeId {
        if let Some(node) = self.dom.left_out {
            return node;
        }
        let node = self
            .dom
            .alloc(Some(self.document), NodeData::Fragment { host: None });
        self.dom.left_out = Some(node);
        node
    }

    fn is_left_out(&self, node: NodeId) -> bool {
        self.dom.left_out == Some(node)
    }

    /// Try to turn a `<template shadowrootmode>` about to be inserted into `parent` into a
    /// declarative shadow root. Returns whether it did.
    fn try_declarative_shadow_root(&mut self, parent: NodeId, template: NodeId) -> bool {
        let dom = &mut *self.dom;
        if !dom.is_html_atom(template, dom.known.template) || !dom.node(parent).is_element() {
            return false;
        }
        let mode = match dom
            .attr(template, "shadowrootmode")
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("open") => ShadowRootMode::Open,
            Some("closed") => ShadowRootMode::Closed,
            _ => return false,
        };
        let allowed = dom
            .document_data(self.document)
            .is_some_and(|d| d.allow_declarative_shadow_roots);
        // The topmost element of the stack of open elements (the html element) never hosts.
        let topmost = dom.parent(parent).is_none_or(|p| dom.node(p).is_document());
        if !allowed || topmost || dom.shadow_root(parent).is_some() {
            return false;
        }
        let init = AttachShadowInit {
            mode,
            clonable: dom.has_attr(template, "shadowrootclonable"),
            serializable: dom.has_attr(template, "shadowrootserializable"),
            delegates_focus: dom.has_attr(template, "shadowrootdelegatesfocus"),
            slot_assignment: crate::node::SlotAssignmentMode::Named,
        };
        let Ok(shadow) = dom.attach_shadow(parent, init) else {
            return false;
        };
        if let NodeData::ShadowRoot(data) = &mut dom.node_mut(shadow).data {
            data.declarative = true;
            data.available_to_element_internals = true;
        }
        let old_contents = dom.element_data(template).and_then(|d| d.template_contents);
        if let Some(data) = dom.element_data_mut(template) {
            data.template_contents = Some(shadow);
        }
        if let Some(old) = old_contents {
            let _ = dom.free(old);
        }
        true
    }
}

impl TreeSink for DomSink<'_> {
    type Handle = NodeId;

    fn document(&self) -> NodeId {
        self.document
    }

    fn create_element(
        &mut self,
        name: PQualName,
        attrs: Vec<PAttribute>,
        _: ElementFlags,
    ) -> NodeId {
        if self.dom.memory_full() {
            return self.left_out();
        }
        let name = self.convert_name(&name);
        let attrs = attrs.iter().map(|a| self.convert_attr(a)).collect();
        let element = self.dom.new_element(self.document, name, attrs);
        if self.dom.is_html_element(element, "script")
            && let Some(data) = self.dom.element_data_mut(element)
        {
            data.script.parser_inserted = true;
        }
        element
    }

    fn create_comment(&mut self, text: &str) -> NodeId {
        if self.dom.memory_full() {
            return self.left_out();
        }
        self.dom.create_comment(self.document, text)
    }

    fn create_processing_instruction(&mut self, target: &str, data: &str) -> NodeId {
        if self.dom.memory_full() {
            return self.left_out();
        }
        self.dom.alloc(
            Some(self.document),
            NodeData::ProcessingInstruction {
                target: target.to_string(),
                data: data.to_string(),
            },
        )
    }

    fn append_doctype(&mut self, name: &str, public_id: &str, system_id: &str) {
        let doctype = self
            .dom
            .new_doctype(self.document, name, public_id, system_id);
        self.dom.insert_node(doctype, self.document, None, false);
    }

    fn insert(&mut self, parent: &NodeId, before: Option<&NodeId>, child: &NodeId) {
        if self.is_left_out(*parent) || self.is_left_out(*child) {
            return;
        }
        if self.dom.node(*child).parent.is_none()
            && self.try_declarative_shadow_root(*parent, *child)
        {
            return;
        }
        self.dom
            .insert_node(*child, *parent, before.copied(), false);
    }

    fn insert_text(&mut self, parent: &NodeId, before: Option<&NodeId>, text: &str) {
        if self.dom.memory_full() || self.is_left_out(*parent) {
            return;
        }
        let prev = before.map_or_else(
            || self.dom.node(*parent).last_child,
            |b| self.dom.node(*b).prev_sibling,
        );
        if let Some(prev) = prev
            && matches!(self.dom.node(prev).data, NodeData::Text(_))
        {
            self.dom.append_data_internal(prev, text);
            return;
        }
        let node = self.dom.create_text(self.document, text);
        self.dom.insert_node(node, *parent, before.copied(), false);
    }

    fn parent(&self, node: &NodeId) -> Option<NodeId> {
        self.dom.node(*node).parent
    }

    fn same_node(&self, a: &NodeId, b: &NodeId) -> bool {
        a == b
    }

    fn template_contents(&self, template: &NodeId) -> NodeId {
        self.dom
            .element_data(*template)
            .and_then(|d| d.template_contents)
            .unwrap_or(*template)
    }

    fn add_attributes_if_missing(&mut self, element: &NodeId, attrs: Vec<PAttribute>) {
        if self.dom.memory_full() {
            return;
        }
        for attr in attrs {
            let attr = self.convert_attr(&attr);
            let present = self
                .dom
                .attributes(*element)
                .iter()
                .any(|a| a.name.ns == attr.name.ns && a.name.local == attr.name.local);
            if !present {
                self.dom.append_attribute(*element, attr);
            }
        }
    }

    fn remove_from_parent(&mut self, node: &NodeId) {
        self.dom.remove_node(*node, false);
    }

    fn reparent_children(&mut self, from: &NodeId, to: &NodeId) {
        if self.is_left_out(*to) {
            return;
        }
        while let Some(child) = self.dom.node(*from).first_child {
            self.dom.insert_node(child, *to, None, false);
        }
    }

    fn set_quirks_mode(&mut self, mode: bmux_html_parser::QuirksMode) {
        self.dom.set_quirks_mode(self.document, mode);
    }

    fn parse_error(&mut self, error: ParseError) {
        if self.collect_errors {
            self.errors.push(error);
        }
    }

    fn element_popped(&mut self, element: &NodeId) {
        let dom = &mut *self.dom;
        let known = dom.known;
        if dom.is_html_atom(*element, known.option) {
            dom.option_children_parsed(*element);
        } else if dom.is_html_atom(*element, known.select) && dom.has_attr(*element, "multiple") {
            dom.clone_options_into_selectedcontent(*element);
        }
    }

    fn associate_with_form(&mut self, element: &NodeId, form: &NodeId) {
        if let Some(data) = self.dom.element_data_mut(*element) {
            data.form_owner = Some(*form);
        }
    }

    fn mark_script_already_started(&mut self, script: &NodeId) {
        if let Some(data) = self.dom.element_data_mut(*script) {
            data.script.already_started = true;
        }
    }
}

/// The parser's `select` / `option` children-parsed steps.
impl Dom {
    fn selectedcontents(&self, select: NodeId) -> Vec<NodeId> {
        self.descendants(select)
            .filter(|&n| self.is_html_element(n, "selectedcontent"))
            .collect()
    }

    fn option_children_parsed(&mut self, option: NodeId) {
        let Some(select) = self.option_select(option) else {
            return;
        };
        if self.has_attr(select, "multiple") {
            return;
        }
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
            self.replace_all(None, target);
            let children: Vec<NodeId> = self.children(option).collect();
            for child in children {
                let copy = self.clone_for_selectedcontent(child);
                self.insert_node(copy, target, None, false);
            }
        }
    }

    fn clone_options_into_selectedcontent(&mut self, select: NodeId) {
        let options = self.select_options(select);
        for target in self.selectedcontents(select) {
            self.replace_all(None, target);
            for &option in &options {
                let copy = self.clone_for_selectedcontent(option);
                self.insert_node(copy, target, None, false);
            }
        }
    }

    /// Clone without template contents (as the parser's own arena does).
    fn clone_for_selectedcontent(&mut self, node: NodeId) -> NodeId {
        self.clone_node_into(node, None, true, None)
    }
}

/// What is left to serialize.
enum Serialize {
    /// A node with its subtree.
    Node(NodeId),
    /// A node and the siblings after it, with their subtrees.
    Siblings(NodeId),
    /// A node's shadow root and children.
    Children(NodeId),
    /// A node's children (or template contents).
    Content(NodeId),
    /// An element's end tag.
    EndTag(NodeId),
    /// The end of a shadow root's template.
    EndShadow,
}

/// Serialization options.
#[derive(Debug, Clone, Copy, Default)]
pub struct SerializeOptions<'a> {
    /// Scripting is enabled (`noscript` contents serialize literally).
    pub scripting_enabled: bool,
    /// Serialize shadow roots marked serializable (`getHTML({ serializableShadowRoots })`).
    pub serializable_shadow_roots: bool,
    /// Shadow roots to serialize regardless (`getHTML({ shadowRoots })`).
    pub shadow_roots: &'a [NodeId],
}

fn serializes_as_void(dom: &Dom, node: NodeId) -> bool {
    dom.is_html_namespace(node)
        && matches!(
            dom.local_name(node).unwrap_or(""),
            "area"
                | "base"
                | "br"
                | "col"
                | "embed"
                | "hr"
                | "img"
                | "input"
                | "link"
                | "meta"
                | "source"
                | "track"
                | "wbr"
                | "basefont"
                | "bgsound"
                | "frame"
                | "keygen"
                | "param"
        )
}

fn escape(text: &str, attribute: bool, out: &mut String) {
    let mut rest = text;
    while let Some(index) =
        rest.find(|c: char| matches!(c, '&' | '\u{A0}' | '<' | '>') || (attribute && c == '"'))
    {
        out.push_str(&rest[..index]);
        let ch = rest[index..].chars().next().unwrap_or('&');
        out.push_str(match ch {
            '&' => "&amp;",
            '\u{A0}' => "&nbsp;",
            '"' => "&quot;",
            '<' => "&lt;",
            _ => "&gt;",
        });
        rest = &rest[index + ch.len_utf8()..];
    }
    out.push_str(rest);
}

impl Dom {
    /// The HTML fragment serialization algorithm: `node`'s children (or template contents).
    #[must_use]
    pub fn serialize_children(&self, node: NodeId, options: SerializeOptions<'_>) -> String {
        let mut out = String::new();
        self.serialize_steps(vec![Serialize::Children(node)], options, &mut out);
        out
    }

    /// Serializes what `steps` say, the last first. (A list, not recursion: trees can be
    /// deeper than the stack.)
    fn serialize_steps(
        &self,
        mut steps: Vec<Serialize>,
        options: SerializeOptions<'_>,
        out: &mut String,
    ) {
        while let Some(step) = steps.pop() {
            match step {
                Serialize::Node(node) => self.serialize_start(node, options, &mut steps, out),
                Serialize::Siblings(node) => {
                    if let Some(next) = self.node(node).next_sibling {
                        steps.push(Serialize::Siblings(next));
                    }
                    self.serialize_start(node, options, &mut steps, out);
                }
                Serialize::Children(node) => {
                    self.serialize_shadow(node, options, &mut steps, out);
                }
                Serialize::Content(node) => {
                    let container = self
                        .element_data(node)
                        .and_then(|d| d.template_contents)
                        .filter(|_| self.is_html_element(node, "template"))
                        .unwrap_or(node);
                    steps.extend(self.node(container).first_child.map(Serialize::Siblings));
                }
                Serialize::EndTag(node) => {
                    out.push_str("</");
                    out.push_str(&self.serialized_tag(node));
                    out.push('>');
                }
                Serialize::EndShadow => out.push_str("</template>"),
            }
        }
    }

    /// The children of `node`: its shadow root first, where `options` ask for it.
    fn serialize_shadow(
        &self,
        node: NodeId,
        options: SerializeOptions<'_>,
        steps: &mut Vec<Serialize>,
        out: &mut String,
    ) {
        if self.node(node).is_element() && serializes_as_void(self, node) {
            return;
        }
        steps.push(Serialize::Content(node));
        if let Some(shadow) = self.shadow_root(node)
            && let Some(data) = self.shadow_data(shadow)
            && ((options.serializable_shadow_roots && data.serializable)
                || options.shadow_roots.contains(&shadow))
        {
            out.push_str("<template shadowrootmode=\"");
            out.push_str(match data.mode {
                ShadowRootMode::Open => "open",
                ShadowRootMode::Closed => "closed",
            });
            out.push('"');
            if data.delegates_focus {
                out.push_str(" shadowrootdelegatesfocus=\"\"");
            }
            if data.serializable {
                out.push_str(" shadowrootserializable=\"\"");
            }
            if data.clonable {
                out.push_str(" shadowrootclonable=\"\"");
            }
            out.push('>');
            steps.push(Serialize::EndShadow);
            steps.push(Serialize::Children(shadow));
        }
    }

    /// The name an element's tags take.
    fn serialized_tag(&self, node: NodeId) -> std::borrow::Cow<'_, str> {
        match self.element_data(node).map(|data| data.name) {
            Some(name) if matches!(name.ns, Ns::Html | Ns::Svg | Ns::MathMl) => {
                self.atom(name.local).into()
            }
            _ => self.qualified_name(node).unwrap_or_default().into(),
        }
    }

    /// `node` up to its children, which go to `steps` with its end tag.
    fn serialize_start(
        &self,
        node: NodeId,
        options: SerializeOptions<'_>,
        steps: &mut Vec<Serialize>,
        out: &mut String,
    ) {
        match &self.node(node).data {
            NodeData::Element(data) => {
                out.push('<');
                out.push_str(&self.serialized_tag(node));
                for attr in &data.attrs {
                    out.push(' ');
                    let local = self.atom(attr.name.local);
                    match attr.name.ns {
                        Ns::None => out.push_str(local),
                        Ns::Xml => {
                            out.push_str("xml:");
                            out.push_str(local);
                        }
                        Ns::Xmlns if local == "xmlns" => out.push_str("xmlns"),
                        Ns::Xmlns => {
                            out.push_str("xmlns:");
                            out.push_str(local);
                        }
                        Ns::XLink => {
                            out.push_str("xlink:");
                            out.push_str(local);
                        }
                        _ => out.push_str(&self.attr_qualified_name(attr)),
                    }
                    out.push_str("=\"");
                    escape(&attr.value, true, out);
                    out.push('"');
                }
                out.push('>');
                if serializes_as_void(self, node) {
                    return;
                }
                steps.push(Serialize::EndTag(node));
                steps.push(Serialize::Children(node));
            }
            NodeData::Text(text) | NodeData::CData(text) => {
                let literal = self.parent(node).is_some_and(|p| {
                    self.is_html_namespace(p)
                        && (matches!(
                            self.local_name(p).unwrap_or(""),
                            "style"
                                | "script"
                                | "xmp"
                                | "iframe"
                                | "noembed"
                                | "noframes"
                                | "plaintext"
                        ) || (options.scripting_enabled && self.is_html_element(p, "noscript")))
                });
                if literal {
                    out.push_str(text);
                } else {
                    escape(text, false, out);
                }
            }
            NodeData::Comment(text) => {
                out.push_str("<!--");
                out.push_str(text);
                out.push_str("-->");
            }
            NodeData::ProcessingInstruction { target, data } => {
                out.push_str("<?");
                out.push_str(target);
                out.push(' ');
                out.push_str(data);
                out.push_str("?>");
            }
            NodeData::Doctype(data) => {
                out.push_str("<!DOCTYPE ");
                out.push_str(&data.name);
                out.push('>');
            }
            NodeData::Document(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot(_) => {
                steps.extend(self.node(node).first_child.map(Serialize::Siblings));
            }
        }
    }

    /// `innerHTML` getter.
    #[must_use]
    pub fn inner_html(&self, node: NodeId) -> String {
        self.serialize_children(node, SerializeOptions::default())
    }

    /// `outerHTML` getter.
    #[must_use]
    pub fn outer_html(&self, node: NodeId) -> String {
        let mut out = String::new();
        let options = SerializeOptions::default();
        self.serialize_steps(vec![Serialize::Node(node)], options, &mut out);
        out
    }

    /// `getHTML(options)`.
    #[must_use]
    pub fn get_html(&self, node: NodeId, options: SerializeOptions<'_>) -> String {
        self.serialize_children(node, options)
    }

    // ----- Parsing ----------------------------------------------------------------------

    /// Parse a whole HTML document from bytes into a new document of this arena.
    pub fn parse_html_document(&mut self, bytes: &[u8], opts: ParseOpts) -> NodeId {
        self.parse_into_new_document(opts, true, |parser| parser.feed(bytes))
    }

    /// Parse a whole HTML document from text into a new document of this arena, as
    /// `DOMParser` does. Scripts do not run, and `noscript` holds markup.
    pub fn parse_html_text(&mut self, markup: &str, declarative_shadow_roots: bool) -> NodeId {
        let opts = ParseOpts {
            tree_builder: TreeBuilderOpts {
                scripting_enabled: false,
                ..TreeBuilderOpts::default()
            },
            ..ParseOpts::default()
        };
        let document = self.parse_into_new_document(opts, declarative_shadow_roots, |parser| {
            parser.feed_str(markup)
        });
        self.mark_scripts_started(document);
        document
    }

    fn parse_into_new_document(
        &mut self,
        opts: ParseOpts,
        declarative_shadow_roots: bool,
        feed: impl FnOnce(&mut Parser<DomSink<'_>>) -> ParseStatus<NodeId>,
    ) -> NodeId {
        let document = self.create_document(true);
        if let Some(d) = self.document_data_mut(document) {
            d.allow_declarative_shadow_roots = declarative_shadow_roots;
        }
        let mut parser = Parser::new(DomSink::new(self, document), opts);
        let mut status = feed(&mut parser);
        loop {
            status = match status {
                ParseStatus::Script(_) => parser.resume(),
                ParseStatus::NeedInput => parser.finish(),
                ParseStatus::Done => break,
            };
        }
        document
    }

    /// A new arena whose main document is parsed from `bytes` (scripts are not run).
    #[must_use]
    pub fn parse_html(bytes: &[u8], opts: ParseOpts) -> Self {
        let mut dom = Self::new();
        let document = dom.document();
        let mut parser = Parser::new(DomSink::new(&mut dom, document), opts);
        let mut status = parser.feed(bytes);
        loop {
            status = match status {
                ParseStatus::Script(_) => parser.resume(),
                ParseStatus::NeedInput => parser.finish(),
                ParseStatus::Done => break,
            };
        }
        dom
    }

    /// The HTML fragment parsing algorithm: parse `markup` in the context of element
    /// `context`, returning a new fragment (in the context's node document) holding the
    /// result.
    pub fn parse_fragment(
        &mut self,
        context: NodeId,
        markup: &str,
        declarative_shadow_roots: bool,
    ) -> NodeId {
        let context_document = self.node(context).owner;
        let (is_html, quirks) = self
            .document_data(context_document)
            .map_or((true, bmux_html_parser::QuirksMode::NoQuirks), |d| {
                (d.is_html, d.quirks_mode)
            });
        let noted = self.invalidations.len();
        let temp = self.create_document(is_html);
        if let Some(d) = self.document_data_mut(temp) {
            d.quirks_mode = quirks;
            d.allow_declarative_shadow_roots = declarative_shadow_roots;
        }
        let (name, attrs) = self.parser_name_and_attrs(context);
        let form = self
            .inclusive_ancestors(context)
            .find(|&a| self.is_html_element(a, "form"));
        let opts = ParseOpts {
            tree_builder: TreeBuilderOpts {
                scripting_enabled: false,
                quirks_mode: quirks,
                ..TreeBuilderOpts::default()
            },
            ..ParseOpts::default()
        };
        let mut parser = Parser::new_fragment(DomSink::new(self, temp), &name, &attrs, form, opts);
        let mut status = parser.feed_str(markup);
        loop {
            status = match status {
                ParseStatus::Script(_) => parser.resume(),
                ParseStatus::NeedInput => parser.finish(),
                ParseStatus::Done => break,
            };
        }
        let root = parser.fragment_root();
        drop(parser);
        let fragment = self.create_document_fragment(context_document);
        if let Some(root) = root {
            while let Some(child) = self.node(root).first_child {
                self.insert_node(child, fragment, None, true);
            }
        }
        // Scripts from fragment parsing never run.
        self.mark_scripts_started(fragment);
        let _ = self.free(temp);
        // The changes in the document just freed are of no use to the styles: what was parsed
        // is new wherever it is inserted. (Past the limit all is kept, so that the host sees
        // that markup was left out.)
        if !self.memory_full() {
            self.drop_invalidations(noted);
        }
        fragment
    }

    /// Have the scripts below `root` never run.
    fn mark_scripts_started(&mut self, root: NodeId) {
        let scripts: Vec<NodeId> = self
            .descendants(root)
            .filter(|&d| self.is_html_element(d, "script"))
            .collect();
        for script in scripts {
            if let Some(data) = self.element_data_mut(script) {
                data.script.already_started = true;
            }
        }
    }

    fn parser_name_and_attrs(&self, element: NodeId) -> (PQualName, Vec<PAttribute>) {
        let Some(data) = self.element_data(element) else {
            return (PQualName::html("body"), Vec::new());
        };
        let ns = match data.name.ns {
            Ns::Svg => bmux_html_parser::Namespace::Svg,
            Ns::MathMl => bmux_html_parser::Namespace::MathMl,
            Ns::Html => bmux_html_parser::Namespace::Html,
            _ => bmux_html_parser::Namespace::None,
        };
        let name = PQualName::new(ns, self.atom(data.name.local));
        let attrs = data
            .attrs
            .iter()
            .filter(|a| a.name.ns == Ns::None)
            .map(|a| PAttribute::new(self.atom(a.name.local), a.value.as_str()))
            .collect();
        (name, attrs)
    }

    /// `innerHTML` setter (also on shadow roots and templates).
    ///
    /// # Errors
    ///
    /// * [`DomError::StaleNode`] for a stale node.
    pub fn set_inner_html(&mut self, node: NodeId, markup: &str) -> DomResult<()> {
        self.set_inner_html_with(node, markup, false)
    }

    /// `setHTMLUnsafe(html)`: like `innerHTML` but declarative shadow roots attach.
    ///
    /// # Errors
    ///
    /// * [`DomError::StaleNode`] for a stale node.
    pub fn set_html_unsafe(&mut self, node: NodeId, markup: &str) -> DomResult<()> {
        self.set_inner_html_with(node, markup, true)
    }

    fn set_inner_html_with(
        &mut self,
        node: NodeId,
        markup: &str,
        declarative: bool,
    ) -> DomResult<()> {
        let n = self.check(node)?;
        let mut made = None;
        let context = match &n.data {
            NodeData::ShadowRoot(data) => data.host,
            NodeData::Element(_) => node,
            NodeData::Fragment { .. } | NodeData::Document(_) => {
                let document = if n.is_document() { node } else { n.owner };
                *made.insert(self.new_html_element(document, "body"))
            }
            _ => return Err(DomError::InvalidNodeType),
        };
        let fragment = self.parse_fragment(context, markup, declarative);
        let target = self
            .element_data(node)
            .and_then(|d| d.template_contents)
            .filter(|_| self.is_html_element(node, "template"))
            .unwrap_or(node);
        self.replace_all(Some(fragment), target);
        self.free_parsed(fragment, made);
        Ok(())
    }

    /// Drop the pending invalidations from the one at `from` on.
    fn drop_invalidations(&mut self, from: usize) {
        for change in self.invalidations.split_off(from) {
            if let Invalidation::ChildrenChanged(node) = change
                && self.is_alive(node)
            {
                self.node_mut(node)
                    .flags
                    .set(NodeFlags::CHILDREN_CHANGED_PENDING, false);
            }
        }
    }

    /// Free what a parse leaves once its nodes are in their place: the fragment, and the `body`
    /// made as its context when no element was that.
    fn free_parsed(&mut self, fragment: NodeId, made: Option<NodeId>) {
        for node in std::iter::once(fragment).chain(made) {
            let _ = self.free(node);
        }
    }

    /// `outerHTML` setter.
    ///
    /// # Errors
    ///
    /// * [`DomError::NoModificationAllowed`] when the parent is a document.
    pub fn set_outer_html(&mut self, element: NodeId, markup: &str) -> DomResult<()> {
        let Some(parent) = self.check(element)?.parent else {
            return Ok(());
        };
        if self.node(parent).is_document() {
            return Err(DomError::NoModificationAllowed);
        }
        let mut made = None;
        let context = if self.node(parent).is_fragment() {
            let document = self.node(element).owner;
            *made.insert(self.new_html_element(document, "body"))
        } else {
            parent
        };
        let fragment = self.parse_fragment(context, markup, false);
        let replaced = self.replace_child(parent, fragment, element);
        self.free_parsed(fragment, made);
        replaced.map(|_| ())
    }

    /// `insertAdjacentHTML(position, text)`.
    ///
    /// # Errors
    ///
    /// * [`DomError::NoModificationAllowed`] when the outer positions have no element parent.
    pub fn insert_adjacent_html(
        &mut self,
        element: NodeId,
        position: AdjacentPosition,
        markup: &str,
    ) -> DomResult<()> {
        self.check(element)?;
        let mut context = match position {
            AdjacentPosition::BeforeBegin | AdjacentPosition::AfterEnd => {
                let parent = self.node(element).parent;
                match parent {
                    Some(p) if !self.node(p).is_document() => p,
                    _ => return Err(DomError::NoModificationAllowed),
                }
            }
            AdjacentPosition::AfterBegin | AdjacentPosition::BeforeEnd => element,
        };
        let mut made = None;
        if !self.node(context).is_element()
            || (self.in_html_document(context) && self.is_html_element(context, "html"))
        {
            let document = self.node(element).owner;
            context = *made.insert(self.new_html_element(document, "body"));
        }
        let fragment = self.parse_fragment(context, markup, false);
        let inserted = self.insert_adjacent(element, position, fragment);
        self.free_parsed(fragment, made);
        inserted.map(|_| ())
    }

    /// The html5lib tree-construction test dump of `node`'s children.
    #[must_use]
    pub fn html5lib_dump(&self, node: NodeId) -> String {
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
            NodeData::Document(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot(_) => {
                out.push_str("#fragment");
            }
            NodeData::Doctype(data) => {
                if data.public_id.is_empty() && data.system_id.is_empty() {
                    let _ = write!(out, "<!DOCTYPE {}>", data.name);
                } else {
                    let _ = write!(
                        out,
                        "<!DOCTYPE {} \"{}\" \"{}\">",
                        data.name, data.public_id, data.system_id
                    );
                }
            }
            NodeData::Element(data) => {
                let prefix = match data.name.ns {
                    Ns::Svg => "svg ",
                    Ns::MathMl => "math ",
                    _ => "",
                };
                let _ = write!(out, "<{prefix}{}>", self.atom(data.name.local));
                let mut sorted: Vec<(String, &str)> = data
                    .attrs
                    .iter()
                    .map(|attr| {
                        let prefix = match attr.name.ns {
                            Ns::XLink => "xlink ",
                            Ns::Xml => "xml ",
                            Ns::Xmlns => "xmlns ",
                            _ => "",
                        };
                        (
                            format!("{prefix}{}", self.atom(attr.name.local)),
                            attr.value.as_str(),
                        )
                    })
                    .collect();
                sorted.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
                for (name, value) in sorted {
                    let _ = write!(out, "\n| {indent}  {name}=\"{value}\"");
                }
                if let Some(contents) = data.template_contents
                    && !self.node(contents).is_shadow_root()
                {
                    let _ = write!(out, "\n| {indent}  content");
                    for child in self.children(contents) {
                        out.push('\n');
                        self.dump_node(child, depth + 2, out);
                        out.pop();
                    }
                }
            }
            NodeData::Text(text) | NodeData::CData(text) => {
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

/// A view of a subtree in the parser's name and attribute types, so the parser's own
/// serializer (`bmux_html_parser::serialize`) can walk the DOM through [`SerializeTree`].
#[derive(Debug)]
pub struct SerializeView<'a> {
    dom: &'a Dom,
    names: std::collections::BTreeMap<NodeId, (PQualName, Vec<PAttribute>)>,
}

impl<'a> SerializeView<'a> {
    /// A view of `root`'s subtree (including template contents).
    #[must_use]
    pub fn new(dom: &'a Dom, root: NodeId) -> Self {
        let mut names = std::collections::BTreeMap::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if let Some(data) = dom.element_data(node) {
                let ns = match data.name.ns {
                    Ns::Svg => bmux_html_parser::Namespace::Svg,
                    Ns::MathMl => bmux_html_parser::Namespace::MathMl,
                    Ns::Html => bmux_html_parser::Namespace::Html,
                    Ns::XLink => bmux_html_parser::Namespace::XLink,
                    Ns::Xml => bmux_html_parser::Namespace::Xml,
                    Ns::Xmlns => bmux_html_parser::Namespace::Xmlns,
                    Ns::None | Ns::Other(_) => bmux_html_parser::Namespace::None,
                };
                let attrs = data
                    .attrs
                    .iter()
                    .map(|a| PAttribute {
                        name: bmux_html_parser::AttrName {
                            prefix: match a.name.ns {
                                Ns::XLink => Some("xlink"),
                                Ns::Xml => Some("xml"),
                                Ns::Xmlns if dom.atom(a.name.local) != "xmlns" => Some("xmlns"),
                                _ => None,
                            },
                            ns: match a.name.ns {
                                Ns::XLink => bmux_html_parser::Namespace::XLink,
                                Ns::Xml => bmux_html_parser::Namespace::Xml,
                                Ns::Xmlns => bmux_html_parser::Namespace::Xmlns,
                                _ => bmux_html_parser::Namespace::None,
                            },
                            local: match a.name.ns {
                                Ns::Other(_) => dom.attr_qualified_name(a),
                                _ => dom.atom(a.name.local).to_string(),
                            },
                        },
                        value: a.value.clone(),
                    })
                    .collect();
                names.insert(node, (PQualName::new(ns, dom.atom(data.name.local)), attrs));
                stack.extend(data.template_contents);
            }
            stack.extend(dom.children(node));
        }
        Self { dom, names }
    }
}

impl SerializeTree for SerializeView<'_> {
    type Node = NodeId;

    fn node(&self, node: NodeId) -> SerializeNode<'_> {
        match &self.dom.node(node).data {
            NodeData::Document(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot(_) => {
                SerializeNode::Container
            }
            NodeData::Doctype(data) => SerializeNode::Doctype(&data.name),
            NodeData::Element(_) => {
                let (name, attrs) = &self.names[&node];
                SerializeNode::Element { name, attrs }
            }
            NodeData::Text(text) | NodeData::CData(text) => SerializeNode::Text(text),
            NodeData::Comment(text) => SerializeNode::Comment(text),
            NodeData::ProcessingInstruction { target, data } => {
                SerializeNode::ProcessingInstruction { target, data }
            }
        }
    }

    fn children(&self, node: NodeId) -> Vec<NodeId> {
        let container = self
            .dom
            .element_data(node)
            .and_then(|d| d.template_contents)
            .unwrap_or(node);
        self.dom.children(container).collect()
    }

    fn parent(&self, node: NodeId) -> Option<NodeId> {
        self.dom.parent(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(html: &str) -> Dom {
        Dom::parse_html(html.as_bytes(), ParseOpts::default())
    }

    #[test]
    fn parse_and_serialize_round_trip() {
        let dom = parse("<!DOCTYPE html><title>T</title><p class=a>Hello <b>world</b>&amp;<br>");
        let doc = dom.document();
        assert_eq!(
            dom.inner_html(doc),
            "<!DOCTYPE html><html><head><title>T</title></head><body><p class=\"a\">Hello <b>world</b>&amp;<br></p></body></html>"
        );
        let p = dom.query_selector(doc, "p").unwrap().unwrap();
        assert_eq!(
            dom.outer_html(p),
            "<p class=\"a\">Hello <b>world</b>&amp;<br></p>"
        );
        let view = SerializeView::new(&dom, doc);
        assert_eq!(
            bmux_html_parser::serialize::serialize_children(
                &view,
                doc,
                bmux_html_parser::serialize::SerializeOpts::default()
            ),
            dom.inner_html(doc)
        );
    }

    #[test]
    fn inner_html_setter_and_templates() {
        let mut dom = parse("<div></div><template id=t></template>");
        let doc = dom.document();
        let div = dom.query_selector(doc, "div").unwrap().unwrap();
        dom.set_inner_html(div, "<tr><td>x</td></tr><script>bad()</script>")
            .unwrap();
        assert_eq!(dom.inner_html(div), "x<script>bad()</script>");
        let script = dom.query_selector(div, "script").unwrap().unwrap();
        assert!(dom.element_data(script).unwrap().script.already_started);
        let template = dom.get_element_by_id(doc, "t").unwrap();
        dom.set_inner_html(template, "<b>in contents</b>").unwrap();
        assert!(!dom.has_child_nodes(template));
        assert_eq!(dom.inner_html(template), "<b>in contents</b>");
        let contents = dom
            .element_data(template)
            .unwrap()
            .template_contents
            .unwrap();
        let b = dom.first_child(contents).unwrap();
        assert_ne!(dom.node_document(b), doc);
        assert!(dom.is_alive(dom.node_document(b)));
        dom.set_outer_html(div, "<span>1</span><span>2</span>")
            .unwrap();
        assert_eq!(dom.query_selector_all(doc, "span").unwrap().len(), 2);
        let span = dom.query_selector(doc, "span").unwrap().unwrap();
        dom.insert_adjacent_html(span, AdjacentPosition::BeforeBegin, "<i>0</i>")
            .unwrap();
        dom.insert_adjacent_html(span, AdjacentPosition::BeforeEnd, "<u>!</u>")
            .unwrap();
        let body = dom.body(doc).unwrap();
        assert!(
            dom.inner_html(body)
                .starts_with("<i>0</i><span>1<u>!</u></span><span>2</span>")
        );
    }

    #[test]
    fn markup_that_is_set_leaves_nothing_else_behind() {
        let mut dom = parse("<p id=p></p><template id=t></template>");
        let doc = dom.document();
        let p = dom.get_element_by_id(doc, "p").unwrap();
        let template = dom.get_element_by_id(doc, "t").unwrap();
        let fragment = dom.create_document_fragment(doc);
        let live = dom.live_nodes();
        for node in [p, template, fragment] {
            dom.set_inner_html(node, "").unwrap();
        }
        assert_eq!(dom.live_nodes(), live);
        let mut bytes = 0;
        for round in 0..100 {
            dom.set_inner_html(fragment, "<i>a<b>b</b></i>").unwrap();
            let i = dom.first_child(fragment).unwrap();
            dom.remove(i);
            dom.free(i).unwrap();
            // (The first one brings the names.)
            if round == 0 {
                bytes = dom.memory_bytes();
            }
        }
        assert_eq!(dom.memory_bytes(), bytes);
        dom.set_inner_html(fragment, "<i></i>").unwrap();
        let i = dom.first_child(fragment).unwrap();
        dom.set_outer_html(i, "<b></b><b></b>").unwrap();
        dom.insert_adjacent_html(p, AdjacentPosition::AfterEnd, "<u></u>")
            .unwrap();
        // The `i` is out of the tree, not gone.
        assert_eq!(dom.live_nodes(), live + 4);
    }

    #[test]
    fn declarative_shadow_roots() {
        let dom = parse(
            "<div id=host><template shadowrootmode=open shadowrootserializable><slot></slot><b>shadow</b></template><i>light</i></div>",
        );
        let doc = dom.document();
        let host = dom.get_element_by_id(doc, "host").unwrap();
        let shadow = dom
            .open_shadow_root(host)
            .expect("declarative root attached");
        assert!(dom.shadow_data(shadow).unwrap().declarative);
        assert_eq!(dom.inner_html(host), "<i>light</i>");
        assert_eq!(dom.inner_html(shadow), "<slot></slot><b>shadow</b>");
        let slot = dom.first_child(shadow).unwrap();
        assert_eq!(dom.assigned_nodes(slot, false).len(), 1);
        assert_eq!(
            dom.get_html(
                host,
                SerializeOptions {
                    serializable_shadow_roots: true,
                    ..SerializeOptions::default()
                }
            ),
            "<template shadowrootmode=\"open\" shadowrootserializable=\"\"><slot></slot><b>shadow</b></template><i>light</i>"
        );
        // innerHTML does not attach declarative roots; setHTMLUnsafe does.
        let mut dom = dom;
        let div = dom.create_element(doc, "div").unwrap();
        let body = dom.body(doc).unwrap();
        dom.append_child(body, div).unwrap();
        dom.set_inner_html(div, "<p><template shadowrootmode=open>x</template></p>")
            .unwrap();
        let p = dom.first_child(div).unwrap();
        assert!(dom.shadow_root(p).is_none());
        dom.set_html_unsafe(div, "<p><template shadowrootmode=open>x</template></p>")
            .unwrap();
        let p = dom.first_child(div).unwrap();
        assert!(dom.shadow_root(p).is_some());
    }

    #[test]
    fn selectedcontent_mirrors_selected_option() {
        let mut dom = parse(
            "<select><button><selectedcontent></selectedcontent></button><option>One<option selected>Two</select>",
        );
        let doc = dom.document();
        let sc = dom.query_selector(doc, "selectedcontent").unwrap().unwrap();
        assert_eq!(dom.text_content(sc).unwrap(), "Two");
        let select = dom.query_selector(doc, "select").unwrap().unwrap();
        dom.set_selected_index(select, 0);
        assert_eq!(dom.text_content(sc).unwrap(), "One");
    }

    #[test]
    fn script_flags_and_form_association() {
        let dom = parse("<form id=f></form><script>1</script><table><form id=g><input></table>");
        let doc = dom.document();
        let script = dom.query_selector(doc, "script").unwrap().unwrap();
        assert!(dom.element_data(script).unwrap().script.parser_inserted);
        let input = dom.query_selector(doc, "input").unwrap().unwrap();
        let g = dom.get_element_by_id(doc, "g").unwrap();
        assert_eq!(dom.form_owner(input), Some(g));
    }

    #[test]
    fn quirks_mode_from_doctype() {
        let dom = parse("<p>no doctype");
        assert_eq!(
            dom.document_data(dom.document()).unwrap().quirks_mode,
            bmux_html_parser::QuirksMode::Quirks
        );
    }

    #[test]
    fn parser_pause_lets_scripts_mutate() {
        let mut dom = Dom::new();
        let doc = dom.document();
        let opts = ParseOpts {
            tree_builder: TreeBuilderOpts {
                scripting_enabled: true,
                ..TreeBuilderOpts::default()
            },
            ..ParseOpts::default()
        };
        let mut parser = Parser::new(DomSink::new(&mut dom, doc), opts);
        let mut status = parser.feed(b"<p>a</p><script>x</script><p>b</p>");
        let mut scripts = 0;
        loop {
            status = match status {
                ParseStatus::Script(script) => {
                    scripts += 1;
                    let dom = parser.sink_mut().dom();
                    assert!(dom.is_html_element(script, "script"));
                    let body = dom.body(doc).unwrap();
                    let marker = dom.create_element(doc, "hr").unwrap();
                    dom.append_child(body, marker).unwrap();
                    parser.resume()
                }
                ParseStatus::NeedInput => parser.finish(),
                ParseStatus::Done => break,
            };
        }
        drop(parser);
        assert_eq!(scripts, 1);
        let body = dom.body(doc).unwrap();
        assert_eq!(
            dom.inner_html(body),
            "<p>a</p><script>x</script><hr><p>b</p>"
        );
    }
}
