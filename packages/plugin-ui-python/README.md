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
the element set is defined once, there.

Elements: `text`, `spans`, `row`, `column`, `stack`, `spacer`, `canvas`
(with `op_text`, `op_fill`, `op_clear`), `place`, `layer` (menus, popovers,
modal dialogs: anchored in the terminal or attached beside an element),
`virtual_list`, `embed` (a pane) and `terminal` (a terminal the plugin drives
with `Runtime.write_terminal(id, data)`; an app's `redraw_terminals(runtime)`
redraws them when a client joins or lost output, and `terminal_input(id,
data)` takes keys typed into interactive ones). Every element takes the same
options: `key`, `width`/`height` (cells or `"fill"`), `padding`,
`background`, the handlers `on_click`, `on_activate`, `on_double_click`,
`on_right_click`, `on_focus_lost` (messages) and `on_key`, `on_scroll`,
`on_paste`, `on_pointer` (functions returning one), `focusable`,
`focus_on_hover`, `hover`/`pressed`/`focused` styles, `tooltip`, `cursor`,
`role` and `caret`. A misspelled option is an error.

A `Style` can draw its underline `"Curly"`, `"Dotted"`, `"Dashed"` or `"Double"`
(`underline_style`), in its own color (`underline_color`), and link its text to
an `http`, `https`, `mailto` or `file` URI: `Style(link="https://example.com")`,
with a `link_id` shared by parts of one link in several places. The host shows
other links as plain text.

An app has a `view()`, shown as one surface where `run(app, layout=...)`
says, with its own `key(key)` and `paste(text)` taking what no element does;
or a `surfaces()` returning `surface(name, element, layout=None, on_key=...,
on_paste=...)` values, each placed by its own layout (one without a layout
shows only its layers). An app with `embed_resized(content, width, height)`
hears when an embed is laid out at a new size.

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
publishes the UI if it changed. Updates run one at a time.

A plugin that also calls bmux, serves typed operations or keeps values uses
`bmux_plugin` beside it, which shows an app with `Plugin.show(app,
layout=...)`: see `docs/plugin-author-api.md`, "Plugins in Python".

Modules: `codec` (the bmux service codec, typed-stable mode), `protocol` (the
process plugin protocol), `ui` (elements, the description, the event loop).
Tests: `python3 -m unittest tests/test_*.py` here; `tests/fixtures` holds
what the Rust side decodes and runs in its own tests.
