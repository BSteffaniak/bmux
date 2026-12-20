//! An owned ECMAScript engine.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod ast;
pub mod lexer;
pub mod parser;
pub mod regexp;
pub mod string;
pub mod unicode;
