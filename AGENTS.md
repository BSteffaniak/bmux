# AGENTS.md

This file defines REQUIRED validation steps for coding agents working in this
repo.

## Toolchain (REQUIRED)

`flake.lock` owns the Rust version. Run the commands below inside `nix develop`
(or the direnv-loaded shell). Without direnv, use `nix develop --command
<command>`.
Do not use floating rustup stable or override the Nix-selected compiler/target
directory. See `docs/development-toolchain.md` for editor and native CI setup.

## Core Architecture Boundary (REQUIRED)

BMUX core must remain domain-agnostic. Tabs, sessions, contexts, clients, and
permissions are all plugin domains, not core architecture. Core crates provide
generic primitives; plugins own product-specific behavior.

### Hard Rules

- Do not add or keep domain logic (tabs, sessions, contexts, clients, panes, permissions) in core architecture layers.
- Core architecture includes at least:
  - `packages/server/**`
  - `packages/client/**`
  - `packages/ipc/**`
  - `packages/session/**`
  - `packages/event/**`
  - `packages/plugin-sdk/**` — shared SDK types, identifier newtypes, typed-dispatch primitives
  - `packages/plugin/**` — host-side plugin loader, registry, and runtime traits
  - `packages/plugin-schema/**` + `packages/plugin-schema-macros/**` — BPDL codegen
- Core architecture must provide only generic host primitives (`storage`, `log`, `call_service`, `execute_kernel_request`). Core crates MUST NOT host domain convenience helpers — they live in each plugin as private modules or are reached through typed BPDL services.
- In core architecture, avoid domain-specific types/fields/events/APIs for any plugin domain.
- Domain behavior must be implemented through plugins and generic plugin/service invoke paths (`Request::InvokeService` + typed plugin-api crates, or `ServiceCaller::execute_kernel_request` for kernel-level primitives).
- Core defaults when plugins are missing:
  - Missing tabs plugin: baseline single terminal attach/session/pane flow still works.
  - Missing permissions plugin: permissive single-user behavior.
  - Missing sessions/contexts/clients plugins: baseline server behavior still works (plugins provide typed-dispatch facades over core state).

### Plugin Power Expectations

- Plugins are first-class and may implement critical product behavior.
- Prefer extending generic plugin APIs/capabilities over adding core-special-case code.
- If a feature seems domain-specific, place it in a plugin unless there is a strong, documented reason it must be core-agnostic runtime plumbing.
- When a plugin needs to reach core kernel state (sessions, contexts, panes), use `ServiceCaller::execute_kernel_request(bmux_ipc::Request::*)` directly. Foundational plugins (sessions, contexts, clients, tabs) are allowed to call core IPC this way; other plugins must go through typed BPDL services exposed by the foundational plugins.

### Plugin API Crate Boundary (REQUIRED)

`plugins/*-plugin-api/**` crates are stable typed contracts, not runtime
implementation crates.

- Plugin API crates may contain BPDL schemas, generated service/client/event/capability modules, stable wire/model types, schema smoke tests, and intentional re-exports from neutral primitive crates.
- Plugin API crates must not contain concrete runtime state implementations (`FollowState`, `ContextState`, `SessionManager`, runtime managers, registries, rate limiters, sinks, lifecycle state machines, etc.). Concrete runtime state belongs in the matching `plugins/*-plugin/**` crate unless it is deliberately neutral primitive state.
- Shared handles, reader/writer traits, no-op fallbacks, and support types used by core must live in neutral primitive crates such as `packages/*-state` or `packages/*-runtime`, not in plugin API crates.
- Plugin API crates must not contain plugin activation/lifecycle behavior, host registry wiring, background tasks, runtime IO, permission checks, or product orchestration logic.
- Plugin API crates must not expose handwritten public transport-client modules such as `src/typed_client.rs`; use BPDL-generated clients or consuming-crate-private helpers.
- Once a service is modeled in BPDL, plugin API crates must not reintroduce public handwritten request/response transport envelopes for that service.
- Re-exporting neutral primitive types from a plugin API crate is acceptable for ergonomics, but ownership remains with the neutral crate and core should import the neutral crate directly.
- Plugin implementation crates must not recreate broad private transport compatibility layers such as `src/domain_ipc.rs`; call generated BPDL clients directly or use small purpose-named local helpers for one workflow.

