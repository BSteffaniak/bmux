//! Parsing into the page's `bmux_dom` arena with pauses at parser-inserted scripts.
//!
//! `bmux_dom`'s [`DomSink`] borrows the arena, but a paused parser must outlive the call
//! that started it (the script engine runs between pauses). [`OwnedSink`] owns the arena
//! while the parser runs and builds through a short-lived [`DomSink`] per call; the page
//! moves the arena in for each parsing step and back out at each pause.

use std::sync::Arc;

use bmux_dom::{Dom as Arena, DomSink, NodeId as Id};
use bmux_html_parser::{
    Attribute, ElementFlags, ParseError, ParseOpts, ParseStatus, Parser, QualName, QuirksMode,
    TreeBuilderOpts, TreeSink,
};

use crate::early::{Source, Taken};

/// A tree sink that owns the arena it builds into.
#[derive(Debug, Default)]
pub struct OwnedSink {
    /// The arena (empty while the page holds it between parsing steps).
    pub dom: Arena,
    document: Option<Id>,
}

impl OwnedSink {
    fn sink(&mut self) -> DomSink<'_> {
        let document = self.document.unwrap_or_else(|| self.dom.document());
        DomSink::new(&mut self.dom, document)
    }
}

impl TreeSink for OwnedSink {
    type Handle = Id;

    fn document(&self) -> Id {
        self.document.unwrap_or_else(|| self.dom.document())
    }

    fn create_element(&mut self, name: QualName, attrs: Vec<Attribute>, flags: ElementFlags) -> Id {
        self.sink().create_element(name, attrs, flags)
    }

    fn create_comment(&mut self, text: &str) -> Id {
        self.sink().create_comment(text)
    }

    fn create_processing_instruction(&mut self, target: &str, data: &str) -> Id {
        self.sink().create_processing_instruction(target, data)
    }

    fn append_doctype(&mut self, name: &str, public_id: &str, system_id: &str) {
        self.sink().append_doctype(name, public_id, system_id);
    }

    fn insert(&mut self, parent: &Id, before: Option<&Id>, child: &Id) {
        self.sink().insert(parent, before, child);
    }

    fn insert_text(&mut self, parent: &Id, before: Option<&Id>, text: &str) {
        self.sink().insert_text(parent, before, text);
    }

    fn parent(&self, node: &Id) -> Option<Id> {
        self.dom.parent(*node)
    }

    fn same_node(&self, a: &Id, b: &Id) -> bool {
        a == b
    }

    fn template_contents(&self, template: &Id) -> Id {
        self.dom
            .node(*template)
            .element()
            .and_then(|data| data.template_contents)
            .unwrap_or(*template)
    }

    fn add_attributes_if_missing(&mut self, element: &Id, attrs: Vec<Attribute>) {
        self.sink().add_attributes_if_missing(element, attrs);
    }

    fn remove_from_parent(&mut self, node: &Id) {
        self.sink().remove_from_parent(node);
    }

    fn reparent_children(&mut self, from: &Id, to: &Id) {
        self.sink().reparent_children(from, to);
    }

    fn set_quirks_mode(&mut self, mode: QuirksMode) {
        self.sink().set_quirks_mode(mode);
    }

    fn parse_error(&mut self, error: ParseError) {
        let _ = error;
    }

    fn element_popped(&mut self, element: &Id) {
        self.sink().element_popped(element);
    }

    fn associate_with_form(&mut self, element: &Id, form: &Id) {
        self.sink().associate_with_form(element, form);
    }

    fn mark_script_already_started(&mut self, script: &Id) {
        self.sink().mark_script_already_started(script);
    }
}

/// A document parse that pauses at parser-inserted scripts.
pub struct PausingParser {
    parser: Parser<OwnedSink>,
    /// Where the rest of the source comes from.
    source: Option<Arc<Source>>,
    /// Whether the parser stopped because the rest of its source did not come yet.
    is_starved: bool,
    finished: bool,
}

