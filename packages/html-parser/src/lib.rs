//! An owned, spec-compliant WHATWG HTML parser.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod encoding;
pub mod tokenizer;
mod types;

pub use tokenizer::{
    Doctype, RunResult, SinkResult, State, Tag, TagKind, Token, TokenSink, Tokenizer, TokenizerOpts,
};
pub use types::{AttrName, Attribute, Namespace, ParseError, Position, QualName, QuirksMode};
