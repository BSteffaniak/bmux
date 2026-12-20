//! `stateDiagram-v2`: not implemented yet.

use crate::config::Config;
use crate::error::{ParseError, ParseResult};
use crate::layout::Metrics;
use crate::scene::Scene;
use crate::source::Preprocessed;

/// A parsed `stateDiagram-v2`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StateDiagram {}

/// Parse a `stateDiagram-v2`.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<StateDiagram> {
    Err(ParseError::new(pre.keyword_span, "the `stateDiagram-v2` diagram type is not supported yet"))
}

/// Lay out a `stateDiagram-v2`.
#[must_use]
pub fn layout(_diagram: &StateDiagram, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    Scene {
        units: metrics.units,
        ..Scene::default()
    }
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(_diagram: &StateDiagram) -> usize {
    0
}