### Review Gate Before Finishing (REQUIRED)

For any non-doc code change, verify no forbidden domain leakage was introduced
in core architecture:

- Run content checks (or equivalent) to confirm no new core references to tabs/permissions/sessions/contexts/clients/panes domain concepts.
- `HostRuntimeApi` must remain domain-agnostic — only `core_cli_command_run_path`, `plugin_command_run`, `storage_get`, `storage_set`, `log_write`.
- Domain convenience helpers belong in plugins (as private modules) or are reached through typed BPDL services, not in `HostRuntimeApi` or any other core crate.
- For plugin API changes, confirm no public `plugins/*-plugin-api/src/typed_client.rs`, no new concrete runtime state implementations in plugin API crates, and no public handwritten request/response envelopes where generated BPDL transport exists.
- If any core-side domain leakage is found, treat as blocking and refactor before finishing.

These boundary rules are strict and take precedence over convenience.

## Core Rule

If you change code, run the relevant tests before finishing and report exactly
what you ran and whether it passed.

In addition, for any code change anywhere in the repo, run clippy before the
full nextest suite:

1. `cargo clippy --all-targets -- -D warnings`
2. `cargo nextest run --no-fail-fast`

These are required. Treat failures as blocking, and do not finish with known
flaky/failing tests.

## Clippy (REQUIRED)

For any code change anywhere in the repo, run before `cargo nextest run
--no-fail-fast`:

- `cargo clippy --all-targets -- -D warnings`

This must produce zero errors and zero warnings. Treat any warning as blocking.

Key rules when fixing clippy issues:

- Fix the root cause. Do not add crate-level `#![allow(clippy::...)]` to suppress warnings.
- Item-level `#[allow(clippy::...)]` is acceptable only when:
  - The lint is a genuine false positive for that specific item (e.g., `too_many_lines` on a state machine function that would be less readable if split).
  - The lint cannot be satisfied without breaking the API or reducing clarity (e.g., `cast_possible_truncation` on a bounded numeric conversion in rendering code).
  - A comment explains why the allow is needed.
- Never use `cargo clippy --fix` without verifying it compiles and tests pass afterward -- auto-fixes can break code in macro contexts and async functions.
- Wildcard imports (`use something::*`) are not allowed in production code. They are acceptable in `#[cfg(test)] mod tests` blocks with `use super::*`.

## Workspace Dependencies (REQUIRED)

Local package dependency paths belong in the root `[workspace.dependencies]`
table.
Consuming manifests must use `workspace = true`, retaining any required
features.
After changing Cargo manifests, run:

- `bash scripts/check-workspace-dependencies.sh`

## Cargo Machete (REQUIRED)

For any code change anywhere in the repo, run:

- `cargo machete --with-metadata`

This must report zero unused dependencies. Treat any finding as blocking.

Key rules when addressing unused dependency findings:

- Remove the dependency from `Cargo.toml` if it has no source code references.
- Also remove any feature propagation entries (e.g., `"dep_name/fail-on-warnings"`) for removed deps.
- If a dependency is only used for feature propagation (not imported in source code), remove both the dep and propagation -- transitive deps handle their own features.
- Use `[package.metadata.cargo-machete] ignored = [...]` only for genuine false positives:
  - Dependencies used via proc macro code generation (e.g., `container!` generating `::crate_name::Type` paths).
  - Dev-dependencies that cargo-machete cannot trace into test code.
  - A comment in the `ignored` list explains why the ignore is needed.

## Plugin Changes (REQUIRED)

If a change touches `plugins/**`, rebuild bundled plugins before finishing:

- `bmux plugin rebuild --all-workspace-plugins`

During iteration you may run targeted rebuilds with selectors (plugin id, short
name, or crate name), but final validation for plugin changes should run with
`--all-workspace-plugins`.

If `bmux plugin rebuild --all-workspace-plugins` is unavailable in the current
environment, run direct cargo builds for plugin crates (for example, `cargo
build -p <plugin-crate> ...`).

## Simulations (REQUIRED)

Simulations live in `simulation/`, a separate Cargo workspace (never add it to
the main one: its simulator features would reach real builds). If a change
touches `simulation/**`, `packages/pty/**`, `packages/local-terminal/**`,
`packages/server/**`, `packages/client/**`, `packages/ipc/**`,
`packages/config/**`, `packages/remote-transport/**`, `plugins/connections-plugin/**`,
`plugins/permissions-plugin/**`, `plugins/pane-runtime-plugin/**` or the switchy crates they
use, run:

