//! Tree construction (HTML §13.2.6).
//!
//! [`TreeBuilder`] is the tokenizer's [`TokenSink`]: it runs the insertion modes, the
//! adoption agency algorithm, foster parenting, the list of active formatting elements,
//! template contents and the foreign-content rules, and builds the document through a
//! [`TreeSink`].

mod tags;

use std::mem;

use crate::encoding::{Encoding, extract_meta_charset};
use crate::sink::{ElementFlags, TreeSink};
use crate::tokenizer::{Doctype, SinkResult, State, Tag, TagKind, Token, TokenSink};
use crate::types::{Attribute, Namespace, ParseError, Position, QualName, QuirksMode};

use tags::{
    QUIRKY_PUBLIC_PREFIXES, adjust_foreign_attributes, adjust_mathml_attributes,
    adjust_svg_attributes, adjust_svg_tag_name, breaks_out_of_foreign_content,
    is_default_scope_boundary, is_special,
};

/// An insertion mode (HTML §13.2.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)] // Each variant is the insertion mode of the same name.
pub enum InsertionMode {
    Initial,
    BeforeHtml,
    BeforeHead,
    InHead,
    InHeadNoscript,
    AfterHead,
    InBody,
    Text,
    InTable,
    InTableText,
    InCaption,
    InColumnGroup,
    InTableBody,
    InRow,
    InCell,
    InTemplate,
    AfterBody,
    InFrameset,
    AfterFrameset,
    AfterAfterBody,
    AfterAfterFrameset,
}

/// Tree builder options.
#[derive(Debug, Clone, Default)]
pub struct TreeBuilderOpts {
    /// The scripting flag: `<noscript>` content is raw text, and the parser pauses after
    /// each `</script>` so a script engine can run it.
    pub scripting_enabled: bool,
    /// The document is an `iframe srcdoc` document (never quirks mode).
    pub iframe_srcdoc: bool,
    /// Initial document mode (fragment parsing inherits the context document's mode).
    pub quirks_mode: QuirksMode,
}

/// What the tree builder knows about an element on the stack of open elements.
#[derive(Debug, Clone)]
struct NodeInfo {
    name: QualName,
    /// An HTML integration point (SVG `foreignObject` / `desc` / `title`, or `MathML`
    /// `annotation-xml` with an HTML `encoding`).
    html_integration_point: bool,
}

impl NodeInfo {
    fn is_html(&self, local: &str) -> bool {
        self.name.ns == Namespace::Html && self.name.local == local
    }

    fn is_html_one_of(&self, locals: &[&str]) -> bool {
        self.name.ns == Namespace::Html && locals.contains(&self.name.local.as_str())
    }

    fn is_mathml_text_integration_point(&self) -> bool {
        self.name.ns == Namespace::MathMl
            && matches!(
                self.name.local.as_str(),
                "mi" | "mo" | "mn" | "ms" | "mtext"
            )
    }

    fn is_special(&self) -> bool {
        is_special(self.name.ns, &self.name.local)
    }
}

/// The deepest the parser nests elements: what opens below that is inserted beside its
/// parent instead of in it, as other browsers do. (Elements still close as written.)
pub const MAX_DEPTH: usize = 512;

#[derive(Debug, Clone)]
struct Open<H> {
    handle: H,
    info: NodeInfo,
}

/// The stack of open elements. It counts the `p` and `template` elements in it: most start
/// tags ask for an open one, which can take a look at the whole stack.
#[derive(Debug, Clone)]
struct OpenElements<H> {
    elements: Vec<Open<H>>,
    paragraphs: usize,
    templates: usize,
}

impl<H> std::ops::Deref for OpenElements<H> {
    type Target = [Open<H>];

    fn deref(&self) -> &[Open<H>] {
        &self.elements
    }
}

impl<H> OpenElements<H> {
    const fn new() -> Self {
        Self {
            elements: Vec::new(),
            paragraphs: 0,
            templates: 0,
        }
    }

    fn added(&mut self, info: &NodeInfo) {
        self.paragraphs += usize::from(info.is_html("p"));
        self.templates += usize::from(info.is_html("template"));
    }

    fn removed(&mut self, info: &NodeInfo) {
        self.paragraphs -= usize::from(info.is_html("p"));
        self.templates -= usize::from(info.is_html("template"));
    }

    fn push(&mut self, open: Open<H>) {
        self.insert(self.elements.len(), open);
    }

    fn insert(&mut self, index: usize, open: Open<H>) {
        self.added(&open.info);
        self.elements.insert(index, open);
    }

    fn pop(&mut self) -> Option<Open<H>> {
        let open = self.elements.pop()?;
        self.removed(&open.info);
        Some(open)
    }

    fn remove(&mut self, index: usize) -> Open<H> {
        let open = self.elements.remove(index);
        self.removed(&open.info);
        open
    }

    fn replace(&mut self, index: usize, open: Open<H>) -> Open<H> {
        self.added(&open.info);
        let old = mem::replace(&mut self.elements[index], open);
        self.removed(&old.info);
        old
    }
}

#[derive(Debug, Clone)]
enum Formatting<H> {
    Marker,
    Element(H, Tag),
}

