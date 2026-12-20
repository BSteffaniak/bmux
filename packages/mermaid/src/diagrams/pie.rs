//! `pie`: not implemented yet.

use crate::config::Config;
use crate::error::{ParseError, ParseResult};
use crate::layout::Metrics;
use crate::scene::Scene;
use crate::source::Preprocessed;

/// A parsed `pie`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Pie {}

/// Parse a `pie`.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<Pie> {
    Err(ParseError::new(pre.keyword_span, "the `pie` diagram type is not supported yet"))
}

/// Lay out a `pie`.
#[must_use]
pub fn layout(_diagram: &Pie, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    Scene {
        units: metrics.units,
        ..Scene::default()
    }
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(_diagram: &Pie) -> usize {
    0
}
