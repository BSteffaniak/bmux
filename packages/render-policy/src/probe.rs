//! What the separate `bmux-gpu-probe` executable prints, one JSON value per line.

use crate::AdapterInfo;
use serde::{Deserialize, Serialize};

/// One line of the probe's output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeLine {
    /// Every adapter. Always the first line.
    Adapters(Vec<AdapterInfo>),
    /// The adapter at this index is about to be checked; if nothing follows, it crashed the
    /// probe.
    Checking(usize),
    /// The adapter was checked.
    Checked {
        /// Which.
        index: usize,
        /// What was wrong, if anything.
        failure: Option<String>,
    },
}
