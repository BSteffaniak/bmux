//! An owned CSS engine: CSS Syntax Level 3, Selectors Level 4, the cascade, and computed
//! values.
//!
//! The crate is backend neutral. It knows nothing about terminals or any document model: the
//! host exposes its tree through [`selectors::Element`] (and [`stylist::StyledElement`]) and
//! receives strongly typed [`properties::ComputedValues`].
//!
//! * [`syntax`]: tokenizer, component values, rules and declarations, with error recovery.
//! * [`selectors`]: parsing, specificity, matching and a bloom filter fast path.
//! * [`media`] and [`supports`]: conditional rules.
//! * [`stylesheet`]: the rule model (`@media`, `@supports`, `@layer`, `@container`, `@import`,
//!   `@font-face`, `@keyframes`, `@property`, nesting).
//! * [`values`] and [`properties`]: typed values, `calc()`, colours, custom properties,
//!   shorthands and computed values.
//! * [`cascade`] and [`stylist`]: the cascade, rule indexing, restyle and invalidation.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod cascade;
pub mod math;
pub mod media;
mod names;
pub mod page;
pub mod properties;
pub mod selectors;
mod split;
pub mod stylesheet;
pub mod stylist;
pub mod supports;
pub mod syntax;
pub mod ua;
pub mod values;

pub use cascade::FontMetricsProvider;
pub use media::Device;
pub use properties::ComputedValues;
pub use split::{ParsedPart, SheetPart, split_stylesheet};
pub use stylesheet::{Origin, ParseOptions, Stylesheet};
pub use stylist::{ElementStyles, RestyleHint, SiblingReach, StyleMap, StyledElement, Stylist};

#[cfg(test)]
mod test_tree;
