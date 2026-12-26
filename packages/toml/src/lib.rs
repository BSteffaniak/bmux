//! TOML for BMUX: reading configuration and plugin manifests, writing them back, and editing
//! files in place without disturbing their comments and layout.
//!
//! - [`from_str`] reads any serde type from TOML text. Errors show the line, column and text
//!   of the problem.
//! - [`to_string`] and [`to_string_pretty`] write any serde type as a TOML document.
//! - [`Value`] and [`Table`] hold TOML data without a fixed type; [`to_value`] and
//!   [`from_value`] convert between them and serde types.
//! - [`locate()`] finds where a key or array item is written in a document.
//! - [`edit::Document`] edits a TOML file while keeping everything not edited byte for byte.
//!
//! The reader accepts TOML 1.1: newlines and trailing commas in inline tables, `\e` and `\xHH`
//! escapes, and times without seconds, besides all of TOML 1.0.

mod datetime;
mod decode;
pub mod edit;
mod error;
mod lexer;
mod locate;
mod parser;
mod serde_support;
mod span;
mod tree;
mod value;
mod write;

pub use datetime::{Date, Datetime, DatetimeParseError, Offset, Time};
pub use error::Error;
pub use locate::{PathPart, locate};
pub use serde_support::{
    SerializeError, convert, from_str, from_value, to_string, to_string_pretty, to_value,
};
pub use tree::line_of;
pub use value::{Array, Index, Table, Value};
