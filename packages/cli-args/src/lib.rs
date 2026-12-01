#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

//! Command-line declaration, parsing, help and error text for bmux.
//!
//! A command line is parsed against a tree of [`Command`]s holding [`Arg`]
//! declarations. Static commands are declared once with [`args!`],
//! [`subcommands!`] and [`value_enum!`], which also decode parsed values
//! into typed structs; plugins add commands to the same tree at runtime.
//! Help and errors are laid out for a 100-column page without colour.

mod command;
mod doc;
mod error;
mod help;
mod macros;
mod matches;
mod parse;
mod style;
mod suggest;
mod typed;
mod usage;
mod validate;

pub use command::{Action, Arg, Command, PossibleValue, Rejection, Str, ValueCheck, ValueParse};
pub use error::{Error, ErrorKind};
pub use matches::{Matches, ValueSource};
pub use parse::EXTERNAL_ID;
pub use style::{Paint, colour_wanted};
pub use typed::{
    Args, Field, Parser, Subcommand, SubcommandField, Value, ValueEnum, kebab_case, kebab_eq,
};
