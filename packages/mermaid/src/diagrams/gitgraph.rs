//! `gitGraph`: not implemented yet.

use crate::config::Config;
use crate::error::{ParseError, ParseResult};
use crate::layout::Metrics;
use crate::scene::Scene;
use crate::source::Preprocessed;

/// A parsed `gitGraph`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitGraph {}

/// Parse a `gitGraph`.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<GitGraph> {
    Err(ParseError::new(pre.keyword_span, "the `gitGraph` diagram type is not supported yet"))
}

/// Lay out a `gitGraph`.
#[must_use]
pub fn layout(_diagram: &GitGraph, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    Scene {
        units: metrics.units,
        ..Scene::default()
    }
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(_diagram: &GitGraph) -> usize {
    0
}