- `cargo clippy --manifest-path simulation/Cargo.toml --all-targets -- -D warnings`
- `cargo test --manifest-path simulation/Cargo.toml -p pane-runtime --test platform`
- `cargo test --manifest-path simulation/Cargo.toml -p remote`
- `cargo sim bmux --check`, `cargo sim pane-runtime --check`, `cargo sim pty --check`,
  `cargo sim local-terminal --check`,
  `cargo sim remote --check`, `cargo sim cluster --check` and `cargo sim server --check`
  (also after changing any crate the simulations link, or the dependencies of one)
- `cargo sim bmux --regression` and `SIMULATOR_RUNS=60 SIMULATOR_VERIFY_DETERMINISM=process
  cargo sim` (all of bmux on one machine, as people run it), also for changes to
  `packages/cli/**`, `packages/attach_pipeline/**`, `packages/tui/**`, `packages/terminal/**`,
  `packages/image/**` and the plugins `simulation/bmux/Cargo.toml` lists
- `cargo sim pty --regression`
- `SIMULATOR_RUNS=500 SIMULATOR_VERIFY_DETERMINISM=process cargo sim pty`
- `SIMULATOR_RUNS=300 SIMULATOR_VERIFY_DETERMINISM=process cargo sim pane-runtime`
- `SIMULATOR_RUNS=300 SIMULATOR_VERIFY_DETERMINISM=process cargo sim local-terminal`
- `SIMULATOR_RUNS=300 SIMULATOR_VERIFY_DETERMINISM=process cargo sim server`
- `SIMULATOR_RUNS=200 SIMULATOR_VERIFY_DETERMINISM=process cargo sim remote`
- `SIMULATOR_RUNS=16 SIMULATOR_VERIFY_DETERMINISM=process cargo sim cluster` (and
  `cargo sim cluster --regression`), also for changes to `plugins/cluster-plugin/**`,
  `plugins/connections-plugin/**` and what they use
- `cargo sim --status` (how much of bmux the simulations cover; it fails if a crate is
  covered less than `simulation/coverage.txt` records. After covering more, run it with
  `--update` and commit the record)

Code the pane runtime simulation runs must stay deterministic: tasks, timers and
`select!` through `switchy_async`, threads and locks through `switchy_thread`,
clocks
through `switchy_time`, environment reads through `switchy_env`, identifiers
through
the plugin's `ids` module, directory listings through `dir_order`, this
process's own id
through the platform layer's `files`, and process-wide state through
`run_shared`.
`cargo sim NAME --check` (`switchy_cargo`) enforces this over everything
simulation NAME
links, found from its dependency graph:

- Each local crate is scanned line by line, by the rules in its manifest's
  `[package.metadata.switchy.simulation]`: which files run (`only`), native backends
  (`native`), the controlled versions themselves (`exempt`), where an operating system may be
  named (`os-named-in`), extra `forbid` patterns, or `runs = false` with a `reason` for a
  crate simulations link but never run inside a run. A crate without the table is scanned
  whole. A line using a std primitive on purpose says why: `// simulation-safe: <reason>`.
- Every crate from a registry or git must be on `simulation/determinism.toml`'s audit list,
  with a verdict and a reason; a new crate or version fails the check until it is audited.
  `not-run` (linked, never run) is the verdict for most: find which crates run from coverage
  (`cargo sim NAME --coverage` writes `target/sim-coverage/coverage.json`) and read only
  those. A `restricted` crate's uncontrolled entry points (macros too) go in its `forbid`
  list, so the scan enforces them. Patterns forbidden everywhere are listed there too.
- The shared rules also forbid the platform's math library (`powf`, `exp`, `ln`, trigonometry:
  their last bits differ between systems; use `libm`), and `libc` and `extern` blocks.

