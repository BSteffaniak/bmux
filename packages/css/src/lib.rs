//! An owned CSS engine: CSS Syntax Level 3, Selectors Level 4, the cascade, and computed
//! values.
//!
//! The crate is backend neutral. It knows nothing about terminals or any document model: the
//! host exposes its tree through the [`selectors::Element`] trait and receives strongly typed
//! [`ComputedValues`].

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod math;
pub mod media;
pub mod selectors;
pub mod syntax;
pub mod values;

#[cfg(test)]
mod test_tree;
