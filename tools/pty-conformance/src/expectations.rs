//! The checked-in outcome of every test of a suite (`expectations/<suite>.toml`), and why each
//! failing one fails. A run must match it exactly: a new failure and a newly passing test both
//! fail the gate, until the file is blessed (`BMUX_BLESS=1`) to the run's outcomes.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::outcome::{Outcome, Results};

/// Written at the top of a blessed file (TOML keeps no comments through a rewrite).
const HEADER: &str = "\
# Expected outcome of each test; rewritten by `BMUX_BLESS=1` (see the README).
# Every `fail` needs a `[reasons]` entry; reasons of tests that still fail survive a bless.

";

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expectations {
    outcomes: Results,
    #[serde(default)]
    reasons: BTreeMap<String, String>,
}

/// A test whose outcome differs from its expectation (`None`: not in that run or file).
#[derive(Debug, PartialEq, Eq)]
pub struct Change<'a> {
    pub name: &'a str,
    pub expected: Option<Outcome>,
    pub actual: Option<Outcome>,
}

impl fmt::Display for Change<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show =
            |outcome: Option<Outcome>| outcome.map_or("absent".to_owned(), |o| o.to_string());
        write!(
            f,
            "{}: expected {}, got {}",
            self.name,
            show(self.expected),
            show(self.actual)
        )
    }
}

impl Expectations {
    /// The expectations in `path`; none if it does not exist yet (a first bless writes it).
    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(text) => bmux_toml::from_str(&text)
                .map_err(|err| format!("parse expectations {}: {err}", path.display())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(format!("read expectations {}: {err}", path.display())),
        }
    }

    pub fn write(&self, path: &Path) -> Result<(), String> {
        let body = bmux_toml::to_string_pretty(self)
            .map_err(|err| format!("serialize expectations: {err}"))?;
        fs::write(path, format!("{HEADER}{body}"))
            .map_err(|err| format!("write expectations {}: {err}", path.display()))
    }

    /// Every test whose outcome in `results` is not the expected one, by name.
    pub fn changes<'a>(&'a self, results: &'a Results) -> Vec<Change<'a>> {
        let mut names: Vec<&str> = self
            .outcomes
            .keys()
            .chain(results.keys())
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        names.dedup();
        names
            .into_iter()
            .map(|name| Change {
                name,
                expected: self.outcomes.get(name).copied(),
                actual: results.get(name).copied(),
            })
            .filter(|change| change.expected != change.actual)
            .collect()
    }

    /// Problems with the reasons: a failing test without one, or one for a test that does not
    /// fail.
    pub fn reason_problems(&self) -> Vec<String> {
        let unexplained = self
            .outcomes
            .iter()
            .filter(|&(name, &outcome)| {
                outcome == Outcome::Fail && !self.reasons.contains_key(name)
            })
            .map(|(name, _)| format!("{name}: fails without a reason"));
        let stale = self
            .reasons
            .keys()
            .filter(|&name| self.outcomes.get(name) != Some(&Outcome::Fail))
            .map(|name| format!("{name}: has a reason but does not fail"));
        unexplained.chain(stale).collect()
    }

    /// These expectations moved to `results`, keeping the reasons of tests that still fail.
    pub fn blessed(&self, results: &Results) -> Self {
        let reasons = self
            .reasons
            .iter()
            .filter(|&(name, _)| results.get(name) == Some(&Outcome::Fail))
            .map(|(name, reason)| (name.clone(), reason.clone()))
            .collect();
        Self {
            outcomes: results.clone(),
            reasons,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results(entries: &[(&str, Outcome)]) -> Results {
        entries
            .iter()
            .map(|&(name, outcome)| (name.to_owned(), outcome))
            .collect()
    }

    fn expectations(entries: &[(&str, Outcome)], reasons: &[(&str, &str)]) -> Expectations {
        Expectations {
            outcomes: results(entries),
            reasons: reasons
                .iter()
                .map(|&(name, reason)| (name.to_owned(), reason.to_owned()))
                .collect(),
        }
    }

    #[test]
    fn reports_changes_in_both_directions_and_absent_tests() {
        let expected = expectations(
            &[
                ("a", Outcome::Pass),
                ("b", Outcome::Fail),
                ("c", Outcome::Skip),
                ("gone", Outcome::Pass),
            ],
            &[("b", "why")],
        );
        let run = results(&[
            ("a", Outcome::Fail),
            ("b", Outcome::Pass),
            ("c", Outcome::Skip),
            ("new", Outcome::Pass),
        ]);
        let changes: Vec<String> = expected
            .changes(&run)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            changes,
            [
                "a: expected pass, got fail",
                "b: expected fail, got pass",
                "gone: expected pass, got absent",
                "new: expected absent, got pass",
            ]
        );
    }

    #[test]
    fn bless_keeps_reasons_only_for_tests_still_failing() {
        let expected = expectations(
            &[("a", Outcome::Fail), ("b", Outcome::Fail)],
            &[("a", "still"), ("b", "fixed")],
        );
        let run = results(&[
            ("a", Outcome::Fail),
            ("b", Outcome::Pass),
            ("c", Outcome::Fail),
        ]);
        let blessed = expected.blessed(&run);
        assert_eq!(
            blessed,
            expectations(
                &[
                    ("a", Outcome::Fail),
                    ("b", Outcome::Pass),
                    ("c", Outcome::Fail)
                ],
                &[("a", "still")],
            )
        );
        assert_eq!(blessed.reason_problems(), ["c: fails without a reason"]);
    }

    #[test]
    fn flags_a_reason_for_a_test_that_does_not_fail() {
        let expected = expectations(&[("a", Outcome::Pass)], &[("a", "stale")]);
        assert_eq!(
            expected.reason_problems(),
            ["a: has a reason but does not fail"]
        );
    }

    #[test]
    fn round_trips_through_the_file_format() {
        let expected = expectations(
            &[("X.test_a", Outcome::KnownBug), ("X.test_b", Outcome::Fail)],
            &[("X.test_b", "why")],
        );
        let text = format!(
            "{HEADER}{}",
            bmux_toml::to_string_pretty(&expected).unwrap()
        );
        assert_eq!(
            bmux_toml::from_str::<Expectations>(&text).unwrap(),
            expected
        );
    }
}
