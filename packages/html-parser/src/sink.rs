//! The interface the tree builder builds a document through.

use crate::types::{Attribute, ParseError, QualName, QuirksMode};

/// Facts about an element known when it is created.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ElementFlags {
    /// The element is an HTML `template`; the sink must give it a template contents
    /// fragment ([`TreeSink::template_contents`]).
    pub template: bool,
    /// The element is a `MathML` `annotation-xml` whose `encoding` makes it an HTML
    /// integration point.
    pub mathml_annotation_xml_integration_point: bool,
}

/// A document tree the parser builds. Handles are cheap references to nodes (an index,
/// `Rc`, ...).
///
/// Nodes the parser creates start detached; [`TreeSink::insert`] attaches them. Inserting a
/// node that already has a parent moves it, as DOM insertion does.
pub trait TreeSink {
    /// A reference to a node.
    type Handle: Clone;

    /// The document node.
    fn document(&self) -> Self::Handle;

    /// Create a detached element.
    fn create_element(
        &mut self,
        name: QualName,
        attrs: Vec<Attribute>,
        flags: ElementFlags,
    ) -> Self::Handle;

    /// Create a detached comment.
    fn create_comment(&mut self, text: &str) -> Self::Handle;

    /// Create a detached processing instruction.
    fn create_processing_instruction(&mut self, target: &str, data: &str) -> Self::Handle;

    /// Append a DOCTYPE to the document. Missing identifiers are passed as empty strings.
    fn append_doctype(&mut self, name: &str, public_id: &str, system_id: &str);

    /// Insert `child` into `parent` before `before` (or at the end), moving it if it is
    /// attached elsewhere.
    fn insert(
        &mut self,
        parent: &Self::Handle,
        before: Option<&Self::Handle>,
        child: &Self::Handle,
    );

    /// Insert text into `parent` before `before` (or at the end). When the node before the
    /// insertion point is a text node, append to it instead of creating a node.
    fn insert_text(&mut self, parent: &Self::Handle, before: Option<&Self::Handle>, text: &str);

    /// A node's parent.
    fn parent(&self, node: &Self::Handle) -> Option<Self::Handle>;

    /// Whether two handles refer to the same node.
    fn same_node(&self, a: &Self::Handle, b: &Self::Handle) -> bool;

    /// A template element's template contents (a document fragment).
    fn template_contents(&self, template: &Self::Handle) -> Self::Handle;

    /// Add each attribute the element does not already have (for repeated `<html>` and
    /// `<body>` start tags).
    fn add_attributes_if_missing(&mut self, element: &Self::Handle, attrs: Vec<Attribute>);

    /// Detach a node from its parent, if it has one.
    fn remove_from_parent(&mut self, node: &Self::Handle);

    /// Move all of `from`'s children to the end of `to`.
    fn reparent_children(&mut self, from: &Self::Handle, to: &Self::Handle);

    /// Set the document's mode.
    fn set_quirks_mode(&mut self, mode: QuirksMode);

    /// A parse error (tokenizer or tree construction).
    fn parse_error(&mut self, error: ParseError) {
        let _ = error;
    }

    /// The parser is done with an element's children (it was popped off the stack of open
    /// elements): *finish parsing the children of an element*.
    fn element_popped(&mut self, element: &Self::Handle) {
        let _ = element;
    }

    /// Associate a form-associated element with the form the form element pointer names.
    fn associate_with_form(&mut self, element: &Self::Handle, form: &Self::Handle) {
        let _ = (element, form);
    }

    /// Set a script element's *already started* flag (scripts parsed by the fragment parser,
    /// or cut off by the end of the input, never run).
    fn mark_script_already_started(&mut self, script: &Self::Handle) {
        let _ = script;
    }
}
