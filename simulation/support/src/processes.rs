//! A fleet whose runs each have a process of their own, as replays and regression seeds do.
//!
//! What a run leaves behind (memory above all) ends with it, however many there are. The runs
//! are those the fleet makes in one process: the same seeds, under the same settings.

use std::{
    collections::VecDeque,
    process::{Command, Stdio},
    sync::{Mutex, PoisonError},
};

use simvar::OnFailure;

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    Passed,
    Failed,
    Cancelled,
}

/// How many runs `SIMULATOR_RUNS` asks for, if they can have processes of their own: more than
/// one, and an end to them. A probe that reports on its process (`SIMULATOR_CLOCK_READS`) keeps
/// them in one.
pub fn runs() -> Option<u64> {
    if std::env::var_os("SIMULATOR_CLOCK_READS").is_some() {
        return None;
    }
    let runs = std::env::var("SIMULATOR_RUNS").ok()?.parse().ok()?;
    (runs > 1).then_some(runs)
}

/// How many run at a time, as the harness takes `SIMULATOR_MAX_PARALLEL`; at least one.
fn parallel() -> usize {
    std::env::var("SIMULATOR_MAX_PARALLEL")
        .map_or_else(
            |_| std::thread::available_parallelism().map_or(1, usize::from),
            |value| {
                value
                    .parse()
                    .expect("SIMULATOR_MAX_PARALLEL must be a number")
            },
        )
        .max(1)
}

/// The seeds of `runs` runs, in the order the harness starts them: the initial one, then those
/// it draws.
fn seeds(runs: u64) -> VecDeque<(u64, u64)> {
    use simvar::switchy::random::simulator::{gen_seed, initial_seed};
    (1..=runs)
        .map(|run| (run, if run == 1 { initial_seed() } else { gen_seed() }))
        .collect()
}

/// How the run of a process ended that exited with `success` and printed `said`, and what it
/// said beside the summary of its one run.
fn outcome(success: bool, said: &str) -> (Ended, &str) {
    let said = said.trim_end();
    let (before, last) = said.rsplit_once('\n').unwrap_or(("", said));
    match last {
        "1 runs, 0 failed, 0 cancelled" if success => (Ended::Passed, before),
        "1 runs, 0 failed, 1 cancelled" if success => (Ended::Cancelled, before),
        "1 runs, 1 failed, 0 cancelled" => (Ended::Failed, before),
        // It ended before its run did.
        _ => (Ended::Failed, said),
    }
}

/// Make `runs` runs, each in a process of its own, and print what they say and their results;
/// whether none failed.
///
/// After a failure no further runs start, unless `SIMULATOR_ON_FAILURE` says to continue; those
/// that go on are awaited, as each has something to say.
///
/// # Errors
///
/// * If this program cannot be found
pub fn run(runs: u64) -> Result<bool, Box<dyn std::error::Error>> {
    let executable = std::env::current_exe()?;
    let stop = OnFailure::from_env() == OnFailure::Stop;
    let workers = parallel().min(usize::try_from(runs).unwrap_or(usize::MAX));
    let waiting = Mutex::new(seeds(runs));
    let ended = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let next = lock(&waiting).pop_front();
                    let Some((run, seed)) = next else {
                        break;
                    };
                    let output = Command::new(&executable)
                        .env("SIMULATOR_SEED", seed.to_string())
                        .env("SIMULATOR_RUNS", "1")
                        .env("SIMULATOR_MAX_PARALLEL", "1")
                        .stderr(Stdio::inherit())
                        .output();
                    let (how, said) = match &output {
                        Ok(output) => {
                            let said = String::from_utf8_lossy(&output.stdout);
                            let (how, said) = outcome(output.status.success(), &said);
                            (how, format!("{said}\nrun {run}/{runs}: {}", output.status))
                        }
                        Err(error) => (Ended::Failed, format!("run {run}/{runs}: {error}")),
                    };
                    if how == Ended::Failed && stop {
                        lock(&waiting).clear();
                    }
                    let mut ended = lock(&ended);
                    println!("{said}");
                    if how == Ended::Failed {
                        println!("run {run}/{runs} failed: SIMULATOR_SEED={seed}");
                    }
                    ended.push(how);
                }
            });
        }
    });
    let ended = ended.into_inner().unwrap_or_else(PoisonError::into_inner);
    let count = |how| ended.iter().filter(|it| **it == how).count();
    let failed = count(Ended::Failed);
    println!(
        "{} runs, {failed} failed, {} cancelled",
        ended.len(),
        count(Ended::Cancelled)
    );
    Ok(failed == 0)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_tells_how_its_run_ended() {
        let passed = "a line\n1 runs, 0 failed, 0 cancelled\n";
        assert_eq!(outcome(true, passed), (Ended::Passed, "a line"));
        // Whatever it printed, a process that failed did not pass.
        assert_eq!(outcome(false, passed).0, Ended::Failed);
        let failed = "why\n1 runs, 1 failed, 0 cancelled\n";
        assert_eq!(outcome(false, failed), (Ended::Failed, "why"));
        let cancelled = "1 runs, 0 failed, 1 cancelled\n";
        assert_eq!(outcome(true, cancelled), (Ended::Cancelled, ""));
        // Killed for its memory, say.
        assert_eq!(outcome(false, "half a li"), (Ended::Failed, "half a li"));
    }

    #[test]
    fn runs_start_from_the_initial_seed_and_go_on_with_drawn_ones() {
        use simvar::switchy::random::simulator::initial_seed;
        let seeds = seeds(4);
        assert_eq!(seeds.front(), Some(&(1, initial_seed())));
        let distinct: std::collections::BTreeSet<_> = seeds.iter().map(|(_, seed)| seed).collect();
        assert_eq!(distinct.len(), 4);
    }
}
