# bmux_snapshot_plugin

Snapshot orchestration plugin for bmux.

Saves the state of every participant contributed to its participant
extension point (`bmux.snapshot.participant/v1`, from any plugin, bundled or
a dynamic library) into one combined envelope at
`<data dir>/runtime/bmux-snapshot-v1.json`, replaced atomically. Participants
report changes with `snapshot-changes-v1` `mark-dirty`; the plugin saves
once a change settles for its debounce window, or after ten windows if changes
never pause. What was closed they report with `snapshot-removals-v1`
`mark-removed`: it is saved after 50 ms, or half a second after the last such
save. A change during a save, and one whose save failed, is saved by the
next. A save that changes nothing leaves the file as it is. It restores the saved file
in its host lifecycle startup step, before the host reports ready, and saves
the final snapshot in its persist-phase shutdown step. What it cannot restore
does not stop the rest: whoever attaches first is told, a copy of the file is
kept, and saving goes on. A restore into a running server
(`bmux server restore --yes`) adds what is missing there, and leaves what runs as
it is. `snapshot-adopt-v1` does the same with the layout another managed target
saved, which stays saved; whoever asks makes sure that its server has stopped.
Save, restore and status are the typed `snapshot-state` and
`snapshot-commands/v2` services of `bmux_snapshot_plugin_api`.

## Copies

A snapshot that was not wholly restored, or that has sections of plugins that
are not loaded, is kept beside the snapshot file. Like the snapshot, a copy holds
commands and paths.

- `bmux-snapshot-v1.unrestored-<checksum>.json` holds a session that was not
  restored, or may hold one. It stays until you remove it, once you have its
  sessions back or no longer want them.
- `bmux-snapshot-v1.leftover-<time>-<checksum>.json` holds only sessions that were
  restored, and something else that was not. The five newest are kept, and the one
  `bmux server status` names.

To go back to a copy, stop the server, put the copy in place of
`bmux-snapshot-v1.json`, and start the server. It replaces what was saved since.

A file that cannot be read at all is never replaced: nothing is saved while it is
there. Move it away and run `bmux server save`. (A restore into a running server
that finds such a file moves it to `bmux-snapshot-v1.unreadable-<time>.json`
itself, unless the server found it so when it started.) If the file can be read
again, for example after its permissions were corrected, restart the server or run
`bmux server restore --yes` to restore it: a server that stops does not replace a snapshot it never restored. It
saves the sessions that ran to `bmux-snapshot-v1.running-<time>.json` beside it,
which can be put back like a copy and also stays until you remove it.

When a copy could not be
written, for example on a full disk, nothing is saved either. That is tried again
until it works, at least every 10 seconds while there is a change to save, as is
a save that failed; `bmux server save` tries at once. While nothing is saved, the
status bar says "layout not saved", and `bmux server status` why.

```toml
[plugins.settings."bmux.snapshot"]
enabled = true      # `behavior.restore_last_layout = false` turns it off too
debounce-ms = 1000
```

A managed server names its exact target with `BMUX_MANAGED_TARGET_ID` and
`BMUX_MANAGED_TARGET_IDENTITY`; its layouts are kept per target in a shared
catalog, `bmux-managed-snapshots-v1.json`, beside the snapshot file. A copy of
one target's snapshot (`…unrestored-<target>-<checksum>.json`) is a catalog with
only that target's entry. To go back to it, replace that entry under `targets`
in the catalog, not the whole file, which holds the other targets' layouts.
