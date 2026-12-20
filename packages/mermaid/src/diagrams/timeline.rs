//! `timeline`: not implemented yet.

use crate::config::Config;
use crate::error::{ParseError, ParseResult};
use crate::layout::Metrics;
use crate::scene::Scene;
use crate::source::Preprocessed;

/// A parsed `timeline`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Timeline {}

/// Parse a `timeline`.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<Timeline> {
    Err(ParseError::new(pre.keyword_span, "the `timeline` diagram type is not supported yet"))
}

/// Lay out a `timeline`.
#[must_use]
pub fn layout(_diagram: &Timeline, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    Scene {
        units: metrics.units,
        ..Scene::default()
    }
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(_diagram: &Timeline) -> usize {
    0
}
