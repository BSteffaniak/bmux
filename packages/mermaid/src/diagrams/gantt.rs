//! `gantt`: not implemented yet.

use crate::config::Config;
use crate::error::{ParseError, ParseResult};
use crate::layout::Metrics;
use crate::scene::Scene;
use crate::source::Preprocessed;

/// A parsed `gantt`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Gantt {}

/// Parse a `gantt`.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<Gantt> {
    Err(ParseError::new(pre.keyword_span, "the `gantt` diagram type is not supported yet"))
}

/// Lay out a `gantt`.
#[must_use]
pub fn layout(_diagram: &Gantt, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    Scene {
        units: metrics.units,
        ..Scene::default()
    }
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(_diagram: &Gantt) -> usize {
    0
}
