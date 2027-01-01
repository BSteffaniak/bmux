# Operations Guide

Operational commands for maintaining bmux runtimes and diagnosing issues.

## Runtime Health

```bmux-cli
bmux server status
bmux doctor
bmux perf status --json
```

## Rendering Hardware

List the GPU adapters, CPU threads and SIMD levels this machine has, what each
renderer uses and why:

```bash
bmux render backends
bmux render backends --check   # also draw a test pattern on every adapter
bmux render backends --json
```

`bmux shaders check` reports what is wrong with a shader for bterm before a window
draws it; see [bterm-shaders.md](bterm-shaders.md). The bterm beside `bmux` does the checking, so a
`bmux` installed without bterm says that it is missing.

Choose or rule out hardware in `bmux.toml`:

```toml
[rendering]
backend = "auto"                # auto, gpu or cpu
adapter = "nvidia"              # auto, an index from the listing, or words to match
exclude_adapters = ["software"] # never used, written like adapter
power = "low"                   # low: integrated graphics first; high: discrete first
cpu_threads = 0                 # 0 lets each renderer choose
simd = "auto"                   # auto, off or a level from the listing

[rendering.bterm]               # also [rendering.raster3d] and [rendering.html]
adapter = "gl radeon"
```

An adapter's words match its name, driver, kind (`discrete`, `integrated`,
`virtual`, `software`) or API (`vulkan`, `metal`, `dx12`, `gl`), and all of them
must match. An index can change when drivers are added or removed; words do not.

On Linux, excluding `nvidia`, `amd` or `intel` by that word alone also keeps bterm
from loading the vendor's drivers, and `bmux render backends` when every renderer
excludes it. Not while a setting names an adapter by its index, and not where
`VK_DRIVER_FILES`, `VK_LOADER_DRIVERS_DISABLE` or libglvnd's variables already choose.
What runs in the window sees none of this in its environment.

For one run, `BMUX_RENDER_BACKEND`, `BMUX_RENDER_ADAPTER`,
`BMUX_RENDER_EXCLUDE_ADAPTERS`, `BMUX_RENDER_POWER`, `BMUX_RENDER_CPU_THREADS`
and `BMUX_RENDER_SIMD` override these; with a renderer's name in the middle
(`BMUX_RENDER_BTERM_ADAPTER`) only for that renderer. `BMUX_GPU=off`, `software`
or `hardware` is a shorthand, and wgpu's own `WGPU_ADAPTER_NAME`,
`WGPU_POWER_PREF` and `WGPU_BACKEND` work too. `WGPU_DEBUG=1` names GPU objects for
debuggers such as RenderDoc. It is off even in debug builds, because Vulkan loaders
before 1.4.345 can crash on it while another thread makes or drops a device.

`simd` under `[rendering]` also limits the SIMD kernels of the CLI and the server,
from their next start. `BMUX_CPU_TIER` limits every kernel for one run, over any
other setting.

The listing's `note` and `warning` lines say where a setting has no effect: a
renderer without a GPU path stays on the CPU whatever `backend` says.

The adapters come from `bmux-gpu-probe`, a program installed beside `bmux`;
`bmux` itself loads no graphics driver. Without the probe the listing says that
it is missing and where it belongs. A source build makes it with `cargo build`
or `cargo xtask build`; after `cargo build --bin bmux` alone, add
`cargo build -p bmux_gpu_probe`.

## Daemon Startup

`bmux server start --daemon` waits until verified readiness or startup failure,
without an overall deadline. Slow startup prints periodic "still starting"
messages and the diagnostic log path. Individual readiness probes remain bounded
so child exit and cancellation remain observable. Ctrl-C cancels only the wait
(exit status 130); the daemon remains running under its own lifetime claim.
A bound socket alone is not readiness. If the child exits, startup reports its
exit status and diagnostic log instead.

This is an explicit architectural exception to bounded automated startup: the
operator-controlled start command stays attached until a result or cancellation,
while automated callers retain their own wait budgets. Neither elapsed time nor
cancellation authorizes termination, replacement, or removal of ownership
evidence.
After cancelling, check `bmux server status` using the same runtime, target,
slot,
and configuration selection; do not start a replacement or remove its socket or
lifetime claim.

## Log Files and Their Limits

| Logs of | Files in the log directory | Kept by default |
| --- | --- | --- |
| the server | `server/runs/<run>/server_*.log` | 14 days, 512 MiB |
| attached clients | `clients/runs/<run>/client_*.log` | 7 days, 256 MiB |
| all other commands | `bmux.log`, then `bmux.1.log`, `bmux.2.log` and so on | 14 days, 64 MiB |

`logs.server` and `logs.client` set `retention_days` and `max_total_mb` for their
logs. `logs.retention_days` and `logs.max_total_mb` hold for commands, and for the
other two where their own section does not say. `0` sets no limit. A file is full
at `segment_mb` (8 MiB for commands), or at half of `max_total_mb` if that is
less, so that the file before the newest one stays.

With `logs.server.mode` or `logs.client.mode` set to `unified`, there are no run
directories:

