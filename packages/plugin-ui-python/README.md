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

The runtime publishes the UI as a presentation stream: the whole UI when an
attach client joins or asks for it, then only what changed, as service-codec
frames. Input arrives as invocations of the plugin's `presentation-input`
service: a click on an element with `on_click` becomes its message; keys reach
an element with `on_key(key) -> msg` once a click focused it (or the app's own
`key(key)`); wheel steps reach `on_scroll(delta) -> msg`. Attach clients also
send the space they allocate the UI, which it is then drawn at. `embed(pane,
width, height, interactive=False)` shows a terminal; an app with
`embed_resized(pane, width, height) -> msg` hears when one is laid out at a new
size.

The plugin's manifest declares the long-running process, the stream and the
input service (see `examples/process-plugin-python-ui/plugin.toml`):

```toml
runtime                   = "process"
process_persistent_worker = true
provided_capabilities     = ["<plugin id>.input"]

[[event_publications]]
delivery                     = "stream"
forward_to_streaming_clients = true
kind                         = "<plugin id>/presentation-stream"

[[services]]
capability   = "<plugin id>.input"
interface_id = "presentation-input"
kind         = "command"
```

Ship the `bmux_ui` directory next to the plugin's script. Change the app from
another thread (a timer, data arriving) with `Runtime.update(change)`, which
publishes what changed.

Modules: `codec` (the bmux service codec, typed-stable mode), `protocol` (the
process plugin protocol), `ui` (elements, the streamed runtime, the event
loop). Tests: `python3 -m unittest tests/test_frames.py` here; `tests/fixtures`
holds frames the Rust side decodes in its own tests.