Before a simulation starts running a crate marked `runs = false` (or an external
crate audited
`not-run`), remove that claim so the check scans it (or audit it for real);
`cargo sim NAME
--coverage` (nightly) runs NAME instrumented and fails if a line of such a crate
ran.
`cargo sim NAME --clock-reads` (nightly, `SIMULATOR_CLOCK_READS=fail`) runs NAME
with a probe
that counts real clock reads inside runs, by caller: read `switchy_time`'s clock
instead, or
allow a caller whose reads never reach a run in `xtask/src/sim_clock_reads.rs`,
with why. A std lock must never be held across a switch point: simulations
poll tasks on several workers.

Simulation builds (cargo run in `simulation/`, as `cargo sim` does) read
`simulation/.cargo/config.toml`, which sends `getrandom` 0.3/0.4 (reached only
through the
cluster plugin's networking) to the run's seed, and makes `switchy_random`
refuse operating-system
entropy (native UUIDs and temporary names included); outside a run it panics.
Inside a run, `switchy_env` serves
only the host's `SIMULATOR_*` variables and the simulator's defaults (or what
the simulation
`isolate`s). A thread that reaches a switchy simulator without a run context (a
`std::thread::spawn` in simulated code, a dependency's thread pool) panics
there: start
threads through `switchy_thread` or `switchy_async`. See MoosicBox's
`packages/simvar/SIMULATABLE.md`.

The `SIMULATOR_VERIFY_DETERMINISM=process` checks above replay each run alone in
a fresh,
perturbed process and compare everything it observed (schedule, processes and
terminal
output, file tree, random draws, clock); a failure names the first observation
that differs,
with the text around it.

A fix for a bug a simulation found (a fleet, guided or explored run, or a
determinism
check) says so in its commit message's trailers, so these fixes can be listed
with
`git log --format='%h %s' --grep='^Found-by: simulation'`:

```text
Found-by: simulation (pane-runtime)
Simulation-replay: SIMULATOR_SEED=... SIMULATOR_EPOCH_OFFSET=... PANE_RUNTIME_SIM_PROFILE=...
```

Give the simulation's name, and the replay variables that reproduced it on the
build it was
found with. Add the seed to that simulation's `regression-seeds`, with a note.
Fixes from
before this convention are listed in
`docs/development/simulation-found-fixes.md`.

The pane runtime plugin names an operating system only in `src/platform/`
(native
Unix, native Windows and simulated targets, plus the host's files). Core logic
branches on `bmux_pty::behavior()` instead of `cfg(unix)`/`cfg(windows)`, so the
simulation (Linux, macOS or Windows personality, on any host) runs every
system's
paths. A behaviour that differs between systems belongs in `switchy_pty`'s
`Behavior` and personalities, checked by its `tests/conformance.rs` natively on
each
system, and in the platform layer's conformance scenarios.

## Seeing Terminal Behavior (recommended)

Tests show that code passes; to see what a terminal program actually does, drive
it with `bmux drive` from this checkout's build. Every action waits until the
program settles and reports the screen, styled cells, modes, exit status and
terminal protocol problems; `bmux drive guide` explains the commands.

- Any TUI or CLI: `$CARGO_TARGET_DIR/debug/bmux drive start -- PROGRAM ARGS...`,
  then `press`, `type`, `click`, `resize`, `wait --text`, `expect`, `stop`.
- This checkout's own bmux UI, isolated from yours:
  `scripts/drive-bmux.sh start [--size 120x40] [--config FILE]`, then
  `bmux drive -s bmux-ui ...`, and `scripts/drive-bmux.sh stop`.

Check UI changes this way before finishing, and report what you saw.

## Android App (REQUIRED for Android changes)

The Android app lives in `apps/android` (Kotlin/Compose) over the Rust
`packages/mobile-ffi` (UniFFI). Its SDK comes from `nix develop .#android`,
never
the default shell and never a system or Android Studio SDK; see
`docs/development-toolchain.md`. Keep `compileSdk`, `buildToolsVersion` and
`ndkVersion` in `apps/android/app/build.gradle.kts` equal to the flake's.

`scripts/android.sh` enters that shell itself and drives a local headless
emulator:

- `scripts/android.sh start` (once per session), `install`, `launch`
- See it: `screenshot` (prints a PNG path; view the image), `ui` (visible elements
  with tap coordinates), `screen-text` (the open terminal's exact text), `logcat`
  (the app's lines and crashes); `font SIZE` zooms as a pinch would
- A host to attach to: `host start`, `host pair` (pairs the app as `dev`), `host
  stop`; it needs this checkout's `bmux` (`cargo build --bin bmux`)
- Drive it: `tap --text T` / `tap --id ID` / `tap X Y`, `type TEXT`, `key BACK`,
  `wait --text T [--gone]`
- `scripts/android.sh stop` when finished
- The user's own phone: `phone pair IP:PORT CODE` (once) and `phone connect IP:PORT`
  from its Wireless debugging screen, then `ANDROID_DEVICE=phone scripts/android.sh
  install` (or `ui`, `screenshot`, `screen-text`, ...) drives it instead

If a change touches `apps/android/**` or `packages/mobile-ffi/**`, run:

- `scripts/android.sh start`
- `scripts/android.sh install`
- `scripts/android.sh test` (instrumented tests on the emulator)

and for UI changes, launch the app, look at it with `screenshot` and `ui`, and
report what you saw. `packages/mobile-ffi/**` changes also need the Rust
commands above (clippy, nextest, machete).

## Minimum Required Commands (CLI/runtime work)

For changes in `packages/cli/**` (runtime, input, pane/layout, protocol,
terminal handling), run:

1. `cargo clippy --all-targets -- -D warnings`
2. `cargo nextest run --no-fail-fast`
3. `cargo test -p bmux_cli`
4. `cargo check -p bmux_cli`
5. `./scripts/smoke-pty-runtime.sh`

## Compatibility-Related Changes (REQUIRED extra check)

If the change touches terminal protocol behavior, TERM/profile logic, or
query/reply handling, also run:

- `./scripts/compat-matrix.sh` (command 5 in the full CLI/runtime validation sequence)

This includes edits under:

- `packages/cli/src/runtime/terminal_protocol.rs`
- `packages/cli/src/runtime/pane_runtime.rs`
- `packages/cli/src/runtime/mod.rs` (terminal doctor / profile / term resolution)
- `packages/config/src/lib.rs` (`behavior.pane_term`, trace flags, profile settings)

## Change-to-Tests Mapping

- Protocol/query/reply/TERM/profile changes
  - Run all 5 CLI/runtime commands above, plus `./scripts/compat-matrix.sh`.
- Input/keymap/runtime command handling changes
  - Run CLI/runtime commands 1-5.
- Layout/pane lifecycle/compositor changes
  - Run CLI/runtime commands 1-5.
- Config-only changes
  - Run at least CLI/runtime commands 1-4; include 5 if behavior affects runtime startup.
- Any plugin changes under `plugins/**`
  - Run `bmux plugin rebuild --all-workspace-plugins`.
- Android changes under `apps/android/**` or `packages/mobile-ffi/**`
  - Run `scripts/android.sh install` and `scripts/android.sh test` on the emulator.
- Docs-only changes
  - No mandatory runtime commands.

In addition, for any non-doc code change, always run clippy before the full
nextest suite:

- `cargo clippy --all-targets -- -D warnings`
- `cargo nextest run --no-fail-fast`
- `cargo machete --with-metadata`

## Completion Reporting Format

Agents should report test execution in final response using this format:

- `cargo clippy --all-targets -- -D warnings` - PASS/FAIL
- `cargo nextest run --no-fail-fast` - PASS/FAIL
- `cargo machete --with-metadata` - PASS/FAIL
- `cargo test -p bmux_cli` - PASS/FAIL
- `cargo check -p bmux_cli` - PASS/FAIL
- `./scripts/smoke-pty-runtime.sh` - PASS/FAIL
- `./scripts/compat-matrix.sh` - PASS/FAIL (if required)
- `bmux plugin rebuild --all-workspace-plugins` - PASS/FAIL (if required)
- `cargo sim` (60 verified runs) - PASS/FAIL (if required)
- `cargo sim pty --regression` - PASS/FAIL (if required)
- `scripts/android.sh install` / `scripts/android.sh test` - PASS/FAIL (if required)
- `cargo sim pane-runtime` (300 verified runs) - PASS/FAIL (if required)
- `cargo sim local-terminal` (300 verified runs) - PASS/FAIL (if required)
- `cargo sim server` (300 verified runs) - PASS/FAIL (if required)
- `cargo sim remote` (200 verified runs) - PASS/FAIL (if required)
- `cargo sim cluster` (16 verified runs) - PASS/FAIL (if required)

If any required command is skipped, explain why.