/// A token as the tree builder sees it.
#[derive(Debug)]
enum Tok<'a> {
    Doctype(Doctype),
    Tag(Tag),
    Comment(&'a str),
    Pi(&'a str, &'a str),
    Chars(&'a str),
    Null,
    Eof,
}

enum Res<'a> {
    Done,
    /// Reprocess through the tree construction dispatcher.
    Reprocess(Tok<'a>),
    /// Reprocess with the current insertion mode's HTML rules (from foreign content).
    ReprocessHtml(Tok<'a>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Default,
    ListItem,
    Button,
    Table,
}

const fn is_ws(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

/// Split a character run into its leading whitespace and the rest.
fn split_ws(s: &str) -> (&str, &str) {
    let n = s.bytes().take_while(|&b| is_ws(b)).count();
    s.split_at(n)
}

fn all_ws(s: &str) -> bool {
    s.bytes().all(is_ws)
}

const IMPLIED_END: &[&str] = &[
    "dd", "dt", "li", "optgroup", "option", "p", "rb", "rp", "rt", "rtc",
];

const IMPLIED_END_THOROUGH: &[&str] = &[
    "caption", "colgroup", "dd", "dt", "li", "optgroup", "option", "p", "rb", "rp", "rt", "rtc",
    "tbody", "td", "tfoot", "th", "thead", "tr",
];

const BODY_END_ALLOWED: &[&str] = &[
    "dd", "dt", "li", "optgroup", "option", "p", "rb", "rp", "rt", "rtc", "tbody", "td", "tfoot",
    "th", "thead", "tr", "body", "html",
];

fn empty_tag(name: &str) -> Tag {
    Tag {
        kind: TagKind::Start,
        name: name.to_string(),
        self_closing: false,
        attrs: Vec::new(),
    }
}

/// The HTML tree builder.
// The flags are the standard's parser state flags (frameset-ok, foster parenting, ...).
#[allow(clippy::struct_excessive_bools)]
pub struct TreeBuilder<S: TreeSink> {
    /// The tree sink.
    pub sink: S,
    opts: TreeBuilderOpts,
    mode: InsertionMode,
    original_mode: InsertionMode,
    template_modes: Vec<InsertionMode>,
    open: OpenElements<S::Handle>,
    active: Vec<Formatting<S::Handle>>,
    head: Option<S::Handle>,
    form: Option<S::Handle>,
    frameset_ok: bool,
    foster_parenting: bool,
    quirks_mode: QuirksMode,
    context: Option<NodeInfo>,
    pending_table_text: String,
    pending_table_text_has_non_ws: bool,
    ignore_lf: bool,
    /// Coalesced text waiting to be inserted: parent, reference child, data.
    pending_text: Option<(S::Handle, Option<S::Handle>, String)>,
    /// Tokenizer instructions produced while processing the current token.
    next_state: Option<State>,
    pause: bool,
    /// A script that ended and should run before parsing continues.
    pending_script: Option<S::Handle>,
    /// An encoding a `<meta>` declared.
    declared_encoding: Option<Encoding>,
    position: Position,
    stopped: bool,
    fragment_root: Option<S::Handle>,
}

impl<S: TreeSink> TreeBuilder<S> {
    /// A tree builder for a document.
    #[must_use]
    pub fn new(sink: S, opts: TreeBuilderOpts) -> Self {
        let quirks_mode = opts.quirks_mode;
        Self {
            sink,
            opts,
            mode: InsertionMode::Initial,
            original_mode: InsertionMode::Initial,
            template_modes: Vec::new(),
            open: OpenElements::new(),
            active: Vec::new(),
            head: None,
            form: None,
            frameset_ok: true,
            foster_parenting: false,
            quirks_mode,
            context: None,
            pending_table_text: String::new(),
            pending_table_text_has_non_ws: false,
            ignore_lf: false,
            pending_text: None,
            next_state: None,
            pause: false,
            pending_script: None,
            declared_encoding: None,
            position: Position::default(),
            stopped: false,
            fragment_root: None,
        }
    }

    /// A tree builder for the HTML fragment parsing algorithm with `context` as the context
    /// element (its name and attributes). Returns the builder and the tokenizer state to
    /// start in. The fragment's nodes become children of an `html` element appended to the
    /// sink's document ([`TreeBuilder::fragment_root`]).
    #[must_use]
    pub fn new_for_fragment(
        sink: S,
        context: &QualName,
        context_attrs: &[Attribute],
        form: Option<S::Handle>,
        opts: TreeBuilderOpts,
    ) -> (Self, State) {
        let mut builder = Self::new(sink, opts);
        let state = if context.ns == Namespace::Html {
            match context.local.as_str() {
                "title" | "textarea" => State::Rcdata,
                "style" | "xmp" | "iframe" | "noembed" | "noframes" => State::Rawtext,
                "script" => State::ScriptData,
                "noscript" if builder.opts.scripting_enabled => State::Rawtext,
                "plaintext" => State::Plaintext,
                _ => State::Data,
            }
        } else {
            State::Data
        };
        let root = builder.sink.create_element(
            QualName::html("html"),
            Vec::new(),
            ElementFlags::default(),
        );
        let document = builder.sink.document();
        builder.sink.insert(&document, None, &root);
        builder.fragment_root = Some(root.clone());
        builder.open.push(Open {
            handle: root,
            info: NodeInfo {
                name: QualName::html("html"),
                html_integration_point: false,
            },
        });
        let html_integration_point = match context.ns {
            Namespace::Svg => matches!(context.local.as_str(), "foreignObject" | "desc" | "title"),
            Namespace::MathMl => {
                context.local == "annotation-xml"
                    && context_attrs.iter().any(|attr| {
                        attr.name.prefix.is_none()
                            && attr.name.local == "encoding"
                            && (attr.value.eq_ignore_ascii_case("text/html")
                                || attr.value.eq_ignore_ascii_case("application/xhtml+xml"))
                    })
            }
            _ => false,
        };
        builder.context = Some(NodeInfo {
            name: context.clone(),
            html_integration_point,
        });
        if context.is_html("template") {
            builder.template_modes.push(InsertionMode::InTemplate);
        }
        builder.reset_insertion_mode();
        builder.form = form;
        (builder, state)
    }

    /// The `html` element whose children are the result of fragment parsing.
    #[must_use]
    pub fn fragment_root(&self) -> Option<S::Handle> {
        self.fragment_root.clone()
    }

    /// The current insertion mode.
    #[must_use]
    pub const fn insertion_mode(&self) -> InsertionMode {
        self.mode
    }

    /// The document's mode.
    #[must_use]
    pub const fn quirks_mode(&self) -> QuirksMode {
        self.quirks_mode
    }

    /// Take the script element whose end tag paused the parser.
    pub const fn take_pending_script(&mut self) -> Option<S::Handle> {
        self.pending_script.take()
    }

    /// Take the encoding the most recent `<meta charset>` / `http-equiv` declared.
    pub const fn take_declared_encoding(&mut self) -> Option<Encoding> {
        self.declared_encoding.take()
    }

    /// Whether parsing has stopped (the end-of-file token was processed).
    #[must_use]
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }

    // ----- errors, stack and list helpers -----

    fn err(&mut self, code: &'static str) {
        self.sink.parse_error(ParseError {
            code,
            position: self.position,
        });
    }

    fn current(&self) -> &Open<S::Handle> {
        self.open
            .last()
            .expect("the stack of open elements is not empty")
    }

    fn current_handle(&self) -> S::Handle {
        self.current().handle.clone()
    }

    fn current_is(&self, local: &str) -> bool {
        self.open
            .last()
            .is_some_and(|open| open.info.is_html(local))
    }

    fn current_is_one_of(&self, locals: &[&str]) -> bool {
        self.open
            .last()
            .is_some_and(|open| open.info.is_html_one_of(locals))
    }

    fn adjusted_current(&self) -> Option<&NodeInfo> {
        if self.open.len() == 1
            && let Some(context) = &self.context
        {
            return Some(context);
        }
        self.open.last().map(|open| &open.info)
    }

    fn pop(&mut self) -> Option<Open<S::Handle>> {
        let open = self.open.pop()?;
        self.sink.element_popped(&open.handle);
        Some(open)
    }

    /// Pop until an HTML element named `local` has been popped.
    fn pop_until(&mut self, local: &str) {
        while let Some(open) = self.pop() {
            if open.info.is_html(local) {
                break;
            }
        }
    }

    fn pop_until_one_of(&mut self, locals: &[&str]) {
        while let Some(open) = self.pop() {
            if open.info.is_html_one_of(locals) {
                break;
            }
        }
    }

    fn position_in_open(&self, handle: &S::Handle) -> Option<usize> {
        self.open
            .iter()
            .rposition(|open| self.sink.same_node(&open.handle, handle))
    }

    fn remove_from_open(&mut self, handle: &S::Handle) {
        if let Some(index) = self.position_in_open(handle) {
            let open = self.open.remove(index);
            self.sink.element_popped(&open.handle);
        }
    }

    fn position_in_active(&self, handle: &S::Handle) -> Option<usize> {
        self.active.iter().rposition(|entry| match entry {
            Formatting::Element(h, _) => self.sink.same_node(h, handle),
            Formatting::Marker => false,
        })
    }

    /// *Parsing template contents*: a template is open, or the context element is one.
    fn parsing_template_contents(&self) -> bool {
        self.has_template_on_stack() || self.context.as_ref().is_some_and(|c| c.is_html("template"))
    }

    const fn has_template_on_stack(&self) -> bool {
        self.open.templates > 0
    }

    fn in_scope_where(&self, scope: Scope, pred: impl Fn(&NodeInfo) -> bool) -> bool {
        for open in self.open.iter().rev() {
            let info = &open.info;
            if pred(info) {
                return true;
            }
            let boundary = match scope {
                Scope::Default => is_default_scope_boundary(info.name.ns, &info.name.local),
                Scope::ListItem => {
                    is_default_scope_boundary(info.name.ns, &info.name.local)
                        || info.is_html_one_of(&["ol", "ul"])
                }
                Scope::Button => {
                    is_default_scope_boundary(info.name.ns, &info.name.local)
                        || info.is_html("button")
                }
                Scope::Table => info.is_html_one_of(&["html", "table", "template"]),
            };
            if boundary {
                return false;
            }
        }
        false
    }

    fn in_scope(&self, scope: Scope, local: &str) -> bool {
        self.in_scope_where(scope, |info| info.is_html(local))
    }

    fn element_in_scope(&self, handle: &S::Handle) -> bool {
        for open in self.open.iter().rev() {
            if self.sink.same_node(&open.handle, handle) {
                return true;
            }
            if is_default_scope_boundary(open.info.name.ns, &open.info.name.local) {
                return false;
            }
        }
        false
    }

    fn generate_implied_end_tags(&mut self, except: Option<&str>) {
        while let Some(open) = self.open.last() {
            let info = &open.info;
            if info.name.ns != Namespace::Html
                || !IMPLIED_END.contains(&info.name.local.as_str())
                || except.is_some_and(|e| info.name.local == e)
            {
                break;
            }
            self.pop();
        }
    }

    fn generate_implied_end_tags_thoroughly(&mut self) {
        while self.current_is_one_of(IMPLIED_END_THOROUGH) {
            self.pop();
        }
    }

    fn close_p(&mut self) {
        self.generate_implied_end_tags(Some("p"));
        if !self.current_is("p") {
            self.err("unexpected-open-element-closing-p");
        }
        self.pop_until("p");
    }

    fn close_p_if_in_button_scope(&mut self) {
        if self.open.paragraphs > 0 && self.in_scope(Scope::Button, "p") {
            self.close_p();
        }
    }

    fn clear_active_to_marker(&mut self) {
        while let Some(entry) = self.active.pop() {
            if matches!(entry, Formatting::Marker) {
                break;
            }
        }
    }

    fn push_active(&mut self, handle: S::Handle, tag: Tag) {
        // The Noah's Ark clause.
        let mut count = 0;
        let mut earliest = None;
        for (index, entry) in self.active.iter().enumerate().rev() {
            match entry {
                Formatting::Marker => break,
                Formatting::Element(_, other) => {
                    if other.name == tag.name && same_attributes(&other.attrs, &tag.attrs) {
                        count += 1;
                        earliest = Some(index);
                    }
                }
            }
        }
        if count >= 3
            && let Some(index) = earliest
        {
            self.active.remove(index);
        }
        self.active.push(Formatting::Element(handle, tag));
    }

    fn reconstruct_active_formatting(&mut self) {
        let Some(last) = self.active.last() else {
            return;
        };
        let in_open = |h: &S::Handle| self.position_in_open(h).is_some();
        match last {
            Formatting::Marker => return,
            Formatting::Element(h, _) if in_open(h) => return,
            Formatting::Element(..) => {}
        }
        let mut index = self.active.len() - 1;
        while index > 0 {
            let entry = &self.active[index - 1];
            let stop = match entry {
                Formatting::Marker => true,
                Formatting::Element(h, _) => self.position_in_open(h).is_some(),
            };
            if stop {
                break;
            }
            index -= 1;
        }
        while index < self.active.len() {
            let Formatting::Element(_, tag) = &self.active[index] else {
                break;
            };
            let tag = tag.clone();
            let handle = self.insert_element(tag.clone(), Namespace::Html);
            self.active[index] = Formatting::Element(handle, tag);
            index += 1;
        }
    }

    fn reset_insertion_mode(&mut self) {
        for index in (0..self.open.len()).rev() {
            let last = index == 0;
            let info = if last {
                self.context.as_ref().unwrap_or(&self.open[0].info)
            } else {
                &self.open[index].info
            };
            if info.name.ns != Namespace::Html {
                if last {
                    self.mode = InsertionMode::InBody;
                    return;
                }
                continue;
            }
            self.mode = match info.name.local.as_str() {
                "td" | "th" if !last => InsertionMode::InCell,
                "tr" => InsertionMode::InRow,
                "tbody" | "thead" | "tfoot" => InsertionMode::InTableBody,
                "caption" => InsertionMode::InCaption,
                "colgroup" => InsertionMode::InColumnGroup,
                "table" => InsertionMode::InTable,
                "template" => *self
                    .template_modes
                    .last()
                    .unwrap_or(&InsertionMode::InTemplate),
                "head" if !last => InsertionMode::InHead,
                "body" => InsertionMode::InBody,
                "frameset" => InsertionMode::InFrameset,
                "html" => {
                    if self.head.is_none() {
                        InsertionMode::BeforeHead
                    } else {
                        InsertionMode::AfterHead
                    }
                }
                _ if last => InsertionMode::InBody,
                _ => continue,
            };
            return;
        }
        self.mode = InsertionMode::InBody;
    }

    // ----- inserting nodes -----

    /// *The appropriate place for inserting a node*, with an override target given as an
    /// index into the stack of open elements.
    fn appropriate_place(&self, override_index: Option<usize>) -> (S::Handle, Option<S::Handle>) {
        let target_index = override_index.unwrap_or(self.open.len() - 1);
        let target = &self.open[target_index];
        let mut parent_index = Some(target_index);
        let mut parent = target.handle.clone();
        let mut before = None;
        if self.foster_parenting
            && target
                .info
                .is_html_one_of(&["table", "tbody", "tfoot", "thead", "tr"])
        {
            let last_template = self
                .open
                .iter()
                .rposition(|open| open.info.is_html("template"));
            let last_table = self
                .open
                .iter()
                .rposition(|open| open.info.is_html("table"));
            match (last_template, last_table) {
                (Some(template), table) if table.is_none_or(|table| template > table) => {
                    parent_index = Some(template);
                    parent = self.open[template].handle.clone();
                }
                (_, None) => {
                    return (self.open[0].handle.clone(), None);
                }
                (_, Some(table)) => {
                    let table_handle = &self.open[table].handle;
                    if let Some(table_parent) = self.sink.parent(table_handle) {
                        parent_index = None;
                        parent = table_parent;
                        before = Some(table_handle.clone());
                    } else {
                        parent_index = Some(table - 1);
                        parent = self.open[table - 1].handle.clone();
                    }
                }
            }
        }
        if let Some(index) = parent_index
            && self.open[index].info.is_html("template")
        {
            return (self.sink.template_contents(&parent), None);
        }
        (parent, before)
    }

    fn insert_at(&mut self, location: &(S::Handle, Option<S::Handle>), node: &S::Handle) {
        self.flush_text();
        let (parent, before) = location;
        // Below the deepest level, every parent is at that level: nodes go beside it.
        let above = (self.open.len() > MAX_DEPTH && before.is_none())
            .then(|| self.sink.parent(parent))
            .flatten();
        let parent = above.as_ref().unwrap_or(parent);
        self.sink.insert(parent, before.as_ref(), node);
    }

    fn insert_chars(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let (parent, before) = self.appropriate_place(None);
        if let Some((pending_parent, pending_before, data)) = &mut self.pending_text {
            let same_parent = self.sink.same_node(pending_parent, &parent);
            let same_before = match (pending_before.as_ref(), before.as_ref()) {
                (None, None) => true,
                (Some(a), Some(b)) => self.sink.same_node(a, b),
                _ => false,
            };
            if same_parent && same_before {
                data.push_str(text);
                return;
            }
            self.flush_text();
        }
        let document = self.sink.document();
        if self.sink.same_node(&parent, &document) {
            return;
        }
        self.pending_text = Some((parent, before, text.to_string()));
    }

    /// *Flush pending text*.
    fn flush_text(&mut self) {
        if let Some((parent, before, data)) = self.pending_text.take() {
            self.sink.insert_text(&parent, before.as_ref(), &data);
        }
    }

    fn insert_comment(&mut self, text: &str, location: Option<(S::Handle, Option<S::Handle>)>) {
        let location = location.unwrap_or_else(|| self.appropriate_place(None));
        let comment = self.sink.create_comment(text);
        self.insert_at(&location, &comment);
    }

    fn insert_pi(
        &mut self,
        target: &str,
        data: &str,
        location: Option<(S::Handle, Option<S::Handle>)>,
    ) {
        let location = location.unwrap_or_else(|| self.appropriate_place(None));
        let pi = self.sink.create_processing_instruction(target, data);
        self.insert_at(&location, &pi);
    }

    fn document_location(&self) -> (S::Handle, Option<S::Handle>) {
        (self.sink.document(), None)
    }

    /// *Create an element for a token*.
    fn create_element_for(&mut self, tag: Tag, ns: Namespace) -> (S::Handle, NodeInfo) {
        let html_integration_point = match ns {
            Namespace::Svg => matches!(tag.name.as_str(), "foreignObject" | "desc" | "title"),
            Namespace::MathMl => {
                tag.name == "annotation-xml"
                    && tag.attrs.iter().any(|attr| {
                        attr.name.prefix.is_none()
                            && attr.name.local == "encoding"
                            && (attr.value.eq_ignore_ascii_case("text/html")
                                || attr.value.eq_ignore_ascii_case("application/xhtml+xml"))
                    })
            }
            _ => false,
        };
        let flags = ElementFlags {
            template: ns == Namespace::Html && tag.name == "template",
            mathml_annotation_xml_integration_point: ns == Namespace::MathMl
                && html_integration_point,
        };
        let listed_with_form_attr = ns == Namespace::Html
            && matches!(
                tag.name.as_str(),
                "button" | "fieldset" | "input" | "object" | "output" | "select" | "textarea"
            )
            && tag.attr("form").is_some();
        let form_associated = ns == Namespace::Html
            && matches!(
                tag.name.as_str(),
                "button"
                    | "fieldset"
                    | "input"
                    | "object"
                    | "output"
                    | "select"
                    | "textarea"
                    | "img"
            );
        let name = QualName::new(ns, tag.name);
        let info = NodeInfo {
            name: name.clone(),
            html_integration_point,
        };
        let handle = self.sink.create_element(name, tag.attrs, flags);
        if form_associated
            && !listed_with_form_attr
            && self.context.is_none()
            && !self.parsing_template_contents()
            && let Some(form) = self.form.clone()
        {
            self.sink.associate_with_form(&handle, &form);
        }
        (handle, info)
    }

    /// *Insert a foreign element* (or an HTML element, with `Namespace::Html`).
    fn insert_element(&mut self, tag: Tag, ns: Namespace) -> S::Handle {
        self.flush_text();
        let (handle, info) = self.create_element_for(tag, ns);
        let location = self.appropriate_place(None);
        self.insert_at(&location, &handle);
        self.open.push(Open {
            handle: handle.clone(),
            info,
        });
        handle
    }

    fn insert_html(&mut self, tag: Tag) -> S::Handle {
        self.insert_element(tag, Namespace::Html)
    }

    fn insert_html_named(&mut self, name: &str) -> S::Handle {
        self.insert_html(empty_tag(name))
    }

    /// Insert a void element: insert, pop, acknowledge the self-closing flag.
    fn insert_void(&mut self, tag: Tag) {
        self.insert_html(tag);
        self.pop();
    }

    fn generic_text_element(&mut self, tag: Tag, state: State) {
        self.insert_html(tag);
        self.next_state = Some(state);
        self.original_mode = self.mode;
        self.mode = InsertionMode::Text;
    }

    // ----- the dispatcher -----

    fn process(&mut self, tok: Tok<'_>) {
        let mut tok = tok;
        if self.ignore_lf {
            self.ignore_lf = false;
            if let Tok::Chars(s) = tok
                && let Some(rest) = s.strip_prefix('\n')
            {
                if rest.is_empty() {
                    return;
                }
                tok = Tok::Chars(rest);
            }
        }
        if !matches!(tok, Tok::Chars(_) | Tok::Null) {
            self.flush_text();
        }
        loop {
            if self.stopped {
                return;
            }
            let res = if self.use_html_rules(&tok) {
                self.step(self.mode, tok)
            } else {
                self.foreign(tok)
            };
            match res {
                Res::Done => return,
                Res::Reprocess(next) => tok = next,
                Res::ReprocessHtml(next) => match self.step(self.mode, next) {
                    Res::Done => return,
                    Res::Reprocess(next) | Res::ReprocessHtml(next) => tok = next,
                },
            }
        }
    }

    fn use_html_rules(&self, tok: &Tok<'_>) -> bool {
        let Some(node) = self.adjusted_current() else {
            return true;
        };
        if node.name.ns == Namespace::Html {
            return true;
        }
        let start_tag = match tok {
            Tok::Tag(tag) if tag.kind == TagKind::Start => Some(tag.name.as_str()),
            _ => None,
        };
        let chars = matches!(tok, Tok::Chars(_) | Tok::Null);
        if node.is_mathml_text_integration_point()
            && (start_tag.is_some_and(|name| name != "mglyph" && name != "malignmark") || chars)
        {
            return true;
        }
        if node.name.ns == Namespace::MathMl
            && node.name.local == "annotation-xml"
            && start_tag == Some("svg")
        {
            return true;
        }
        if node.html_integration_point && (start_tag.is_some() || chars) {
            return true;
        }
        matches!(tok, Tok::Eof)
    }

    #[allow(clippy::too_many_lines)] // One arm per insertion mode.
    fn step<'a>(&mut self, mode: InsertionMode, tok: Tok<'a>) -> Res<'a> {
        match mode {
            InsertionMode::Initial => self.initial(tok),
            InsertionMode::BeforeHtml => self.before_html(tok),
            InsertionMode::BeforeHead => self.before_head(tok),
            InsertionMode::InHead => self.in_head(tok),
            InsertionMode::InHeadNoscript => self.in_head_noscript(tok),
            InsertionMode::AfterHead => self.after_head(tok),
            InsertionMode::InBody => self.in_body(tok),
            InsertionMode::Text => self.text(tok),
            InsertionMode::InTable => self.in_table(tok),
            InsertionMode::InTableText => self.in_table_text(tok),
            InsertionMode::InCaption => self.in_caption(tok),
            InsertionMode::InColumnGroup => self.in_column_group(tok),
            InsertionMode::InTableBody => self.in_table_body(tok),
            InsertionMode::InRow => self.in_row(tok),
            InsertionMode::InCell => self.in_cell(tok),
            InsertionMode::InTemplate => self.in_template(tok),
            InsertionMode::AfterBody => self.after_body(tok),
            InsertionMode::InFrameset => self.in_frameset(tok),
            InsertionMode::AfterFrameset => self.after_frameset(tok),
            InsertionMode::AfterAfterBody => self.after_after_body(tok),
            InsertionMode::AfterAfterFrameset => self.after_after_frameset(tok),
        }
    }

    fn stop_parsing(&mut self) {
        self.flush_text();
        while self.pop().is_some() {}
        self.stopped = true;
    }

    // ----- insertion modes -----

    fn initial<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Chars(s) => {
                let (_, rest) = split_ws(s);
                if rest.is_empty() {
                    return Res::Done;
                }
                self.initial_anything_else();
                Res::Reprocess(Tok::Chars(rest))
            }
            Tok::Comment(text) => {
                let location = self.document_location();
                self.insert_comment(text, Some(location));
                Res::Done
            }
            Tok::Pi(target, data) => {
                let location = self.document_location();
                self.insert_pi(target, data, Some(location));
                Res::Done
            }
            Tok::Doctype(doctype) => {
                let name = doctype.name.as_deref();
                if name != Some("html")
                    || doctype.public_id.is_some()
                    || doctype
                        .system_id
                        .as_deref()
                        .is_some_and(|id| id != "about:legacy-compat")
                {
                    self.err("bad-doctype");
                }
                self.sink.append_doctype(
                    name.unwrap_or(""),
                    doctype.public_id.as_deref().unwrap_or(""),
                    doctype.system_id.as_deref().unwrap_or(""),
                );
                if !self.opts.iframe_srcdoc {
                    let mode = doctype_quirks(&doctype);
                    if mode != QuirksMode::NoQuirks {
                        self.set_quirks(mode);
                    }
                }
                self.mode = InsertionMode::BeforeHtml;
                Res::Done
            }
            tok => {
                self.initial_anything_else();
                Res::Reprocess(tok)
            }
        }
    }

    fn initial_anything_else(&mut self) {
        if !self.opts.iframe_srcdoc {
            self.err("missing-doctype");
            self.set_quirks(QuirksMode::Quirks);
        }
        self.mode = InsertionMode::BeforeHtml;
    }

    fn set_quirks(&mut self, mode: QuirksMode) {
        self.quirks_mode = mode;
        self.sink.set_quirks_mode(mode);
    }

    fn before_html<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Comment(text) => {
                let location = self.document_location();
                self.insert_comment(text, Some(location));
                Res::Done
            }
            Tok::Pi(target, data) => {
                let location = self.document_location();
                self.insert_pi(target, data, Some(location));
                Res::Done
            }
            Tok::Chars(s) if s.bytes().next().is_some_and(is_ws) => {
                let (_, rest) = split_ws(s);
                if rest.is_empty() {
                    Res::Done
                } else {
                    Res::Reprocess(Tok::Chars(rest))
                }
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "html" => {
                self.insert_root(tag);
                self.mode = InsertionMode::BeforeHead;
                Res::Done
            }
            Tok::Tag(tag)
                if tag.kind == TagKind::End
                    && !matches!(tag.name.as_str(), "head" | "body" | "html" | "br") =>
            {
                self.err("unexpected-end-tag");
                Res::Done
            }
            tok => {
                self.insert_root(empty_tag("html"));
                self.mode = InsertionMode::BeforeHead;
                Res::Reprocess(tok)
            }
        }
    }

    fn insert_root(&mut self, tag: Tag) {
        let (handle, info) = self.create_element_for(tag, Namespace::Html);
        let location = self.document_location();
        self.insert_at(&location, &handle);
        self.open.push(Open { handle, info });
    }

    fn before_head<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Chars(s) if s.bytes().next().is_some_and(is_ws) => {
                let (_, rest) = split_ws(s);
                if rest.is_empty() {
                    Res::Done
                } else {
                    Res::Reprocess(Tok::Chars(rest))
                }
            }
            Tok::Comment(text) => {
                self.insert_comment(text, None);
                Res::Done
            }
            Tok::Pi(target, data) => {
                self.insert_pi(target, data, None);
                Res::Done
            }
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "html" => {
                self.in_body(Tok::Tag(tag))
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "head" => {
                let head = self.insert_html(tag);
                self.head = Some(head);
                self.mode = InsertionMode::InHead;
                Res::Done
            }
            Tok::Tag(tag)
                if tag.kind == TagKind::End
                    && !matches!(tag.name.as_str(), "head" | "body" | "html" | "br") =>
            {
                self.err("unexpected-end-tag");
                Res::Done
            }
            tok => {
                let head = self.insert_html_named("head");
                self.head = Some(head);
                self.mode = InsertionMode::InHead;
                Res::Reprocess(tok)
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn in_head<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Chars(s) if s.bytes().next().is_some_and(is_ws) => {
                let (ws, rest) = split_ws(s);
                self.insert_chars(ws);
                if rest.is_empty() {
                    Res::Done
                } else {
                    Res::Reprocess(Tok::Chars(rest))
                }
            }
            Tok::Comment(text) => {
                self.insert_comment(text, None);
                Res::Done
            }
            Tok::Pi(target, data) => {
                self.insert_pi(target, data, None);
                Res::Done
            }
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start => match tag.name.as_str() {
                "html" => self.in_body(Tok::Tag(tag)),
                "base" | "basefont" | "bgsound" | "link" => {
                    self.insert_void(tag);
                    Res::Done
                }
                "meta" => {
                    let charset = tag.attr("charset").and_then(Encoding::for_label);
                    let declared = charset.or_else(|| {
                        let content_type = tag
                            .attr("http-equiv")
                            .is_some_and(|v| v.eq_ignore_ascii_case("content-type"));
                        if content_type {
                            tag.attr("content")
                                .and_then(|content| extract_meta_charset(content.as_bytes()))
                        } else {
                            None
                        }
                    });
                    if let Some(encoding) = declared {
                        self.declared_encoding = Some(encoding);
                    }
                    self.insert_void(tag);
                    Res::Done
                }
                "title" => {
                    self.generic_text_element(tag, State::Rcdata);
                    Res::Done
                }
                "noscript" if self.opts.scripting_enabled => {
                    self.generic_text_element(tag, State::Rawtext);
                    Res::Done
                }
                "noframes" | "style" => {
                    self.generic_text_element(tag, State::Rawtext);
                    Res::Done
                }
                "noscript" => {
                    self.insert_html(tag);
                    self.mode = InsertionMode::InHeadNoscript;
                    Res::Done
                }
                "script" => {
                    let location = self.appropriate_place(None);
                    let (handle, info) = self.create_element_for(tag, Namespace::Html);
                    if self.context.is_some() {
                        self.sink.mark_script_already_started(&handle);
                    }
                    self.insert_at(&location, &handle);
                    self.open.push(Open { handle, info });
                    self.next_state = Some(State::ScriptData);
                    self.original_mode = self.mode;
                    self.mode = InsertionMode::Text;
                    Res::Done
                }
                "template" => {
                    self.active.push(Formatting::Marker);
                    self.frameset_ok = false;
                    self.mode = InsertionMode::InTemplate;
                    self.template_modes.push(InsertionMode::InTemplate);
                    self.flush_text();
                    let (handle, info) = self.create_element_for(tag, Namespace::Html);
                    let location = self.appropriate_place(None);
                    self.open.push(Open {
                        handle: handle.clone(),
                        info,
                    });
                    self.insert_at(&location, &handle);
                    Res::Done
                }
                "head" => {
                    self.err("unexpected-start-tag");
                    Res::Done
                }
                _ => self.in_head_anything_else(Tok::Tag(tag)),
            },
            Tok::Tag(tag) if tag.kind == TagKind::End => match tag.name.as_str() {
                "head" => {
                    self.pop();
                    self.mode = InsertionMode::AfterHead;
                    Res::Done
                }
                "body" | "html" | "br" => self.in_head_anything_else(Tok::Tag(tag)),
                "template" => {
                    self.end_template();
                    Res::Done
                }
                _ => {
                    self.err("unexpected-end-tag");
                    Res::Done
                }
            },
            tok => self.in_head_anything_else(tok),
        }
    }

    fn in_head_anything_else<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        self.pop();
        self.mode = InsertionMode::AfterHead;
        Res::Reprocess(tok)
    }

    fn end_template(&mut self) {
        if !self.has_template_on_stack() {
            self.err("unexpected-end-tag");
            return;
        }
        self.generate_implied_end_tags_thoroughly();
        if !self.current_is("template") {
            self.err("unexpected-end-tag");
        }
        self.pop_until("template");
        self.clear_active_to_marker();
        self.template_modes.pop();
        self.reset_insertion_mode();
    }

    fn in_head_noscript<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "html" => {
                self.in_body(Tok::Tag(tag))
            }
            Tok::Tag(tag) if tag.kind == TagKind::End && tag.name == "noscript" => {
                self.pop();
                self.mode = InsertionMode::InHead;
                Res::Done
            }
            Tok::Chars(s) if s.bytes().next().is_some_and(is_ws) => {
                let (ws, rest) = split_ws(s);
                let _ = self.in_head(Tok::Chars(ws));
                if rest.is_empty() {
                    Res::Done
                } else {
                    Res::Reprocess(Tok::Chars(rest))
                }
            }
            Tok::Comment(_) | Tok::Pi(..) => self.in_head(tok),
            Tok::Tag(tag)
                if tag.kind == TagKind::Start
                    && matches!(
                        tag.name.as_str(),
                        "basefont" | "bgsound" | "link" | "meta" | "noframes" | "style"
                    ) =>
            {
                self.in_head(Tok::Tag(tag))
            }
            Tok::Tag(tag)
                if (tag.kind == TagKind::Start
                    && matches!(tag.name.as_str(), "head" | "noscript"))
                    || (tag.kind == TagKind::End && tag.name != "br") =>
            {
                self.err("unexpected-tag");
                Res::Done
            }
            tok => {
                self.err("unexpected-token-in-head-noscript");
                self.pop();
                self.mode = InsertionMode::InHead;
                Res::Reprocess(tok)
            }
        }
    }

    fn after_head<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Chars(s) if s.bytes().next().is_some_and(is_ws) => {
                let (ws, rest) = split_ws(s);
                self.insert_chars(ws);
                if rest.is_empty() {
                    Res::Done
                } else {
                    Res::Reprocess(Tok::Chars(rest))
                }
            }
            Tok::Comment(text) => {
                self.insert_comment(text, None);
                Res::Done
            }
            Tok::Pi(target, data) => {
                self.insert_pi(target, data, None);
                Res::Done
            }
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start => match tag.name.as_str() {
                "html" => self.in_body(Tok::Tag(tag)),
                "body" => {
                    self.insert_html(tag);
                    self.frameset_ok = false;
                    self.mode = InsertionMode::InBody;
                    Res::Done
                }
                "frameset" => {
                    self.insert_html(tag);
                    self.mode = InsertionMode::InFrameset;
                    Res::Done
                }
                "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script"
                | "style" | "template" | "title" => {
                    self.err("unexpected-start-tag");
                    let Some(head) = self.head.clone() else {
                        return Res::Done;
                    };
                    self.open.push(Open {
                        handle: head.clone(),
                        info: NodeInfo {
                            name: QualName::html("head"),
                            html_integration_point: false,
                        },
                    });
                    let res = self.in_head(Tok::Tag(tag));
                    self.remove_from_open(&head);
                    res
                }
                "head" => {
                    self.err("unexpected-start-tag");
                    Res::Done
                }
                _ => self.after_head_anything_else(Tok::Tag(tag)),
            },
            Tok::Tag(tag) if tag.kind == TagKind::End => match tag.name.as_str() {
                "template" => self.in_head(Tok::Tag(tag)),
                "body" | "html" | "br" => self.after_head_anything_else(Tok::Tag(tag)),
                _ => {
                    self.err("unexpected-end-tag");
                    Res::Done
                }
            },
            tok => self.after_head_anything_else(tok),
        }
    }

    fn after_head_anything_else<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        self.insert_html_named("body");
        self.frameset_ok = true;
        self.mode = InsertionMode::InBody;
        Res::Reprocess(tok)
    }

    fn in_body<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Null => {
                self.err("unexpected-null-character");
                Res::Done
            }
            Tok::Chars(s) => {
                self.reconstruct_active_formatting();
                self.insert_chars(s);
                if !all_ws(s) {
                    self.frameset_ok = false;
                }
                Res::Done
            }
            Tok::Comment(text) => {
                self.insert_comment(text, None);
                Res::Done
            }
            Tok::Pi(target, data) => {
                self.insert_pi(target, data, None);
                Res::Done
            }
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Eof => {
                if !self.template_modes.is_empty() {
                    return self.in_template(Tok::Eof);
                }
                self.check_body_end_allowed();
                self.stop_parsing();
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start => self.in_body_start_tag(tag),
            Tok::Tag(tag) => self.in_body_end_tag(tag),
        }
    }

    fn check_body_end_allowed(&mut self) {
        if self
            .open
            .iter()
            .any(|open| !open.info.is_html_one_of(BODY_END_ALLOWED))
        {
            self.err("unclosed-elements");
        }
    }

    #[allow(clippy::too_many_lines)] // One arm per start tag group in the standard.
    fn in_body_start_tag<'a>(&mut self, mut tag: Tag) -> Res<'a> {
        match tag.name.as_str() {
            "html" => {
                self.err("unexpected-start-tag");
                if !self.has_template_on_stack() {
                    let root = self.open[0].handle.clone();
                    self.sink.add_attributes_if_missing(&root, tag.attrs);
                }
            }
            "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style"
            | "template" | "title" => return self.in_head(Tok::Tag(tag)),
            "body" => {
                self.err("unexpected-start-tag");
                if self.open.len() > 1
                    && self.open[1].info.is_html("body")
                    && !self.has_template_on_stack()
                {
                    self.frameset_ok = false;
                    let body = self.open[1].handle.clone();
                    self.sink.add_attributes_if_missing(&body, tag.attrs);
                }
            }
            "frameset" => {
                self.err("unexpected-start-tag");
                if self.open.len() < 2 || !self.open[1].info.is_html("body") || !self.frameset_ok {
                    return Res::Done;
                }
                let body = self.open[1].handle.clone();
                self.sink.remove_from_parent(&body);
                while self.open.len() > 1 {
                    self.pop();
                }
                self.insert_html(tag);
                self.mode = InsertionMode::InFrameset;
            }
            "address" | "article" | "aside" | "blockquote" | "center" | "details" | "dialog"
            | "dir" | "div" | "dl" | "fieldset" | "figcaption" | "figure" | "footer" | "header"
            | "hgroup" | "main" | "menu" | "nav" | "ol" | "p" | "search" | "section"
            | "summary" | "ul" => {
                self.close_p_if_in_button_scope();
                self.insert_html(tag);
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.close_p_if_in_button_scope();
                if self.current_is_one_of(&["h1", "h2", "h3", "h4", "h5", "h6"]) {
                    self.err("nested-heading");
                    self.pop();
                }
                self.insert_html(tag);
            }
            "pre" | "listing" => {
                self.close_p_if_in_button_scope();
                self.insert_html(tag);
                self.ignore_lf = true;
                self.frameset_ok = false;
            }
            "form" => {
                let in_template = self.parsing_template_contents();
                if self.form.is_some() && !in_template {
                    self.err("nested-form");
                    return Res::Done;
                }
                self.close_p_if_in_button_scope();
                let form = self.insert_html(tag);
                if !in_template {
                    self.form = Some(form);
                }
            }
            "li" | "dd" | "dt" => {
                self.frameset_ok = false;
                let closes: &[&str] = if tag.name == "li" {
                    &["li"]
                } else {
                    &["dd", "dt"]
                };
                for index in (0..self.open.len()).rev() {
                    let info = &self.open[index].info;
                    if let Some(&name) = closes.iter().find(|&&name| info.is_html(name)) {
                        self.generate_implied_end_tags(Some(name));
                        if !self.current_is(name) {
                            self.err("unexpected-list-item");
                        }
                        self.pop_until(name);
                        break;
                    }
                    if info.is_special() && !info.is_html_one_of(&["address", "div", "p"]) {
                        break;
                    }
                }
                self.close_p_if_in_button_scope();
                self.insert_html(tag);
            }
            "plaintext" => {
                self.close_p_if_in_button_scope();
                self.insert_html(tag);
                self.next_state = Some(State::Plaintext);
            }
            "button" => {
                if self.in_scope(Scope::Default, "button") {
                    self.err("nested-button");
                    self.generate_implied_end_tags(None);
                    self.pop_until("button");
                }
                self.reconstruct_active_formatting();
                self.insert_html(tag);
                self.frameset_ok = false;
            }
            "a" => {
                let existing = self.active.iter().rev().find_map(|entry| match entry {
                    Formatting::Marker => Some(None),
                    Formatting::Element(h, t) if t.name == "a" => Some(Some(h.clone())),
                    Formatting::Element(..) => None,
                });
                if let Some(Some(existing)) = existing {
                    self.err("nested-a");
                    self.adoption_agency("a");
                    if let Some(index) = self.position_in_active(&existing) {
                        self.active.remove(index);
                    }
                    self.remove_from_open(&existing);
                }
                self.reconstruct_active_formatting();
                let handle = self.insert_html(tag.clone());
                self.push_active(handle, tag);
            }
            "b" | "big" | "code" | "em" | "font" | "i" | "s" | "small" | "strike" | "strong"
            | "tt" | "u" => {
                self.reconstruct_active_formatting();
                let handle = self.insert_html(tag.clone());
                self.push_active(handle, tag);
            }
            "nobr" => {
                self.reconstruct_active_formatting();
                if self.in_scope(Scope::Default, "nobr") {
                    self.err("nested-nobr");
                    self.adoption_agency("nobr");
                    self.reconstruct_active_formatting();
                }
                let handle = self.insert_html(tag.clone());
                self.push_active(handle, tag);
            }
            "applet" | "marquee" | "object" => {
                self.reconstruct_active_formatting();
                self.insert_html(tag);
                self.active.push(Formatting::Marker);
                self.frameset_ok = false;
            }
            "table" => {
                if self.quirks_mode != QuirksMode::Quirks {
                    self.close_p_if_in_button_scope();
                }
                self.insert_html(tag);
                self.frameset_ok = false;
                self.mode = InsertionMode::InTable;
            }
            "area" | "br" | "embed" | "img" | "keygen" | "wbr" => {
                self.reconstruct_active_formatting();
                self.insert_void(tag);
                self.frameset_ok = false;
            }
            "input" => {
                if self.context.as_ref().is_some_and(|c| c.is_html("select")) {
                    self.err("input-in-select");
                    return Res::Done;
                }
                if self.in_scope(Scope::Default, "select") {
                    self.err("input-in-select");
                    self.pop_until("select");
                }
                self.reconstruct_active_formatting();
                let hidden = tag
                    .attr("type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("hidden"));
                self.insert_void(tag);
                if !hidden {
                    self.frameset_ok = false;
                }
            }
            "param" | "source" | "track" => self.insert_void(tag),
            "hr" => {
                self.close_p_if_in_button_scope();
                if self.in_scope(Scope::Default, "select") {
                    self.generate_implied_end_tags(None);
                    if self.in_scope(Scope::Default, "option")
                        || self.in_scope(Scope::Default, "optgroup")
                    {
                        self.err("hr-in-option");
                    }
                }
                self.insert_void(tag);
                self.frameset_ok = false;
            }
            "image" => {
                self.err("image-tag");
                tag.name = "img".to_string();
                return Res::Reprocess(Tok::Tag(tag));
            }
            "textarea" => {
                self.insert_html(tag);
                self.ignore_lf = true;
                self.next_state = Some(State::Rcdata);
                self.original_mode = self.mode;
                self.frameset_ok = false;
                self.mode = InsertionMode::Text;
            }
            "xmp" => {
                self.close_p_if_in_button_scope();
                self.reconstruct_active_formatting();
                self.frameset_ok = false;
                self.generic_text_element(tag, State::Rawtext);
            }
            "iframe" => {
                self.frameset_ok = false;
                self.generic_text_element(tag, State::Rawtext);
            }
            "noembed" => self.generic_text_element(tag, State::Rawtext),
            "noscript" if self.opts.scripting_enabled => {
                self.generic_text_element(tag, State::Rawtext);
            }
            "select" => {
                if self.context.as_ref().is_some_and(|c| c.is_html("select")) {
                    self.err("nested-select");
                } else if self.in_scope(Scope::Default, "select") {
                    self.err("nested-select");
                    self.pop_until("select");
                } else {
                    self.reconstruct_active_formatting();
                    self.insert_html(tag);
                    self.frameset_ok = false;
                }
            }
            "option" => {
                if self.in_scope(Scope::Default, "select") {
                    self.generate_implied_end_tags(Some("optgroup"));
                    if self.in_scope(Scope::Default, "option") {
                        self.err("nested-option");
                    }
                } else if self.current_is("option") {
                    self.pop();
                }
                self.reconstruct_active_formatting();
                self.insert_html(tag);
            }
            "optgroup" => {
                if self.in_scope(Scope::Default, "select") {
                    self.generate_implied_end_tags(None);
                    if self.in_scope(Scope::Default, "option")
                        || self.in_scope(Scope::Default, "optgroup")
                    {
                        self.err("nested-optgroup");
                    }
                } else if self.current_is("option") {
                    self.pop();
                }
                self.reconstruct_active_formatting();
                self.insert_html(tag);
            }
            "rb" | "rtc" => {
                if self.in_scope(Scope::Default, "ruby") {
                    self.generate_implied_end_tags(None);
                    if !self.current_is("ruby") {
                        self.err("unexpected-ruby-child");
                    }
                }
                self.insert_html(tag);
            }
            "rp" | "rt" => {
                if self.in_scope(Scope::Default, "ruby") {
                    self.generate_implied_end_tags(Some("rtc"));
                    if !self.current_is_one_of(&["rtc", "ruby"]) {
                        self.err("unexpected-ruby-child");
                    }
                }
                self.insert_html(tag);
            }
            "math" => {
                self.reconstruct_active_formatting();
                adjust_mathml_attributes(&mut tag.attrs);
                adjust_foreign_attributes(&mut tag.attrs);
                let self_closing = tag.self_closing;
                self.insert_element(tag, Namespace::MathMl);
                if self_closing {
                    self.pop();
                }
            }
            "svg" => {
                self.reconstruct_active_formatting();
                adjust_svg_attributes(&mut tag.attrs);
                adjust_foreign_attributes(&mut tag.attrs);
                let self_closing = tag.self_closing;
                self.insert_element(tag, Namespace::Svg);
                if self_closing {
                    self.pop();
                }
            }
            "caption" | "col" | "colgroup" | "frame" | "head" | "tbody" | "td" | "tfoot" | "th"
            | "thead" | "tr" => {
                self.err("unexpected-start-tag");
            }
            _ => {
                self.reconstruct_active_formatting();
                self.insert_html(tag);
            }
        }
        Res::Done
    }

    #[allow(clippy::too_many_lines)] // One arm per end tag group in the standard.
    fn in_body_end_tag<'a>(&mut self, tag: Tag) -> Res<'a> {
        match tag.name.as_str() {
            "template" => return self.in_head(Tok::Tag(tag)),
            "body" | "html" => {
                if !self.in_scope(Scope::Default, "body") {
                    self.err("unexpected-end-tag");
                    return Res::Done;
                }
                self.check_body_end_allowed();
                self.mode = InsertionMode::AfterBody;
                if tag.name == "html" {
                    return Res::Reprocess(Tok::Tag(tag));
                }
            }
            "address" | "article" | "aside" | "blockquote" | "button" | "center" | "details"
            | "dialog" | "dir" | "div" | "dl" | "fieldset" | "figcaption" | "figure" | "footer"
            | "header" | "hgroup" | "listing" | "main" | "menu" | "nav" | "ol" | "pre"
            | "search" | "section" | "select" | "summary" | "ul" => {
                if !self.in_scope(Scope::Default, &tag.name) {
                    self.err("unexpected-end-tag");
                    return Res::Done;
                }
                self.generate_implied_end_tags(None);
                if !self.current_is(&tag.name) {
                    self.err("unexpected-end-tag");
                }
                self.pop_until(&tag.name);
            }
            "form" => {
                if self.parsing_template_contents() {
                    if !self.in_scope(Scope::Default, "form") {
                        self.err("unexpected-end-tag");
                        return Res::Done;
                    }
                    self.generate_implied_end_tags(None);
                    if !self.current_is("form") {
                        self.err("unexpected-end-tag");
                    }
                    self.pop_until("form");
                } else {
                    let node = self.form.take();
                    let Some(node) = node.filter(|node| self.element_in_scope(node)) else {
                        self.err("unexpected-end-tag");
                        return Res::Done;
                    };
                    self.generate_implied_end_tags(None);
                    if !self.sink.same_node(&self.current_handle(), &node) {
                        self.err("unexpected-end-tag");
                    }
                    self.remove_from_open(&node);
                }
            }
            "p" => {
                if !self.in_scope(Scope::Button, "p") {
                    self.err("unexpected-end-tag");
                    self.insert_html_named("p");
                }
                self.close_p();
            }
            "li" => {
                if !self.in_scope(Scope::ListItem, "li") {
                    self.err("unexpected-end-tag");
                    return Res::Done;
                }
                self.generate_implied_end_tags(Some("li"));
                if !self.current_is("li") {
                    self.err("unexpected-end-tag");
                }
                self.pop_until("li");
            }
            "dd" | "dt" => {
                if !self.in_scope(Scope::Default, &tag.name) {
                    self.err("unexpected-end-tag");
                    return Res::Done;
                }
                self.generate_implied_end_tags(Some(&tag.name));
                if !self.current_is(&tag.name) {
                    self.err("unexpected-end-tag");
                }
                self.pop_until(&tag.name);
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                const HEADINGS: &[&str] = &["h1", "h2", "h3", "h4", "h5", "h6"];
                if !self.in_scope_where(Scope::Default, |info| info.is_html_one_of(HEADINGS)) {
                    self.err("unexpected-end-tag");
                    return Res::Done;
                }
                self.generate_implied_end_tags(None);
                if !self.current_is(&tag.name) {
                    self.err("unexpected-end-tag");
                }
                self.pop_until_one_of(HEADINGS);
            }
            "a" | "b" | "big" | "code" | "em" | "font" | "i" | "nobr" | "s" | "small"
            | "strike" | "strong" | "tt" | "u" => self.adoption_agency(&tag.name),
            "applet" | "marquee" | "object" => {
                if !self.in_scope(Scope::Default, &tag.name) {
                    self.err("unexpected-end-tag");
                    return Res::Done;
                }
                self.generate_implied_end_tags(None);
                if !self.current_is(&tag.name) {
                    self.err("unexpected-end-tag");
                }
                self.pop_until(&tag.name);
                self.clear_active_to_marker();
            }
            "br" => {
                self.err("end-tag-br");
                self.reconstruct_active_formatting();
                self.insert_void(empty_tag("br"));
                self.frameset_ok = false;
            }
            _ => self.any_other_end_tag(&tag.name),
        }
        Res::Done
    }

    fn any_other_end_tag(&mut self, name: &str) {
        for index in (0..self.open.len()).rev() {
            let info = &self.open[index].info;
            if info.is_html(name) {
                self.generate_implied_end_tags(Some(name));
                if index != self.open.len() - 1 {
                    self.err("unexpected-end-tag");
                }
                while self.open.len() > index {
                    self.pop();
                }
                return;
            }
            if info.is_special() {
                self.err("unexpected-end-tag");
                return;
            }
        }
    }

    /// The adoption agency algorithm.
    #[allow(clippy::too_many_lines)] // Follows the standard's numbered steps in one place.
    fn adoption_agency(&mut self, subject: &str) {
        if self.current_is(subject) {
            let current = self.current_handle();
            if self.position_in_active(&current).is_none() {
                self.pop();
                return;
            }
        }
        for _ in 0..8 {
            // The formatting element: the last element named `subject` after the last marker.
            let mut found = None;
            for (index, entry) in self.active.iter().enumerate().rev() {
                match entry {
                    Formatting::Marker => break,
                    Formatting::Element(h, t) if t.name == subject => {
                        found = Some((index, h.clone()));
                        break;
                    }
                    Formatting::Element(..) => {}
                }
            }
            let Some((fe_active, fe)) = found else {
                self.any_other_end_tag(subject);
                return;
            };
            let Some(fe_open) = self.position_in_open(&fe) else {
                self.err("adoption-agency-not-open");
                self.active.remove(fe_active);
                return;
            };
            if !self.element_in_scope(&fe) {
                self.err("adoption-agency-not-in-scope");
                return;
            }
            if fe_open != self.open.len() - 1 {
                self.err("adoption-agency-not-current");
            }
            let Some(furthest_index) =
                (fe_open + 1..self.open.len()).find(|&index| self.open[index].info.is_special())
            else {
                while self.open.len() > fe_open {
                    self.pop();
                }
                self.active.remove(fe_active);
                return;
            };
            let furthest_block = self.open[furthest_index].handle.clone();
            let common_ancestor = fe_open - 1;
            let mut bookmark = fe_active;
            let mut bookmark_moved = false;
            let mut node_index = furthest_index;
            let mut last_node = furthest_block.clone();
            let mut inner = 0;
            loop {
                inner += 1;
                node_index -= 1;
                let node = self.open[node_index].handle.clone();
                if self.sink.same_node(&node, &fe) {
                    break;
                }
                let mut node_active = self.position_in_active(&node);
                if inner > 3
                    && let Some(index) = node_active
                {
                    self.active.remove(index);
                    if index < bookmark {
                        bookmark -= 1;
                    }
                    node_active = None;
                }
                let Some(node_active) = node_active else {
                    let open = self.open.remove(node_index);
                    self.sink.element_popped(&open.handle);
                    continue;
                };
                let Formatting::Element(_, node_tag) = &self.active[node_active] else {
                    unreachable!("position_in_active only finds elements");
                };
                let node_tag = node_tag.clone();
                let (new_node, info) = self.create_element_for(node_tag.clone(), Namespace::Html);
                self.active[node_active] = Formatting::Element(new_node.clone(), node_tag);
                let old = self.open.replace(
                    node_index,
                    Open {
                        handle: new_node.clone(),
                        info,
                    },
                );
                self.sink.element_popped(&old.handle);
                if !bookmark_moved {
                    bookmark = node_active + 1;
                    bookmark_moved = true;
                }
                self.sink.insert(&new_node, None, &last_node);
                last_node = new_node;
            }
            let location = self.appropriate_place(Some(common_ancestor));
            self.insert_at(&location, &last_node);
            let Formatting::Element(_, fe_tag) = &self.active[self
                .position_in_active(&fe)
                .expect("the formatting element is still in the list")]
            else {
                unreachable!("position_in_active only finds elements");
            };
            let fe_tag = fe_tag.clone();
            let (new_element, info) = self.create_element_for(fe_tag.clone(), Namespace::Html);
            self.sink.reparent_children(&furthest_block, &new_element);
            self.sink.insert(&furthest_block, None, &new_element);
            self.active
                .insert(bookmark, Formatting::Element(new_element.clone(), fe_tag));
            if let Some(index) = self.active.iter().position(
                |entry| matches!(entry, Formatting::Element(h, _) if self.sink.same_node(h, &fe)),
            ) {
                self.active.remove(index);
            }
            self.remove_from_open(&fe);
            let fb_index = self
                .position_in_open(&furthest_block)
                .expect("the furthest block is still open");
            self.open.insert(
                fb_index + 1,
                Open {
                    handle: new_element,
                    info,
                },
            );
        }
    }

    fn text<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Chars(s) => {
                self.insert_chars(s);
                Res::Done
            }
            Tok::Null => {
                self.insert_chars("\0");
                Res::Done
            }
            Tok::Eof => {
                self.err("eof-in-text");
                if self.current_is("script") {
                    let script = self.current_handle();
                    self.sink.mark_script_already_started(&script);
                }
                self.pop();
                self.mode = self.original_mode;
                Res::Reprocess(Tok::Eof)
            }
            Tok::Tag(tag) if tag.kind == TagKind::End && tag.name == "script" => {
                let script = self.current_handle();
                self.pop();
                self.mode = self.original_mode;
                if self.opts.scripting_enabled && self.context.is_none() {
                    self.pending_script = Some(script);
                    self.pause = true;
                }
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::End => {
                self.pop();
                self.mode = self.original_mode;
                Res::Done
            }
            _ => Res::Done,
        }
    }

    #[allow(clippy::too_many_lines)] // One arm per token rule in the standard.
    fn in_table<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Chars(_) | Tok::Null
                if self
                    .current_is_one_of(&["table", "tbody", "template", "tfoot", "thead", "tr"]) =>
            {
                self.pending_table_text.clear();
                self.pending_table_text_has_non_ws = false;
                self.original_mode = self.mode;
                self.mode = InsertionMode::InTableText;
                Res::Reprocess(tok)
            }
            Tok::Comment(text) => {
                self.insert_comment(text, None);
                Res::Done
            }
            Tok::Pi(target, data) => {
                self.insert_pi(target, data, None);
                Res::Done
            }
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start => match tag.name.as_str() {
                "caption" => {
                    self.clear_to_table_context();
                    self.active.push(Formatting::Marker);
                    self.insert_html(tag);
                    self.mode = InsertionMode::InCaption;
                    Res::Done
                }
                "colgroup" => {
                    self.clear_to_table_context();
                    self.insert_html(tag);
                    self.mode = InsertionMode::InColumnGroup;
                    Res::Done
                }
                "col" => {
                    self.clear_to_table_context();
                    self.insert_html_named("colgroup");
                    self.mode = InsertionMode::InColumnGroup;
                    Res::Reprocess(Tok::Tag(tag))
                }
                "tbody" | "tfoot" | "thead" => {
                    self.clear_to_table_context();
                    self.insert_html(tag);
                    self.mode = InsertionMode::InTableBody;
                    Res::Done
                }
                "td" | "th" | "tr" => {
                    self.clear_to_table_context();
                    self.insert_html_named("tbody");
                    self.mode = InsertionMode::InTableBody;
                    Res::Reprocess(Tok::Tag(tag))
                }
                "table" => {
                    self.err("nested-table");
                    if !self.in_scope(Scope::Table, "table") {
                        return Res::Done;
                    }
                    self.pop_until("table");
                    self.reset_insertion_mode();
                    Res::Reprocess(Tok::Tag(tag))
                }
                "style" | "script" | "template" => self.in_head(Tok::Tag(tag)),
                "input"
                    if tag
                        .attr("type")
                        .is_some_and(|t| t.eq_ignore_ascii_case("hidden")) =>
                {
                    self.err("input-in-table");
                    self.insert_void(tag);
                    Res::Done
                }
                "form" => {
                    self.err("form-in-table");
                    if self.form.is_some() && !self.parsing_template_contents() {
                        return Res::Done;
                    }
                    let form = self.insert_html(tag);
                    if !self.parsing_template_contents() {
                        self.form = Some(form);
                    }
                    self.pop();
                    Res::Done
                }
                _ => self.in_table_anything_else(Tok::Tag(tag)),
            },
            Tok::Tag(tag) if tag.kind == TagKind::End => match tag.name.as_str() {
                "table" => {
                    if !self.in_scope(Scope::Table, "table") {
                        self.err("unexpected-end-tag");
                        return Res::Done;
                    }
                    self.pop_until("table");
                    self.reset_insertion_mode();
                    Res::Done
                }
                "body" | "caption" | "col" | "colgroup" | "html" | "tbody" | "td" | "tfoot"
                | "th" | "thead" | "tr" => {
                    self.err("unexpected-end-tag");
                    Res::Done
                }
                "template" => self.in_head(Tok::Tag(tag)),
                _ => self.in_table_anything_else(Tok::Tag(tag)),
            },
            Tok::Eof => self.in_body(Tok::Eof),
            tok => self.in_table_anything_else(tok),
        }
    }

    fn in_table_anything_else<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        self.err("foster-parenting");
        self.foster_parenting = true;
        let res = self.in_body(tok);
        self.foster_parenting = false;
        res
    }

    fn clear_to_table_context(&mut self) {
        while !self.current_is_one_of(&["table", "template", "html"]) {
            self.pop();
        }
    }

    fn in_table_text<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Null => {
                self.err("unexpected-null-character");
                Res::Done
            }
            Tok::Chars(s) => {
                if !all_ws(s) {
                    self.pending_table_text_has_non_ws = true;
                }
                self.pending_table_text.push_str(s);
                Res::Done
            }
            tok => {
                let text = mem::take(&mut self.pending_table_text);
                if self.pending_table_text_has_non_ws {
                    self.err("foster-parenting-text");
                    self.foster_parenting = true;
                    let _ = self.in_body(Tok::Chars(&text));
                    self.foster_parenting = false;
                } else {
                    self.insert_chars(&text);
                }
                self.flush_text();
                self.pending_table_text = text;
                self.pending_table_text.clear();
                self.mode = self.original_mode;
                Res::Reprocess(tok)
            }
        }
    }

    fn close_caption(&mut self) -> bool {
        if !self.in_scope(Scope::Table, "caption") {
            self.err("unexpected-end-tag");
            return false;
        }
        self.generate_implied_end_tags(None);
        if !self.current_is("caption") {
            self.err("unexpected-end-tag");
        }
        self.pop_until("caption");
        self.clear_active_to_marker();
        self.mode = InsertionMode::InTable;
        true
    }

    fn in_caption<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Tag(tag) if tag.kind == TagKind::End && tag.name == "caption" => {
                self.close_caption();
                Res::Done
            }
            Tok::Tag(tag)
                if (tag.kind == TagKind::Start
                    && matches!(
                        tag.name.as_str(),
                        "caption"
                            | "col"
                            | "colgroup"
                            | "tbody"
                            | "td"
                            | "tfoot"
                            | "th"
                            | "thead"
                            | "tr"
                    ))
                    || (tag.kind == TagKind::End && tag.name == "table") =>
            {
                if self.close_caption() {
                    Res::Reprocess(Tok::Tag(tag))
                } else {
                    Res::Done
                }
            }
            Tok::Tag(tag)
                if tag.kind == TagKind::End
                    && matches!(
                        tag.name.as_str(),
                        "body"
                            | "col"
                            | "colgroup"
                            | "html"
                            | "tbody"
                            | "td"
                            | "tfoot"
                            | "th"
                            | "thead"
                            | "tr"
                    ) =>
            {
                self.err("unexpected-end-tag");
                Res::Done
            }
            tok => self.in_body(tok),
        }
    }

    fn in_column_group<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Chars(s) if s.bytes().next().is_some_and(is_ws) => {
                let (ws, rest) = split_ws(s);
                self.insert_chars(ws);
                if rest.is_empty() {
                    Res::Done
                } else {
                    Res::Reprocess(Tok::Chars(rest))
                }
            }
            Tok::Comment(text) => {
                self.insert_comment(text, None);
                Res::Done
            }
            Tok::Pi(target, data) => {
                self.insert_pi(target, data, None);
                Res::Done
            }
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "html" => {
                self.in_body(Tok::Tag(tag))
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "col" => {
                self.insert_void(tag);
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::End && tag.name == "colgroup" => {
                if self.current_is("colgroup") {
                    self.pop();
                    self.mode = InsertionMode::InTable;
                } else {
                    self.err("unexpected-end-tag");
                }
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::End && tag.name == "col" => {
                self.err("unexpected-end-tag");
                Res::Done
            }
            Tok::Tag(tag) if tag.name == "template" => self.in_head(Tok::Tag(tag)),
            Tok::Eof => self.in_body(Tok::Eof),
            tok => {
                if !self.current_is("colgroup") {
                    self.err("unexpected-token-in-colgroup");
                    return Res::Done;
                }
                self.pop();
                self.mode = InsertionMode::InTable;
                Res::Reprocess(tok)
            }
        }
    }

    fn clear_to_table_body_context(&mut self) {
        while !self.current_is_one_of(&["tbody", "tfoot", "thead", "template", "html"]) {
            self.pop();
        }
    }

    fn in_table_body<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "tr" => {
                self.clear_to_table_body_context();
                self.insert_html(tag);
                self.mode = InsertionMode::InRow;
                Res::Done
            }
            Tok::Tag(tag)
                if tag.kind == TagKind::Start && matches!(tag.name.as_str(), "th" | "td") =>
            {
                self.err("cell-outside-row");
                self.clear_to_table_body_context();
                self.insert_html_named("tr");
                self.mode = InsertionMode::InRow;
                Res::Reprocess(Tok::Tag(tag))
            }
            Tok::Tag(tag)
                if tag.kind == TagKind::End
                    && matches!(tag.name.as_str(), "tbody" | "tfoot" | "thead") =>
            {
                if !self.in_scope(Scope::Table, &tag.name) {
                    self.err("unexpected-end-tag");
                    return Res::Done;
                }
                self.clear_to_table_body_context();
                self.pop();
                self.mode = InsertionMode::InTable;
                Res::Done
            }
            Tok::Tag(tag)
                if (tag.kind == TagKind::Start
                    && matches!(
                        tag.name.as_str(),
                        "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead"
                    ))
                    || (tag.kind == TagKind::End && tag.name == "table") =>
            {
                if !self.in_scope_where(Scope::Table, |info| {
                    info.is_html_one_of(&["tbody", "thead", "tfoot"])
                }) {
                    self.err("unexpected-tag");
                    return Res::Done;
                }
                self.clear_to_table_body_context();
                self.pop();
                self.mode = InsertionMode::InTable;
                Res::Reprocess(Tok::Tag(tag))
            }
            Tok::Tag(tag)
                if tag.kind == TagKind::End
                    && matches!(
                        tag.name.as_str(),
                        "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th" | "tr"
                    ) =>
            {
                self.err("unexpected-end-tag");
                Res::Done
            }
            tok => self.in_table(tok),
        }
    }

    fn clear_to_table_row_context(&mut self) {
        while !self.current_is_one_of(&["tr", "template", "html"]) {
            self.pop();
        }
    }

    fn close_row(&mut self) -> bool {
        if !self.in_scope(Scope::Table, "tr") {
            self.err("unexpected-tag");
            return false;
        }
        self.clear_to_table_row_context();
        self.pop();
        self.mode = InsertionMode::InTableBody;
        true
    }

    fn in_row<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Tag(tag)
                if tag.kind == TagKind::Start && matches!(tag.name.as_str(), "th" | "td") =>
            {
                self.clear_to_table_row_context();
                self.insert_html(tag);
                self.mode = InsertionMode::InCell;
                self.active.push(Formatting::Marker);
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::End && tag.name == "tr" => {
                self.close_row();
                Res::Done
            }
            Tok::Tag(tag)
                if (tag.kind == TagKind::Start
                    && matches!(
                        tag.name.as_str(),
                        "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" | "tr"
                    ))
                    || (tag.kind == TagKind::End && tag.name == "table") =>
            {
                if self.close_row() {
                    Res::Reprocess(Tok::Tag(tag))
                } else {
                    Res::Done
                }
            }
            Tok::Tag(tag)
                if tag.kind == TagKind::End
                    && matches!(tag.name.as_str(), "tbody" | "tfoot" | "thead") =>
            {
                if !self.in_scope(Scope::Table, &tag.name) {
                    self.err("unexpected-end-tag");
                    return Res::Done;
                }
                if self.close_row() {
                    Res::Reprocess(Tok::Tag(tag))
                } else {
                    Res::Done
                }
            }
            Tok::Tag(tag)
                if tag.kind == TagKind::End
                    && matches!(
                        tag.name.as_str(),
                        "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th"
                    ) =>
            {
                self.err("unexpected-end-tag");
                Res::Done
            }
            tok => self.in_table(tok),
        }
    }

    fn close_cell(&mut self) {
        self.generate_implied_end_tags(None);
        if !self.current_is_one_of(&["td", "th"]) {
            self.err("unexpected-cell-end");
        }
        self.pop_until_one_of(&["td", "th"]);
        self.clear_active_to_marker();
        self.mode = InsertionMode::InRow;
    }

    fn in_cell<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Tag(tag)
                if tag.kind == TagKind::End && matches!(tag.name.as_str(), "td" | "th") =>
            {
                if !self.in_scope(Scope::Table, &tag.name) {
                    self.err("unexpected-end-tag");
                    return Res::Done;
                }
                self.generate_implied_end_tags(None);
                if !self.current_is(&tag.name) {
                    self.err("unexpected-end-tag");
                }
                self.pop_until(&tag.name);
                self.clear_active_to_marker();
                self.mode = InsertionMode::InRow;
                Res::Done
            }
            Tok::Tag(tag)
                if tag.kind == TagKind::Start
                    && matches!(
                        tag.name.as_str(),
                        "caption"
                            | "col"
                            | "colgroup"
                            | "tbody"
                            | "td"
                            | "tfoot"
                            | "th"
                            | "thead"
                            | "tr"
                    ) =>
            {
                if !self.in_scope_where(Scope::Table, |info| info.is_html_one_of(&["td", "th"])) {
                    self.err("unexpected-start-tag");
                    return Res::Done;
                }
                self.close_cell();
                Res::Reprocess(Tok::Tag(tag))
            }
            Tok::Tag(tag)
                if tag.kind == TagKind::End
                    && matches!(
                        tag.name.as_str(),
                        "body" | "caption" | "col" | "colgroup" | "html"
                    ) =>
            {
                self.err("unexpected-end-tag");
                Res::Done
            }
            Tok::Tag(tag)
                if tag.kind == TagKind::End
                    && matches!(
                        tag.name.as_str(),
                        "table" | "tbody" | "tfoot" | "thead" | "tr"
                    ) =>
            {
                if !self.in_scope(Scope::Table, &tag.name) {
                    self.err("unexpected-end-tag");
                    return Res::Done;
                }
                self.close_cell();
                Res::Reprocess(Tok::Tag(tag))
            }
            tok => self.in_body(tok),
        }
    }

    fn switch_template_mode<'a>(&mut self, mode: InsertionMode, tok: Tok<'a>) -> Res<'a> {
        self.template_modes.pop();
        self.template_modes.push(mode);
        self.mode = mode;
        Res::Reprocess(tok)
    }

    fn in_template<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Chars(_) | Tok::Null | Tok::Comment(_) | Tok::Pi(..) | Tok::Doctype(_) => {
                self.in_body(tok)
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start => match tag.name.as_str() {
                "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script"
                | "style" | "template" | "title" => self.in_head(Tok::Tag(tag)),
                "caption" | "colgroup" | "tbody" | "tfoot" | "thead" => {
                    self.switch_template_mode(InsertionMode::InTable, Tok::Tag(tag))
                }
                "col" => self.switch_template_mode(InsertionMode::InColumnGroup, Tok::Tag(tag)),
                "tr" => self.switch_template_mode(InsertionMode::InTableBody, Tok::Tag(tag)),
                "td" | "th" => self.switch_template_mode(InsertionMode::InRow, Tok::Tag(tag)),
                _ => self.switch_template_mode(InsertionMode::InBody, Tok::Tag(tag)),
            },
            Tok::Tag(tag) if tag.name == "template" => self.in_head(Tok::Tag(tag)),
            Tok::Tag(_) => {
                self.err("unexpected-end-tag");
                Res::Done
            }
            Tok::Eof => {
                if !self.has_template_on_stack() {
                    self.stop_parsing();
                    return Res::Done;
                }
                self.err("eof-in-template");
                self.pop_until("template");
                self.clear_active_to_marker();
                self.template_modes.pop();
                self.reset_insertion_mode();
                Res::Reprocess(Tok::Eof)
            }
        }
    }

    fn after_body<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Chars(s) if s.bytes().next().is_some_and(is_ws) => {
                let (ws, rest) = split_ws(s);
                let _ = self.in_body(Tok::Chars(ws));
                if rest.is_empty() {
                    Res::Done
                } else {
                    Res::Reprocess(Tok::Chars(rest))
                }
            }
            Tok::Comment(text) => {
                let location = (self.open[0].handle.clone(), None);
                self.insert_comment(text, Some(location));
                Res::Done
            }
            Tok::Pi(target, data) => {
                let location = (self.open[0].handle.clone(), None);
                self.insert_pi(target, data, Some(location));
                Res::Done
            }
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "html" => {
                self.in_body(Tok::Tag(tag))
            }
            Tok::Tag(tag) if tag.kind == TagKind::End && tag.name == "html" => {
                if self.context.is_some() {
                    self.err("unexpected-end-tag");
                } else {
                    self.mode = InsertionMode::AfterAfterBody;
                }
                Res::Done
            }
            Tok::Eof => {
                self.stop_parsing();
                Res::Done
            }
            tok => {
                self.err("unexpected-token-after-body");
                self.mode = InsertionMode::InBody;
                Res::Reprocess(tok)
            }
        }
    }

    fn in_frameset<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Chars(s) => {
                // Only whitespace is kept; other characters are parse errors and ignored.
                let mut kept = String::new();
                for ch in s.chars() {
                    if matches!(ch, '\t' | '\n' | '\x0C' | '\r' | ' ') {
                        kept.push(ch);
                    } else {
                        self.err("unexpected-character-in-frameset");
                    }
                }
                self.insert_chars(&kept);
                Res::Done
            }
            Tok::Comment(text) => {
                self.insert_comment(text, None);
                Res::Done
            }
            Tok::Pi(target, data) => {
                self.insert_pi(target, data, None);
                Res::Done
            }
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start => match tag.name.as_str() {
                "html" => self.in_body(Tok::Tag(tag)),
                "frameset" => {
                    self.insert_html(tag);
                    Res::Done
                }
                "frame" => {
                    self.insert_void(tag);
                    Res::Done
                }
                "noframes" => self.in_head(Tok::Tag(tag)),
                _ => {
                    self.err("unexpected-start-tag");
                    Res::Done
                }
            },
            Tok::Tag(tag) if tag.kind == TagKind::End && tag.name == "frameset" => {
                if self.open.len() == 1 {
                    self.err("unexpected-end-tag");
                    return Res::Done;
                }
                self.pop();
                if self.context.is_none() && !self.current_is("frameset") {
                    self.mode = InsertionMode::AfterFrameset;
                }
                Res::Done
            }
            Tok::Eof => {
                if self.open.len() != 1 {
                    self.err("eof-in-frameset");
                }
                self.stop_parsing();
                Res::Done
            }
            _ => {
                self.err("unexpected-token-in-frameset");
                Res::Done
            }
        }
    }

    fn after_frameset<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Chars(s) => {
                let mut kept = String::new();
                for ch in s.chars() {
                    if matches!(ch, '\t' | '\n' | '\x0C' | '\r' | ' ') {
                        kept.push(ch);
                    } else {
                        self.err("unexpected-character-after-frameset");
                    }
                }
                self.insert_chars(&kept);
                Res::Done
            }
            Tok::Comment(text) => {
                self.insert_comment(text, None);
                Res::Done
            }
            Tok::Pi(target, data) => {
                self.insert_pi(target, data, None);
                Res::Done
            }
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "html" => {
                self.in_body(Tok::Tag(tag))
            }
            Tok::Tag(tag) if tag.kind == TagKind::End && tag.name == "html" => {
                self.mode = InsertionMode::AfterAfterFrameset;
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "noframes" => {
                self.in_head(Tok::Tag(tag))
            }
            Tok::Eof => {
                self.stop_parsing();
                Res::Done
            }
            _ => {
                self.err("unexpected-token-after-frameset");
                Res::Done
            }
        }
    }

    fn after_after_body<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Comment(text) => {
                let location = self.document_location();
                self.insert_comment(text, Some(location));
                Res::Done
            }
            Tok::Pi(target, data) => {
                let location = self.document_location();
                self.insert_pi(target, data, Some(location));
                Res::Done
            }
            Tok::Chars(s) if s.bytes().next().is_some_and(is_ws) => {
                let (ws, rest) = split_ws(s);
                let _ = self.in_body(Tok::Chars(ws));
                if rest.is_empty() {
                    Res::Done
                } else {
                    Res::Reprocess(Tok::Chars(rest))
                }
            }
            Tok::Doctype(_) => self.in_body(tok),
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "html" => {
                self.in_body(Tok::Tag(tag))
            }
            Tok::Eof => {
                self.stop_parsing();
                Res::Done
            }
            tok => {
                self.err("unexpected-token-after-after-body");
                self.mode = InsertionMode::InBody;
                Res::Reprocess(tok)
            }
        }
    }

    fn after_after_frameset<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Comment(text) => {
                let location = self.document_location();
                self.insert_comment(text, Some(location));
                Res::Done
            }
            Tok::Pi(target, data) => {
                let location = self.document_location();
                self.insert_pi(target, data, Some(location));
                Res::Done
            }
            Tok::Chars(s) => {
                let (ws, rest) = split_ws(s);
                let _ = self.in_body(Tok::Chars(ws));
                for _ in rest
                    .chars()
                    .filter(|&c| !matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' '))
                {
                    self.err("unexpected-character-after-after-frameset");
                }
                let kept: String = rest
                    .chars()
                    .filter(|&c| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' '))
                    .collect();
                if !kept.is_empty() {
                    let _ = self.in_body(Tok::Chars(&kept));
                }
                Res::Done
            }
            Tok::Doctype(_) => self.in_body(tok),
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "html" => {
                self.in_body(Tok::Tag(tag))
            }
            Tok::Tag(tag) if tag.kind == TagKind::Start && tag.name == "noframes" => {
                self.in_head(Tok::Tag(tag))
            }
            Tok::Eof => {
                self.stop_parsing();
                Res::Done
            }
            _ => {
                self.err("unexpected-token-after-after-frameset");
                Res::Done
            }
        }
    }

    /// The rules for parsing tokens in foreign content.
    #[allow(clippy::too_many_lines)] // One arm per token rule in the standard.
    fn foreign<'a>(&mut self, tok: Tok<'a>) -> Res<'a> {
        match tok {
            Tok::Null => {
                self.err("unexpected-null-character");
                self.insert_chars("\u{FFFD}");
                Res::Done
            }
            Tok::Chars(s) => {
                self.insert_chars(s);
                if !all_ws(s) {
                    self.frameset_ok = false;
                }
                Res::Done
            }
            Tok::Comment(text) => {
                self.insert_comment(text, None);
                Res::Done
            }
            Tok::Pi(target, data) => {
                self.insert_pi(target, data, None);
                Res::Done
            }
            Tok::Doctype(_) => {
                self.err("unexpected-doctype");
                Res::Done
            }
            Tok::Tag(tag)
                if (tag.kind == TagKind::Start
                    && (breaks_out_of_foreign_content(&tag.name)
                        || (tag.name == "font"
                            && ["color", "face", "size"]
                                .iter()
                                .any(|name| tag.attr(name).is_some()))))
                    || (tag.kind == TagKind::End && matches!(tag.name.as_str(), "br" | "p")) =>
            {
                self.err("html-in-foreign-content");
                while let Some(open) = self.open.last() {
                    let info = &open.info;
                    if info.is_mathml_text_integration_point()
                        || info.html_integration_point
                        || info.name.ns == Namespace::Html
                    {
                        break;
                    }
                    self.pop();
                }
                Res::ReprocessHtml(Tok::Tag(tag))
            }
            Tok::Tag(mut tag) if tag.kind == TagKind::Start => {
                let ns = self
                    .adjusted_current()
                    .map_or(Namespace::Html, |info| info.name.ns);
                if ns == Namespace::MathMl {
                    adjust_mathml_attributes(&mut tag.attrs);
                }
                if ns == Namespace::Svg {
                    if let Some(adjusted) = adjust_svg_tag_name(&tag.name) {
                        tag.name = adjusted.to_string();
                    }
                    adjust_svg_attributes(&mut tag.attrs);
                }
                adjust_foreign_attributes(&mut tag.attrs);
                let self_closing = tag.self_closing;
                let is_script = tag.name == "script";
                self.insert_element(tag, ns);
                if self_closing {
                    if is_script && ns == Namespace::Svg {
                        self.svg_script_end();
                    } else {
                        self.pop();
                    }
                }
                Res::Done
            }
            Tok::Tag(tag) if tag.kind == TagKind::End => {
                if tag.name == "script"
                    && self.open.last().is_some_and(|open| {
                        open.info.name.ns == Namespace::Svg && open.info.name.local == "script"
                    })
                {
                    self.svg_script_end();
                    return Res::Done;
                }
                self.foreign_end_tag(tag)
            }
            Tok::Eof | Tok::Tag(_) => Res::Done,
        }
    }

    fn svg_script_end(&mut self) {
        let script = self.current_handle();
        self.pop();
        if self.opts.scripting_enabled && self.context.is_none() {
            self.pending_script = Some(script);
            self.pause = true;
        }
    }

    fn foreign_end_tag<'a>(&mut self, tag: Tag) -> Res<'a> {
        let mut index = self.open.len() - 1;
        if !self.open[index]
            .info
            .name
            .local
            .eq_ignore_ascii_case(&tag.name)
        {
            self.err("unexpected-end-tag");
        }
        if self.open[index].info.is_html("template") {
            if tag.name == "template" {
                return self.in_head(Tok::Tag(tag));
            }
            return Res::Done;
        }
        loop {
            if index == 0 {
                return Res::Done;
            }
            if self.open[index]
                .info
                .name
                .local
                .eq_ignore_ascii_case(&tag.name)
            {
                while self.open.len() > index {
                    self.pop();
                }
                return Res::Done;
            }
            index -= 1;
            if self.open[index].info.name.ns != Namespace::Html {
                continue;
            }
            if self.open[index].info.is_html("template") {
                if tag.name == "template" {
                    return self.in_head(Tok::Tag(tag));
                }
                return Res::Done;
            }
            return Res::ReprocessHtml(Tok::Tag(tag));
        }
    }
}

