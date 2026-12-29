# Simulations

bmux's deterministic simulations, on
[simvar](https://github.com/MoosicBox/MoosicBox/tree/master/packages/simvar)
and switchy's simulated threads, time, terminals and processes. One seed
decides everything in a run (interleavings, faults, timing), so any failure
replays exactly on the same build.

[`bmux`](bmux/README.md) is all of it together, as people run it; the others test
one part each, more closely.

| Simulation                                         | Tests                                                                                                                                              |
| -------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| [`bmux`](bmux/README.md)                           | the real `bmux` program and its plugins, started and used from a simulated machine's shell, through crashes and restarts                           |
| [`cluster`](cluster/README.md)                     | bmux clusters: several whole hosts with the cluster plugin, joined by invites, through crashes, power cuts, partitions and relay outages           |
| [`consensus-cluster`](consensus-cluster/README.md) | a three-node consensus cluster (real driver and redb store on the crash-modelling filesystem) under partitions, lossy links and power-loss crashes |
| [`consensus`](consensus/README.md)                 | the owned consensus engine, model checked: exhaustive search plus seeded random walks with crashes, loss, duplication and membership change        |
| [`pty`](pty/README.md)                             | `bmux_pty` against a simulated kernel                                                                                                              |
| [`pane-runtime`](pane-runtime/README.md)           | the pane runtime plugin on simulated tasks, threads, time and processes                                                                            |
| [`local-terminal`](local-terminal/README.md)       | the plugin-less local terminal's server, over in-memory streams                                                                                    |
| [`remote`](remote/README.md)                       | bmux's remote access: a real host and paired devices, through crashes, partitions and relay outages                                                |
| [`server`](server/README.md)                       | the real server, its clients and pane plugins over simulated local sockets, with the server killed and restarted under them                        |

This is a Cargo workspace of its own, excluded from bmux's main one, so the
`simulator` features its members enable never reach bmux's real builds.

## Running

```bash
cargo sim                                          # all of bmux (`cargo sim bmux`)
cargo sim pty                                      # works from anywhere in the repo
SIMULATOR_SEED=42 SIMULATOR_RUNS=1 cargo sim pty   # replay one run
cargo sim pane-runtime --tui                       # the dashboard: run continuously
cargo sim pane-runtime --tui 42                    # ... with the run of seed 42 open
cargo sim pane-runtime --fleet                     # continuously, printing findings
cargo sim pty --regression                         # its pinned seeds
cargo sim pane-runtime --check                     # is everything it links deterministic?
cargo sim pane-runtime --coverage                  # did a crate claimed never to run, run?
cargo sim pane-runtime --clock-reads               # did a run read the real clock?
cargo sim --status                                 # how much of bmux do they cover?
```

`cargo sim [NAME] [ARGS]` (an alias for `cargo xtask sim`) builds and runs member
`NAME`, or `bmux`, in release mode. `--check` instead runs `sim-check` (`check/`), which
checks
everything `NAME` links with `switchy_cargo`: each local crate scanned by the
rules in
its manifest's `[package.metadata.switchy.simulation]`, and every other crate on
the
audit list in `determinism.toml`. `--coverage` builds `NAME` instrumented for
coverage
(in `target/sim-coverage`), runs it, and fails if a line ran of a crate claimed
never to run
(a local crate's `runs = false`, an external crate's `not-run` audit); it needs
LLVM's tools (`rustup component add llvm-tools-preview`, `nix build
.#llvm-tools`, or `LLVM_PROFDATA` and `LLVM_COV`).

`--clock-reads` builds `NAME` with symbols (in `target/sim-clock-reads`) and
runs it with
MoosicBox's `switchy_clock_probe` loaded (`LD_PRELOAD` on Linux,
`DYLD_INSERT_LIBRARIES` on
macOS), which counts every real clock read made inside a run, by caller. It
lists them
(`SIMULATOR_CLOCK_READS=fail` fails on any not allowed): the simulators' own
reads and
`foldhash` seeding its hashers are allowed, `SIMULATOR_CLOCK_READS_ALLOW` adds
more.

`cargo sim --status` lists every crate of bmux by how far the simulations cover
it: run
under a seed (`simulated`), run in part (`partial`), only linked (`linked`) or
not reached
(`uncovered`), with what in it no seed controls. It fails if a crate covers less
than
`coverage.txt` records; after covering more, record it with `cargo sim --status
--update`.

Cargo runs in this directory, so builds read `.cargo/config.toml`: `getrandom`
(uuid, rand's
OS generator, hasher seeds) draws from the run's seed. Runs are configured
through simvar's
environment:

| Variable                        | Meaning                                                                                                                                                                                                                                 |
| ------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `SIMULATOR_RUNS`                | Runs (default 1; `forever` until stopped, the default with `--tui` and `--fleet`)                                                                                                                                                       |
| `SIMULATOR_ON_FAILURE`          | `stop` or `continue` (the default with `--tui` and `--fleet`)                                                                                                                                                                           |
| `SIMULATOR_MAX_PARALLEL`        | Runs at once (default: CPUs)                                                                                                                                                                                                            |
| `SIMULATOR_SEED`                | The first run's seed (default random)                                                                                                                                                                                                   |
| `SIMULATOR_VERIFY_DETERMINISM`  | Replay every run and fail if it observed anything differently (its schedule, processes and terminal output, file tree, random draws, clock): `process` replays it in a fresh, perturbed process (what CI runs), `1` in the same process |
| `SIMULATOR_DIGEST_BACKTRACE_AT` | Add a backtrace to this observation of a run's digest (a determinism failure names the first one that differs)                                                                                                                          |
| `SIMULATOR_SCHEDULE_STRATEGY`   | `random`, `pct` or `alternate` (default)                                                                                                                                                                                                |
| `SIMULATOR_WEAK_MEMORY`         | `1`: model weak memory for atomics                                                                                                                                                                                                      |
| `SIMULATOR_SHRINK`              | `1`: shrink a failing run's thread schedule                                                                                                                                                                                             |
| `SIMULATOR_SCHEDULE`            | Replay a thread schedule `SIMULATOR_SHRINK` printed                                                                                                                                                                                     |

A fleet of the whole of `bmux` gives each run a process of its own, so the
memory a run leaves behind ends with it. The seeds, results and exit code are
those of a fleet in one process, which the other simulations still are.

Each simulation documents its own variables and flags. `support` (crate
`sim_support`) holds what they share: each run's timeline index, events and
shape; scheduler and kernel telemetry for the runs the dashboard watches;
pausing replays at decisions and failures; the Kernel view; steering simvar's
fleet; and `main`, which gives every simulation `--tui [SEED[:EPOCH]]` and
`--fleet`. The dashboard (`bmux_simvar_tui`, see
[its README](../packages/simvar-tui/README.md)) shows the fleet, keeps and
shrinks failures, and travels through any run.

## Linting

```bash
cargo clippy --manifest-path simulation/Cargo.toml --all-targets -- -D warnings
```
