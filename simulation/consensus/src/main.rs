//! Model checks the owned consensus engine; see the library documentation.
//!
//! `cargo sim consensus` runs an exhaustive depth-first search over small bounds,
//! then seeded random walks over deeper ones (with learners, membership change,
//! duplication and more crashes). `SIMULATOR_SEED` reproduces the walks and
//! `SIMULATOR_EXPLORE_*` adjusts the checker. `--walks-only` skips the search.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use consensus::{Bounds, Raft};
use simvar::explore::Checker;

/// The most distinct states an exhaustive search may visit before it fails.
///
/// The search is depth-first: it keeps a fingerprint per visited state (tens of
/// bytes) and the states on the current path, so this bounds its memory to a few
/// hundred megabytes. A breadth-first search would keep every state of a level,
/// and a model state (three engines, their logs and durable stores, and the
/// messages in flight) is kilobytes: bounds of a million states took tens of
/// gigabytes that way. Bounds whose state space outgrows this limit fail the
/// check rather than exhaust the machine's memory, or pass without being
/// exhaustive.
const EXHAUSTIVE_STATE_LIMIT: u64 = 5_000_000;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let flags: Vec<String> = std::env::args().skip(1).collect();
    if let Some(unknown) = flags.iter().find(|flag| *flag != "--walks-only") {
        return Err(format!("unknown option {unknown}; expected --walks-only").into());
    }
    let mut failed = false;
    if flags.is_empty() {
        for (name, bounds) in [
            ("fault-free", Bounds::exhaustive_fault_free()),
            ("crash and loss", Bounds::exhaustive()),
        ] {
            let report = Checker::new()
                .max_states(EXHAUSTIVE_STATE_LIMIT)
                .env_overrides()
                .dfs(&Raft { bounds });
            // simulation-safe: said to whoever watches the run
            println!("exhaustive search ({name}):\n{report}");
            failed |= !report.is_success();
            if !report.complete {
                // simulation-safe: said to whoever watches the run
                println!(
                    "exhaustive search ({name}) did not exhaust its bounds within {} states",
                    report.stats.unique
                );
                failed = true;
            }
        }
    }
    let report = Checker::new()
        .walks(2_000)
        .max_depth(400)
        .env_overrides()
        .random_walk(&Raft {
            bounds: Bounds::walk(),
        });
    // simulation-safe: said to whoever watches the run
    println!("random walks:\n{report}");
    failed |= !report.is_success();
    if failed {
        return Err("consensus model check failed".into());
    }
    Ok(())
}