impl std::fmt::Debug for PausingParser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PausingParser")
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

/// Parse options for a page: scripting decides how `<noscript>` parses.
pub fn options(scripting: bool) -> ParseOpts {
    ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: scripting,
            ..TreeBuilderOpts::default()
        },
        ..ParseOpts::default()
    }
}

impl PausingParser {
    /// A parser for `source`, building into a fresh arena held by the caller.
    pub fn new(source: &str, scripting: bool, dom: &mut Arena) -> (Self, Option<Id>) {
        let mut parser = Self {
            parser: Parser::new(OwnedSink::default(), options(scripting)),
            source: None,
            is_starved: false,
            finished: false,
        };
        let document = dom.document();
        parser.parser.sink_mut().document = Some(document);
        let pause = parser.step(dom, |p| p.feed_str(source));
        (parser, pause)
    }

    /// [`Self::new`] for a `source` that still comes.
    pub fn coming(source: Arc<Source>, scripting: bool, dom: &mut Arena) -> (Self, Option<Id>) {
        let mut parser = Self {
            parser: Parser::new(OwnedSink::default(), options(scripting)),
            source: Some(source),
            is_starved: false,
            finished: false,
        };
        let document = dom.document();
        parser.parser.sink_mut().document = Some(document);
        let pause = parser.step(dom, |p| p.feed_str(""));
        (parser, pause)
    }

    /// Whether the parser stopped only as far as its source came.
    pub const fn is_starved(&self) -> bool {
        self.is_starved
    }

    /// Whether the parser would go on: there is more of the source, or its end.
    pub fn has_news(&self) -> bool {
        self.source.as_ref().is_none_or(|source| source.has_news())
    }

    /// Waits until all of the source came.
    pub fn wait_for_source(&self) {
        if let Some(source) = &self.source {
            source.wait_for_end();
        }
    }

    /// Whether parsing reached the end of the document.
    pub const fn done(&self) -> bool {
        self.finished
    }

    /// Insert `markup` at the insertion point (`document.write` while a script runs).
    pub fn write(&mut self, markup: &str) {
        self.parser.document_write(markup);
    }

    /// The line that the script the parser waits for ends on (see [`Parser::line`]).
    pub fn line(&mut self) -> Option<u32> {
        self.parser.line()
    }

    /// Continue to the next script pause (its element), or the end of what came (`None`):
    /// that of the document if it is [`Self::done`].
    pub fn resume(&mut self, dom: &mut Arena) -> Option<Id> {
        if self.finished {
            return None;
        }
        self.step(dom, Parser::resume)
    }

    fn step(
        &mut self,
        dom: &mut Arena,
        run: impl FnOnce(&mut Parser<OwnedSink>) -> ParseStatus<Id>,
    ) -> Option<Id> {
        self.is_starved = false;
        std::mem::swap(&mut self.parser.sink_mut().dom, dom);
        let mut status = run(&mut self.parser);
        loop {
            match status {
                ParseStatus::NeedInput => {
                    match self.source.as_ref().map_or(Taken::End, |s| s.take()) {
                        Taken::Piece(piece) => status = self.parser.feed_str(&piece),
                        Taken::End => status = self.parser.finish(),
                        Taken::NotYet => {
                            self.is_starved = true;
                            std::mem::swap(&mut self.parser.sink_mut().dom, dom);
                            return None;
                        }
                    }
                }
                // (Cut off by the memory limit, it does not run.)
                ParseStatus::Script(_) if self.parser.sink_mut().dom.memory_full() => {
                    status = self.parser.resume();
                }
                ParseStatus::Script(script) => {
                    std::mem::swap(&mut self.parser.sink_mut().dom, dom);
                    return Some(script);
                }
                ParseStatus::Done => {
                    self.finished = true;
                    std::mem::swap(&mut self.parser.sink_mut().dom, dom);
                    return None;
                }
            }
        }
    }
}
