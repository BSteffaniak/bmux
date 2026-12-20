//! `sequenceDiagram`: not implemented yet.

use crate::config::Config;
use crate::error::{ParseError, ParseResult};
use crate::layout::Metrics;
use crate::scene::Scene;
use crate::source::Preprocessed;

/// A parsed `sequenceDiagram`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SequenceDiagram {}

/// Parse a `sequenceDiagram`.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<SequenceDiagram> {
    Err(ParseError::new(pre.keyword_span, "the `sequenceDiagram` diagram type is not supported yet"))
}

/// Lay out a `sequenceDiagram`.
#[must_use]
pub fn layout(_diagram: &SequenceDiagram, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    Scene {
        units: metrics.units,
        ..Scene::default()
    }
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(_diagram: &SequenceDiagram) -> usize {
    0
}