- A unified server writes to `bmux.log`, the same log as commands. The server's
  limits then hold for all of it, those of commands do not.
- Unified clients share `bmux-client.log`, then `bmux-client.1.log` and so on, with
  the limits of clients.

Every process deletes what is beyond the limits, oldest first, when it starts,
when a log file is full, and every `logs.prune_interval_secs`. A process that
runs for long also deletes its own old files. The run directory of another
process that still runs is never deleted, but it counts towards the total: a
running process holds a lock on `run.lock` in it. With many processes at once the
total can therefore exceed the limit by the files they are writing.

`bmux logs tail` reads a full file to its end before it goes on with the next.
`bmux logs watch` does not: what was written to a file since the watch last read
it, for example while it was paused, is not shown once the next file has begun.
It is still in the file. `watch` also shows the file written to last, so an older
bmux that shares the log directory and writes to `bmux.log` makes it change back
and forth.

## Runtime Directory Security and Upgrades

On Unix, the socket directory must be owned by the effective user and have mode
`0700`. Local runtimes allow writable or differently owned ancestors, including
external-volume mount points. Private modes, same-user peer authentication, and
symlink restrictions remain enforced. Startup warns when ancestor permissions
permit path replacement. BMUX does not modify mount points or switch endpoints.
Reusable IPC library defaults remain strict; local runtime setup explicitly
selects the existing policy with `trusted_ancestors: false`.

BMUX creates new runtime directories privately before writing startup logs, PID
files, or lifetime claims. For the default runtime root (including named runtime
subdirectories), it automatically tightens owned legacy directories such as
`0755` to `0700` when their modes grant no
group/other write access or special bits. The migration is logged, changes only
that directory through an opened descriptor, and preserves its contents and live
sockets. It does not grant startup ownership, stop a running server, reclaim a
socket, or recursively change permissions.

Explicit `BMUX_RUNTIME_DIR` overrides, slot-configured runtime roots, and other
custom roots are validated but are not automatically migrated. For a rejected
custom directory, verify its ownership and intended use, stop the old runtime
before explicit repair or relocation, and change only the intended directory to
`0700`. Do not recursively chmod an installation or unlink a live socket.

Writable ancestors alone do not block local startup. Shared-writable runtime
directories, foreign-owned immediate parents, and symlinked runtime parents
remain explicit errors; they are not blindly repaired. Filesystems must support
Unix sockets, private permissions, and lifecycle locking. This policy does not
promise isolation on filesystems lacking those features, and does not relax
remote/federated authentication or credential storage.
Changing the runtime root does not migrate existing running work.

## Recording Hygiene

```bmux-cli
bmux recording status --json
bmux recording prune --older-than 14 --json
```

A recording whose disk fills up fails: attached clients are told, and `recording
status` and `recording stop` give the reason. One whose server ended first is
marked `interrupted` when a server starts again. `recording list` shows both,
and what they recorded until then can be exported. They are pruned as any other,
but their retention begins when they were marked: recordings that crashed long
ago are listed first after an upgrade, and only deleted `retention_days` later.

## Playbook Maintenance

```bmux-cli
bmux playbook cleanup --dry-run --json
```

## Sandbox Maintenance

```bmux-cli
bmux sandbox run -- server status
bmux sandbox run --bmux-bin ./target/debug/bmux --env-mode clean -- server start
bmux sandbox dev -- attach
bmux sandbox list --status all --limit 20 --json
bmux sandbox status --json
bmux sandbox list --source recording-verify --limit 20 --json
bmux sandbox inspect --latest
bmux sandbox inspect --latest --source playbook
bmux sandbox inspect --latest-failed --tail 120
bmux sandbox tail --latest-failed --tail 120 --json
bmux sandbox open --latest-failed --json
bmux sandbox rerun --latest-failed --bmux-bin ./target/debug/bmux --json
bmux sandbox triage --json
bmux sandbox triage --latest-failed --source playbook --tail 120 --json
bmux sandbox triage --latest-failed --rerun --bmux-bin ./target/debug/bmux
bmux sandbox bundle bmux-sbx-123 --output ./sandbox-artifacts --json
bmux sandbox bundle bmux-sbx-123 --include-env --include-index-state --include-doctor --json
bmux sandbox bundle bmux-sbx-123 --include-env --verify --json
bmux sandbox verify-bundle ./sandbox-artifacts/bmux-sbx-123-1700000000000 --json
bmux sandbox doctor --json
bmux sandbox doctor --fix --dry-run --json
bmux sandbox doctor --fix --json
bmux sandbox cleanup --dry-run --json
bmux sandbox clean --dry-run --json
bmux sandbox cleanup --source playbook --older-than 600 --json
bmux sandbox cleanup --all-status --source playbook --older-than 0 --json
bmux sandbox rebuild-index --json
```

## Sandbox Triage Flow

Use this sequence when a sandboxed run fails and you need fast reproduction
data.

