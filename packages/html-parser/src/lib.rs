//! An owned, spec-compliant WHATWG HTML parser.
//!
//! The pipeline follows the HTML Standard (§13.2):
//!
//! 1. [`encoding`]: the encoding sniffing algorithm and incremental decoders.
//! 2. [`tokenizer`]: every tokenizer state, character references, CDATA, processing
//!    instructions, parse errors with positions.
//! 3. [`tree_builder`]: every insertion mode, the adoption agency algorithm, foster parenting,
//!    templates, foreign content, quirks mode, script pauses and fragment parsing.
//! 4. A [`TreeSink`] receives the tree; [`Dom`] is a small owned arena implementation.
//! 5. [`serialize`]: the HTML fragment serialization algorithm (`innerHTML`).
//!
//! [`Parser`] streams: feed bytes (or strings) in any pieces and call [`Parser::finish`].
//!
//! ```
//! use bmux_html_parser::{Dom, ParseOpts, parse_document, serialize::serialize_children};
//!
//! let dom = parse_document(Dom::new(), b"<p>Hello <b>world", ParseOpts::default());
//! let html = serialize_children(&dom, dom.root(), Default::default());
//! assert_eq!(html, "<html><head></head><body><p>Hello <b>world</b></p></body></html>");
//! ```

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod dom;
mod driver;
pub mod encoding;
pub mod serialize;
mod sink;
pub mod tokenizer;
pub mod tree_builder;
mod types;

pub use dom::{Dom, NodeData, NodeId};
pub use driver::{
    ParseOpts, ParseStatus, Parser, parse_document, parse_document_str, parse_fragment,
};
pub use sink::{ElementFlags, TreeSink};
pub use tokenizer::{
    Doctype, RunResult, SinkResult, State, Tag, TagKind, Token, TokenSink, Tokenizer, TokenizerOpts,
};
pub use tree_builder::{InsertionMode, MAX_DEPTH, TreeBuilder, TreeBuilderOpts};
pub use types::{
    AttrName, Attribute, LocalName, Namespace, ParseError, Position, QualName, QuirksMode,
};

/// Parse `input` as a whole document and as a `<div>` fragment, and serialize both; a
/// fuzzing and smoke-test entry point that must never panic.
#[must_use]
pub fn fuzz_parse(input: &[u8]) -> String {
    let dom = parse_document(Dom::new(), input, ParseOpts::default());
    let text = String::from_utf8_lossy(input);
    let (fragment, root) = parse_fragment(
        Dom::new(),
        &QualName::html("div"),
        &[],
        &text,
        ParseOpts::default(),
    );
    let opts = serialize::SerializeOpts::default();
    let mut out = serialize::serialize_children(&dom, dom.root(), opts);
    out.push_str(&serialize::serialize_children(&fragment, root, opts));
    out
}
