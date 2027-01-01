# bmux_snapshot_runtime

Neutral primitive crate shared by the `bmux.snapshot` plugin and its
participant plugins.

- `OwnParticipants` and `serve_own_participants!` — a participant plugin
  serves the `StatefulPlugin` handles it creates through the snapshot
  plugin's participant extension point (`bmux.snapshot.participant/v1`),
  in either packaging mode.
- `SavedState` — the lock a participant plugin keeps its state in: every
  write that changes the part a snapshot contains is reported.
  `changes_report!` makes the report (`snapshot-changes-v1`), `removals_report!` that of
  something the user closed, which is saved in a moment (`snapshot-removals-v1`).
- `SnapshotDirtyFlag` — whether and when saved state changed; the snapshot
  plugin marks it when a participant reports a change and saves once the
  changes settle, or after ten debounce windows when they do not. A save takes
  the marks before it collects, and puts them back if it fails.
- `SnapshotOrchestratorError`, `RestoreSummary`, `DryRunReport`,
  `SnapshotStatusReport` — orchestration errors and reports.
