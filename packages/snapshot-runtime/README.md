# bmux_snapshot_runtime

Neutral primitive crate shared by the `bmux.snapshot` plugin and its
participant plugins.

- `OwnParticipants` and `serve_own_participants!` — a participant plugin
  serves the `StatefulPlugin` handles it creates through the snapshot
  plugin's participant extension point (`bmux.snapshot.participant/v1`),
  in either packaging mode.
- `SnapshotDirtyFlag` — atomic dirty-mark + last-marked timestamp; the
  snapshot plugin marks it when a participant reports a change
  (`snapshot-changes-v1`) and saves once it settles.
- `SnapshotOrchestratorError`, `RestoreSummary`, `DryRunReport`,
  `SnapshotStatusReport` — orchestration errors and reports.
