//! Proving that every tier of a kernel gives the same bits, and measuring what one gains.

use std::fmt::Debug;
#[cfg(not(feature = "simulator"))]
use std::time::{Duration, Instant};

use crate::select::{available, with_tiers};
use crate::{Tier, Tiers};

/// Run `check` once per tier this host can run, [`Tier::Portable`] first.
///
/// Only that tier (and the portable version) is active during each run, so every version a
/// kernel lists is reached whatever their order. It holds on the calling thread.
///
/// A kernel's versions the host lacks are not run: `aarch64` ones need an `aarch64` machine.
/// `BMUX_CPU_TIER` caps the tiers here too.
pub fn for_each_tier(mut check: impl FnMut(Tier)) {
    for tier in available().iter() {
        with_tiers(Tiers::only(tier), || check(tier));
    }
}

/// Assert that `kernel` gives the same output for each of `inputs` on every tier this host can
/// run, comparing with the portable version ([`for_each_tier`]).
///
/// Compare floats by their bits (return `to_bits()`): `==` takes `0.0` for `-0.0` and never
/// accepts NaN.
///
/// # Panics
///
/// * If an output differs, naming the tier and the input
pub fn assert_tiers_equal<I: Debug, O: PartialEq + Debug>(
    kernel: impl Fn(&I) -> O,
    inputs: impl IntoIterator<Item = I>,
) {
    for input in inputs {
        let portable = with_tiers(Tiers::PORTABLE, || kernel(&input));
        for_each_tier(|tier| {
            let output = kernel(&input);
            assert!(
                output == portable,
                "{tier} differs from portable for {input:?}\n{tier}: {output:?}\nportable: {portable:?}"
            );
        });
    }
}

/// How long one run of some work took, over several runs.
#[cfg(not(feature = "simulator"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// The fastest run: the one other work on the machine disturbed least.
    pub min: Duration,
    /// The middle run. Far above `min`, it says the machine was busy.
    pub median: Duration,
}

/// Time `work`: at least nine runs over at least half a second, after one to warm up.
#[cfg(not(feature = "simulator"))]
pub fn time(mut work: impl FnMut()) -> Timing {
    work();
    let start = Instant::now();
    let mut runs = Vec::new();
    while runs.len() < 9 || start.elapsed() < Duration::from_millis(500) {
        let run = Instant::now();
        work();
        runs.push(run.elapsed());
    }
    runs.sort_unstable();
    Timing {
        min: runs[0],
        median: runs[runs.len() / 2],
    }
}

/// Time `work`, which handles `bytes` bytes, and print its rate with the tier in use as a row of
/// a Markdown table. Inside [`for_each_tier`] it compares a kernel's versions.
#[cfg(not(feature = "simulator"))]
#[allow(clippy::cast_precision_loss)] // Rates for people.
pub fn report_throughput(label: &str, bytes: usize, work: impl FnMut()) -> Timing {
    let timing = time(work);
    let rate = |run: Duration| bytes as f64 / run.as_secs_f64() / 1e6;
    println!(
        "| {label} | {} | {:.3} | {:.3} | {:.0} | {:.0} |",
        crate::tier_name(),
        timing.min.as_secs_f64() * 1e3,
        timing.median.as_secs_f64() * 1e3,
        rate(timing.min),
        rate(timing.median)
    );
    timing
}

/// Print the header of the rows [`report_throughput`] prints.
#[cfg(not(feature = "simulator"))]
pub fn report_header() {
    println!("| kernel | tier | min ms | median ms | MB/s at min | MB/s at median |");
    println!("| --- | --- | ---: | ---: | ---: | ---: |");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::active;

    #[test]
    fn each_tier_runs_alone_after_the_portable_one() {
        let mut seen = Vec::new();
        for_each_tier(|tier| {
            assert_eq!(active(), Tiers::only(tier));
            seen.push(tier);
        });
        assert_eq!(seen, available().iter().collect::<Vec<_>>());
        assert_eq!(seen[0], Tier::Portable);
    }

    #[test]
    fn a_tier_that_differs_is_reported() {
        let result = std::panic::catch_unwind(|| {
            assert_tiers_equal(|input: &u8| (*input, active().best()), [7]);
        });
        // Only a host with a tier above portable can differ.
        assert_eq!(result.is_err(), available() != Tiers::PORTABLE);
    }
}
