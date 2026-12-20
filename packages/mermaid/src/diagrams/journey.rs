//! `journey`: not implemented yet.

use crate::config::Config;
use crate::error::{ParseError, ParseResult};
use crate::layout::Metrics;
use crate::scene::Scene;
use crate::source::Preprocessed;

/// A parsed `journey`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Journey {}

/// Parse a `journey`.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<Journey> {
    Err(ParseError::new(pre.keyword_span, "the `journey` diagram type is not supported yet"))
}

/// Lay out a `journey`.
#[must_use]
pub fn layout(_diagram: &Journey, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    Scene {
        units: metrics.units,
        ..Scene::default()
    }
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(_diagram: &Journey) -> usize {
    0
}
