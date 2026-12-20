//! `erDiagram`: not implemented yet.

use crate::config::Config;
use crate::error::{ParseError, ParseResult};
use crate::layout::Metrics;
use crate::scene::Scene;
use crate::source::Preprocessed;

/// A parsed `erDiagram`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ErDiagram {}

/// Parse a `erDiagram`.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<ErDiagram> {
    Err(ParseError::new(pre.keyword_span, "the `erDiagram` diagram type is not supported yet"))
}

/// Lay out a `erDiagram`.
#[must_use]
pub fn layout(_diagram: &ErDiagram, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    Scene {
        units: metrics.units,
        ..Scene::default()
    }
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(_diagram: &ErDiagram) -> usize {
    0
}
