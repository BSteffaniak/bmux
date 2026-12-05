# Python plugin UI example

A counter panel drawn by a Python plugin with the plugin UI SDK
(`packages/plugin-ui-python`): `view()` returns elements, `update(msg)`
changes the state, and `run(...)` serves it.

The plugin runs as one long-running process (`process_persistent_worker =
true`) and publishes its UI as a presentation stream
(`example.python-ui/presentation-stream`, `stream` delivery): the whole UI when
an attach client joins or asks for it, then only what changed. Clicks on its
regions arrive as invocations of the `presentation-input` service it declares.

See `docs/plugin-ui.md` for the model and `docs/plugins.md` for installing a
process plugin.
