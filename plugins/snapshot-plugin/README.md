# bmux_snapshot_plugin

Snapshot orchestration plugin for bmux.

Saves the state of every participant contributed to its participant
extension point (`bmux.snapshot.participant/v1`, from any plugin, bundled or
a dynamic library) into one combined envelope at
`<data dir>/runtime/bmux-snapshot-v1.json`, replaced atomically. Participants
report changes with `snapshot-changes-v1` `mark-dirty`; the plugin saves
once a change settles for its debounce window. It restores the saved file
in its host lifecycle startup step, before the host reports ready, and saves
the final snapshot in its persist-phase shutdown step. What it cannot restore
does not stop the rest: the file is kept as
`bmux-snapshot-v1.unrestored-<checksum>.json` beside it, whoever attaches first
is told, and saving goes on. A file that cannot be read at all is never
replaced; nothing is saved until it is out of the way. A restore into a
running server (`bmux server restore --yes`) is refused while a session runs
there, before it changes anything. Save, restore and
status are the typed `snapshot-state` and `snapshot-commands` services of
`bmux_snapshot_plugin_api`.

```toml
[plugins.settings."bmux.snapshot"]
enabled = true      # `behavior.restore_last_layout = false` turns it off too
debounce-ms = 1000
```

A managed server names its exact target with `BMUX_MANAGED_TARGET_ID` and
`BMUX_MANAGED_TARGET_IDENTITY`; its layouts are kept per target in a shared
catalog beside the snapshot file.
