# Python plugin UI example

A counter panel drawn by a Python plugin with the plugin UI SDK
(`packages/plugin-ui-python`): `view()` returns elements, `update(msg)`
changes the state, and `run(...)` serves it.

The plugin runs as one long-running process (`process_persistent_worker =
true`) and describes its UI on `example.python-ui/ui` (`stream` delivery).
Attach clients run the description with the Rust UI runtime; a click on an
element with `on_click` comes back as an `example.python-ui/ui/input` event,
the app updates, and the plugin publishes its new description.

See `docs/plugin-ui.md` for the model and `docs/plugins.md` for installing a
process plugin.