fn same_attributes(a: &[Attribute], b: &[Attribute]) -> bool {
    a.len() == b.len() && a.iter().all(|attr| b.contains(attr))
}

/// The document mode a DOCTYPE selects (HTML §13.2.6.4.1).
fn doctype_quirks(doctype: &Doctype) -> QuirksMode {
    if doctype.force_quirks || doctype.name.as_deref() != Some("html") {
        return QuirksMode::Quirks;
    }
    let public = doctype.public_id.as_deref().map(str::to_ascii_lowercase);
    let system = doctype.system_id.as_deref().map(str::to_ascii_lowercase);
    let public_is = |s: &str| public.as_deref() == Some(s);
    let public_starts = |s: &str| public.as_deref().is_some_and(|p| p.starts_with(s));
    if public_is("-//w3o//dtd w3 html strict 3.0//en//")
        || public_is("-/w3c/dtd html 4.0 transitional/en")
        || public_is("html")
        || system.as_deref() == Some("http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd")
        || QUIRKY_PUBLIC_PREFIXES.iter().any(|p| public_starts(p))
        || (system.is_none()
            && (public_starts("-//w3c//dtd html 4.01 frameset//")
                || public_starts("-//w3c//dtd html 4.01 transitional//")))
    {
        return QuirksMode::Quirks;
    }
    if public_starts("-//w3c//dtd xhtml 1.0 frameset//")
        || public_starts("-//w3c//dtd xhtml 1.0 transitional//")
        || (system.is_some()
            && (public_starts("-//w3c//dtd html 4.01 frameset//")
                || public_starts("-//w3c//dtd html 4.01 transitional//")))
    {
        return QuirksMode::LimitedQuirks;
    }
    QuirksMode::NoQuirks
}

