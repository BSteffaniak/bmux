//! What became of each test in a suite run.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Pass,
    Fail,
    /// Failed in the way the suite records for the terminal it was told it runs on (esctest2's
    /// `knownBug` for xterm).
    KnownBug,
    /// Not run: it needs a capability the suite was told the terminal lacks.
    Skip,
}

impl Outcome {
    pub const ALL: [Self; 4] = [Self::Pass, Self::Fail, Self::KnownBug, Self::Skip];

    const fn name(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::KnownBug => "known-bug",
            Self::Skip => "skip",
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Each test's outcome, by test name.
pub type Results = BTreeMap<String, Outcome>;

/// How many tests had `outcome`.
pub fn count(results: &Results, outcome: Outcome) -> usize {
    results.values().filter(|&&each| each == outcome).count()
}

/// `N pass, N fail, ...` for every outcome.
pub fn summary(results: &Results) -> String {
    Outcome::ALL
        .iter()
        .map(|&outcome| format!("{} {outcome}", count(results, outcome)))
        .collect::<Vec<_>>()
        .join(", ")
}
