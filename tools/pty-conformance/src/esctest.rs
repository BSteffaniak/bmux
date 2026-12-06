//! Reads an esctest2 log (`--logfile`), whose lines come from `RunTest` and `RunTests` in
//! `esctest/esctest.py`: each test is announced, then settled by the first outcome line after
//! it (a test may log lines of its own in between), and the run ends with a count of each.

use crate::outcome::{Outcome, Results, count};

const TEST_START: &str = "Run test: ";
const PASSED: &str = "Passed.";
/// A `knownBug` test failed as recorded for the expected terminal.
const KNOWN_BUG: &str = "Fails as expected: ";
/// An `InsufficientVTLevel` test, not run.
const SKIPPED: &str = "Skipped because terminal lacks requisite capability: ";
/// `*** TEST <name> FAILED:`
const FAILED_PREFIX: &str = "*** TEST ";
const FAILED_SUFFIX: &str = " FAILED:";
/// `*** <n> tests passed, <n> known bugs, <n> TESTS FAILED ***` (or `<n> tests failed`).
const TOTALS_PREFIX: &str = "*** ";
const TOTALS_SUFFIX: &str = " ***";

/// Each test's outcome. The log must be complete (end with its totals), and its totals must
/// agree with the tests read: esctest2 counts skipped tests among its known bugs.
pub fn parse(log: &str) -> Result<Results, String> {
    let mut results = Results::new();
    let mut running: Option<&str> = None;
    let mut totals = None;
    for line in log.lines() {
        if let Some(name) = line.strip_prefix(TEST_START) {
            if let Some(unsettled) = running.replace(name) {
                return Err(format!("esctest log: {unsettled} has no outcome"));
            }
        } else if let Some(name) = running
            && let Some(outcome) = outcome_line(line, name)
        {
            results.insert(name.to_owned(), outcome);
            running = None;
        } else if running.is_none()
            && let Some(parsed) = totals_line(line)
        {
            totals = Some(parsed);
        }
    }
    if let Some(unsettled) = running {
        return Err(format!("esctest log ends inside {unsettled}"));
    }
    let Some((passed, known, failed)) = totals else {
        return Err("esctest log has no totals: the run did not finish".to_owned());
    };
    let read = (
        count(&results, Outcome::Pass),
        count(&results, Outcome::KnownBug) + count(&results, Outcome::Skip),
        count(&results, Outcome::Fail),
    );
    if read != (passed, known, failed) {
        return Err(format!(
            "esctest totals (passed, known bugs, failed) {:?} disagree with the tests read {read:?}",
            (passed, known, failed)
        ));
    }
    Ok(results)
}

fn outcome_line(line: &str, name: &str) -> Option<Outcome> {
    if line == PASSED {
        Some(Outcome::Pass)
    } else if line.starts_with(KNOWN_BUG) {
        Some(Outcome::KnownBug)
    } else if line.starts_with(SKIPPED) {
        Some(Outcome::Skip)
    } else if line
        .strip_prefix(FAILED_PREFIX)?
        .strip_suffix(FAILED_SUFFIX)?
        == name
    {
        Some(Outcome::Fail)
    } else {
        None
    }
}

/// The run's (passed, known bugs, failed) counts.
fn totals_line(line: &str) -> Option<(usize, usize, usize)> {
    let body = line
        .strip_prefix(TOTALS_PREFIX)?
        .strip_suffix(TOTALS_SUFFIX)?;
    let mut counts = body.split(", ").map(|part| {
        part.split_once(' ')
            .and_then(|(number, _)| number.parse().ok())
    });
    let parsed = (counts.next()??, counts.next()??, counts.next()??);
    counts.next().is_none().then_some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shaped as esctest2 writes it: a test's own lines before its outcome, a failure's
    /// traceback after.
    const LOG: &str = "\
Reading X window info for 0x0
Run test: BSTests.test_BS_Basic
Passed.

Run test: BSTests.test_BS_Wraps
*** TEST BSTests.test_BS_Wraps FAILED:
Traceback (most recent call last):
esctypes.TestFailure: Test failed: expected 'Point(x=80, y=2)' but got 'Point(x=1, y=3)'

Run test: INDTests.test_IND_8bit
EXPECTED FAILURE (MISSING OPTION): esctypes.TestFailure: Test failed: expected '4' but got '3'
Fails as expected: 8-bit controls are disabled

Run test: CUPTests.test_CUP_DECOM
Skipped because terminal lacks requisite capability: Terminal implements VT level 2 but 4 is needed.

*** 1 test passed, 2 known bugs, 1 TEST FAILED ***
Failing tests:
BSTests.test_BS_Wraps
";

    #[test]
    fn reads_each_outcome_and_checks_the_totals() {
        let results = parse(LOG).unwrap();
        let expected: Results = [
            ("BSTests.test_BS_Basic", Outcome::Pass),
            ("BSTests.test_BS_Wraps", Outcome::Fail),
            ("INDTests.test_IND_8bit", Outcome::KnownBug),
            ("CUPTests.test_CUP_DECOM", Outcome::Skip),
        ]
        .into_iter()
        .map(|(name, outcome)| (name.to_owned(), outcome))
        .collect();
        assert_eq!(results, expected);
    }

    #[test]
    fn reads_totals_without_failures() {
        assert_eq!(
            totals_line("*** 57 tests passed, 133 known bugs, 0 tests failed ***"),
            Some((57, 133, 0))
        );
    }

    #[test]
    fn rejects_an_unfinished_run() {
        let unfinished = LOG.split("*** 1 test").next().unwrap();
        assert!(parse(unfinished).is_err());
    }

    #[test]
    fn rejects_totals_that_disagree() {
        let wrong = LOG.replace("1 test passed", "2 tests passed");
        assert!(parse(&wrong).is_err());
    }
}