impl<S: TreeSink> TokenSink for TreeBuilder<S> {
    fn process_token(&mut self, token: Token<'_>, position: Position) -> SinkResult {
        self.position = position;
        let tok = match token {
            Token::Doctype(doctype) => Tok::Doctype(doctype),
            Token::Tag(tag) => {
                let self_closing_start = tag.kind == TagKind::Start && tag.self_closing;
                let void = self_closing_start && is_void_or_foreign_ack(&tag.name);
                let tok = Tok::Tag(tag);
                if self_closing_start && !void && self.self_closing_unacknowledged_html() {
                    self.err("non-void-html-element-start-tag-with-trailing-solidus");
                }
                tok
            }
            Token::Comment(text) => Tok::Comment(text),
            Token::ProcessingInstruction { target, data } => Tok::Pi(target, data),
            Token::Characters(text) => Tok::Chars(text),
            Token::NullCharacter => Tok::Null,
            Token::Eof => Tok::Eof,
        };
        self.process(tok);
        if self.pause {
            // A script end tag never also switches the tokenizer state.
            self.pause = false;
            return SinkResult::Pause;
        }
        self.next_state
            .take()
            .map_or(SinkResult::Continue, SinkResult::SwitchTo)
    }

    fn adjusted_current_node_in_foreign_content(&self) -> bool {
        self.adjusted_current()
            .is_some_and(|info| info.name.ns != Namespace::Html)
    }

    fn parse_error(&mut self, error: ParseError) {
        self.sink.parse_error(error);
    }
}

impl<S: TreeSink> TreeBuilder<S> {
    /// Whether a self-closing start tag would be processed by HTML rules (foreign elements
    /// acknowledge the flag themselves).
    fn self_closing_unacknowledged_html(&self) -> bool {
        self.adjusted_current()
            .is_none_or(|info| info.name.ns == Namespace::Html)
    }
}

/// Start tags whose self-closing flag the tree builder acknowledges.
fn is_void_or_foreign_ack(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "basefont"
            | "bgsound"
            | "br"
            | "col"
            | "embed"
            | "frame"
            | "hr"
            | "img"
            | "input"
            | "keygen"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
            | "math"
            | "svg"
            | "image"
    )
}