```bmux-cli
# 1) Confirm current sandbox health and reconcile activity
bmux sandbox status --json

# 2) Focus the latest failed run (optionally scoped by source)
bmux sandbox tail --latest-failed --tail 120 --json
bmux sandbox open --latest-failed --json
bmux sandbox tail --latest-failed --source playbook --tail 120 --json

# 3) Re-run with the same command from manifest metadata
bmux sandbox rerun --latest-failed --bmux-bin ./target/debug/bmux --json

# 4) Preview and apply repair if state drift is detected
bmux sandbox doctor --fix --dry-run --json
bmux sandbox doctor --fix --json
```

### Bundle/Triage Quick Decision Table

| Goal                                     | Command                                          | Default Verify Behavior                                                      | Strict Extras Behavior                                           |
| ---------------------------------------- | ------------------------------------------------ | ---------------------------------------------------------------------------- | ---------------------------------------------------------------- |
| Create a shareable bundle only           | `bmux sandbox bundle <id> --json`                | No verify step                                                               | N/A                                                              |
| Create + verify in one command           | `bmux sandbox bundle <id> --verify --json`       | Runs metadata verify and fails on required drift                             | Add `--strict` via `verify-bundle` for extra artifact failures   |
| Verify an existing bundle                | `bmux sandbox verify-bundle <bundle-dir> --json` | Reports unexpected extras but does not fail for them                         | Use `--strict` to fail on unexpected extras                      |
| Triage and auto-package failure evidence | `bmux sandbox triage <id> --bundle --json`       | Auto-runs verify on created bundle and triage exits non-zero if verify fails | Add `--bundle-strict-verify` to fail triage on unexpected extras |

Strictness rule of thumb:

- Missing/changed expected artifacts (`exists`, `bytes`, `file_count`, `sha256`) fail verification in both strict and non-strict modes.
- Unexpected extra artifacts are informational in non-strict mode and blocking in strict mode.

Troubleshooting notes:

- `latest_log: null` in JSON means no log file exists yet in that sandbox `logs/` dir.
- `* target required` errors mean no explicit target or selector was provided; use `<id|path>`, `--latest`, or `--latest-failed`.
- `sandbox target '<id>' is ambiguous` means your prefix matches multiple runs; use a full id from `bmux sandbox list --limit 20`.
- `sandbox target not found ... did you mean: ...` gives nearby id hints when the target is close but not exact.
- `sandbox manifest '<id>' has no command to rerun` means the manifest command array is empty; inspect manifest integrity or rerun from a different target.
- If stale `running`/lock metadata appears, run `bmux sandbox doctor --fix --dry-run --json` first, then apply with `--fix`.

### Bundle Verify Failures

If `bmux sandbox bundle ... --verify` or `bmux sandbox verify-bundle ...`
returns drift:

- Re-run verification in JSON mode and inspect `issues[]` for exact `path` + `field` mismatches.
- `field=exists` usually means a bundled artifact was moved/deleted after creation.
- `field=bytes` or `field=file_count` usually means files inside the bundle changed post-creation.
- `field=sha256` means content-level drift was detected even if file counts/sizes look unchanged.
- `unexpected_artifacts[]` lists files present in the bundle dir but not declared in `artifact_metadata`.
- `version_check.ok=false` means the bundle manifest/schema version is incompatible with this bmux binary.
- Regenerate a fresh bundle from the original sandbox when drift is expected (`bmux sandbox bundle <id> --verify --json`).
- For archived bundles, treat verification drift as a chain-of-custody signal and avoid mutating the directory in place.

### Chain-of-Custody Notes

- Bundles record per-artifact hashes in `artifact_metadata[].sha256` for both files and directories.
- Directory hashes are deterministic over the directory tree contents, so reorder-only filesystem effects do not change the digest.
- Legacy bundles without `sha256` metadata still verify for existence/size/count checks; rebuild bundles to get full hash guarantees.
- If you intend to archive or share evidence, run verify immediately before handoff and include the full JSON report.

Cleanup output includes per-entry `reason` for observability (`would_remove`,
`removed`, `running`, `recent`, `not_failed`, `missing_manifest`,
`source_mismatch`, `delete_failed`) plus top-level reason counters.

Sandbox list/inspect/cleanup/status JSON responses now include a `reconcile`
object so you can see when auto-heal paths rebuilt or pruned index state.

`bmux sandbox cleanup` uses `[sandbox.cleanup]` defaults from `bmux.toml` when
flags are omitted. CLI flags always win.

```toml
[sandbox.cleanup]
failed_only = false
older_than_secs = 300
source = "all" # sandbox_cli | playbook | recording_verify | all
```

## Runtime Namespaces vs Sandboxes

- Use `bmux --runtime <name> ...` for parallel named local runtimes that still use your normal user config/data/state roots.
- Use `bmux sandbox ...` for fully isolated ephemeral runs intended for local build validation and failure reproduction.

## Plugin Ops References

- Plugin operations index: `docs/plugin-ops.md`
- Triage and failure playbook: `docs/plugin-triage-playbook.md`
- Perf gate troubleshooting and baseline guidance: `docs/plugin-perf-troubleshooting.md`
- Operator game day scenarios: `docs/plugin-game-day.md`
