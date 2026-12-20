//! `xychart-beta`: not implemented yet.

use crate::config::Config;
use crate::error::{ParseError, ParseResult};
use crate::layout::Metrics;
use crate::scene::Scene;
use crate::source::Preprocessed;

/// A parsed `xychart-beta`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct XyChart {}

/// Parse a `xychart-beta`.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<XyChart> {
    Err(ParseError::new(pre.keyword_span, "the `xychart-beta` diagram type is not supported yet"))
}

/// Lay out a `xychart-beta`.
#[must_use]
pub fn layout(_diagram: &XyChart, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    Scene {
        units: metrics.units,
        ..Scene::default()
    }
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(_diagram: &XyChart) -> usize {
    0
}
