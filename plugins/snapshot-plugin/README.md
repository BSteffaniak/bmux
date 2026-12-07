# bmux_snapshot_plugin

Snapshot orchestration plugin for bmux.

Walks the `bmux_snapshot_runtime::StatefulPluginRegistry`, builds a
combined envelope over every registered `StatefulPlugin` participant,
debounces dirty marks, and persists the result to a CLI-configured
file path. Dispatches save/restore/status through the typed
`snapshot-state` and `snapshot-commands` BPDL-generated services defined
in `bmux_snapshot_plugin_api`.

The server binds it to explicit host ports
(`plugin_definition_with_runtime`) and drives startup restore and the final
snapshot itself. An unbound instance (`plugin_definition()`, or the plugin
loaded as a dynamic library) hosts itself: it persists nothing unless its
settings name a file, restores that file at activation before any write and
saves the final snapshot at deactivation. Its participants are those in the
state registry its activation was given (a private one as a dynamic library).

```toml
[plugins.settings."bmux.snapshot"]
snapshot-path = "/absolute/path/bmux-snapshot-v1.json"
debounce-ms = 1000
```
