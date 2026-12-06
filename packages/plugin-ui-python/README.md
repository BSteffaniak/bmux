# bmux_ui: attach UI for Python plugins

The Python counterpart of `bmux_plugin_ui`. An app has a `view()` that returns
elements and an `update(msg)` that changes its state; `run(app, layout=...)`
serves it from a long-running process plugin:

```python
from bmux_ui import Style, column, run, split, text


class Counter:
    def __init__(self):
        self.clicks = 0

    def view(self):
        return column([
            text(f" clicked {self.clicks} times "),
            text(" [ + ] ", Style(reverse=True), on_click="increment"),
        ])

    def update(self, msg):
        self.clicks += 1


run(Counter(), layout=split("right", 22))
```

The runtime describes the UI (`bmux_plugin_ui::described::Description`, on
`<plugin id>/ui`) whenever it changes or an attach client asks for it; attach
clients lay it out, paint it and take its input with the Rust UI runtime, so
the element set is defined once, there. Handlers fire back as events: a click
on an element with `on_click` becomes its message; keys reach an element with
`on_key(key) -> msg` once a click focused it (or the app's own `key(key)`);
wheel steps reach `on_scroll(delta) -> msg`. `embed(pane, width, height,
interactive=False)` shows a pane; `terminal(id, width, height)` shows a
terminal the plugin drives itself with `Runtime.write_terminal(id, data)` (an
app with `redraw_terminals(runtime)` redraws them when a client joins, and
`terminal_input(id, data)` takes keys typed into interactive ones). An app
with `embed_resized(content, width, height) -> msg` hears when an embed is
laid out at a new size. Sizes are cells or `"fill"`.

The plugin's manifest declares the long-running process and the stream (see
`examples/process-plugin-python-ui/plugin.toml`):

```toml
runtime                   = "process"
process_persistent_worker = true

[[event_publications]]
delivery                     = "stream"
forward_to_streaming_clients = true
kind                         = "<plugin id>/ui"
```

A plugin with terminals also declares `<plugin id>/terminal-output` the same
way.

Ship the `bmux_ui` directory next to the plugin's script. Change the app from
another thread (a timer, data arriving) with `Runtime.update(change)`, which
publishes the UI if it changed.

Modules: `codec` (the bmux service codec, typed-stable mode), `protocol` (the
process plugin protocol), `ui` (elements, the description, the event loop).
Tests: `python3 -m unittest tests/test_description.py` here; `tests/fixtures`
holds what the Rust side decodes and runs in its own tests.
