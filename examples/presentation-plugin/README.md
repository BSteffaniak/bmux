# Presentation example

A tutorial: attach UI from a plugin that does not run inside the attach
client, with input. `src/lib.rs` walks through it in three steps:

1. **The UI** is a `bmux_plugin_ui` `PluginUi`: a counter with a button.
2. **Publishing.** `PublishedUi` runs it; at activation the plugin publishes
   the whole presentation (a right-hand panel) as retained JSON state on
   `example.presentation/presentation`, declared in its BPDL world as
   `publish "example.presentation/presentation" state forward;`. The server
   forwards it to every attach client (including later ones), which draws it
   through the same registries as the bundled sidebar and tab bar.
3. **Input.** A click on the button, and the space an attach client allocates
   the panel, arrive as invocations of `presentation-input/handle-input`
   carrying the `AttachInputEvent`. The plugin serves that operation raw
   (`native_services` with `route_service!`), runs the event through
   `PublishedUi::input`, publishes what changed and answers with the
   `AttachInputResult`.

The JSON is `bmux_plugin::surface::PublishedPresentation`; see
`docs/plugins.md` and `docs/plugin-ui.md`.
