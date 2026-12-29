//! Runs the server simulation; see the library documentation.
//!
//! `cargo sim server` runs it, configured like any simvar simulation through `SIMULATOR_*`
//! environment variables. `--tui` runs it continuously in the dashboard; `--fleet` runs it
//! continuously and prints what it finds; `--regression` runs every seed in
//! `regression-seeds`. `SERVER_SIM_LOG` prints bmux's own logs (`debug`, `bmux_server=debug`).

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    sim_support::print_logs("SERVER_SIM_LOG");
    let args: Vec<String> = std::env::args().skip(1).collect();
    sim_support::main(
        sim_support::Simulation {
            name: "server",
            title: "server",
            bootstrap: server::ServerBootstrap,
            views: Vec::new(),
            extra: || vec![sim_support::invariants::telemetry::<server::Invariant>()],
            regression_seeds: concat!(env!("CARGO_MANIFEST_DIR"), "/regression-seeds"),
            own_processes: false,
        },
        &args,
    )
}
