//! Runs the owned-consensus cluster simulation; see the library documentation.
//!
//! `cargo sim consensus-cluster` runs it, configured through simvar's `SIMULATOR_*`
//! environment (`SIMULATOR_RUNS`, `SIMULATOR_SEED`, ...); `--nodes 5` runs five voters, and
//! `CONSENSUS_CLUSTER_NODES=5` does so with `SIMULATOR_VERIFY_DETERMINISM=process` too.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use consensus_cluster::{ClusterBootstrap, Diagnostics};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let nodes = match args.as_slice() {
        // A replay in a process of its own gets the environment, but no arguments.
        [] => std::env::var("CONSENSUS_CLUSTER_NODES").map_or(Ok(3), |count| count.parse())?,
        [flag, count] if flag == "--nodes" => count.parse()?,
        _ => return Err("usage: consensus-cluster [--nodes N]".into()),
    };
    // Read here, before any run starts: runs see only what the simulation controls.
    let diagnostics = Diagnostics {
        debug: std::env::var_os("SIM_DEBUG").is_some(),
        trace: std::env::var_os("SIM_TRACE").is_some(),
        summary: std::env::var_os("SIM_SUMMARY").is_some(),
    };
    let results = simvar::run_simulation(ClusterBootstrap { nodes, diagnostics })?;
    // A run another run's failure cut short is neither passed nor failed.
    let failed: Vec<_> = results.iter().filter(|r| r.is_failure()).collect();
    let cancelled = results.iter().filter(|r| r.is_cancelled()).count();
    for result in &failed {
        println!("{result}");
    }
    println!(
        "{} runs, {} failed, {cancelled} cancelled",
        results.len(),
        failed.len()
    );
    if failed.is_empty() {
        Ok(())
    } else {
        Err("consensus cluster simulation failed".into())
    }
}
