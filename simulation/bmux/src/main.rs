//! Runs the simulation of all of bmux; see the library documentation.
//!
//! `cargo sim bmux` runs it, configured like any simvar simulation through `SIMULATOR_*`
//! environment variables. `--tui` runs it continuously in the dashboard; `--fleet` runs it
//! continuously and prints what it finds; `--regression` runs every seed in
//! `regression-seeds`.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    sim_support::main(
        sim_support::Simulation {
            name: "bmux",
            title: "all of bmux",
            bootstrap: bmux::BmuxBootstrap,
            views: Vec::new(),
            extra: || vec![sim_support::invariants::telemetry::<bmux::Invariant>()],
            regression_seeds: concat!(env!("CARGO_MANIFEST_DIR"), "/regression-seeds"),
            own_processes: true,
        },
        &args,
    )
}
