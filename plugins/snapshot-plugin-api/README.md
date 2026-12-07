# bmux_snapshot_plugin_api

Typed public API of the `bmux.snapshot` plugin.

BPDL-backed contract plus non-transport utilities:

- `SNAPSHOT_FILE_NAME` — the combined snapshot's file name under the host data directory's `runtime`.
- Generated `snapshot-types`, `snapshot-state`, `snapshot-commands`,
  `snapshot-changes-v1` and participant modules, and the `participant`
  extension point, from `bpdl/snapshot-plugin.bpdl`.
- `offline_snapshot` module — the `offline_kill_sessions` utility
  CLI subcommands call when the server is down.
