//! `quadrantChart`: not implemented yet.

use crate::config::Config;
use crate::error::{ParseError, ParseResult};
use crate::layout::Metrics;
use crate::scene::Scene;
use crate::source::Preprocessed;

/// A parsed `quadrantChart`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QuadrantChart {}

/// Parse a `quadrantChart`.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<QuadrantChart> {
    Err(ParseError::new(pre.keyword_span, "the `quadrantChart` diagram type is not supported yet"))
}

/// Lay out a `quadrantChart`.
#[must_use]
pub fn layout(_diagram: &QuadrantChart, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    Scene {
        units: metrics.units,
        ..Scene::default()
    }
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(_diagram: &QuadrantChart) -> usize {
    0
}
