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
3. **Input.** A click on the button, and the space an attach client
   allocates the panel, arrive through the shared attach input contract
   (`bmux_attach_input_protocol`): a `@provider-scoped` BPDL interface the
   plugin provides under its own capability
   (`provide attach_input.attach-input capability example.presentation.input;`)
   and serves with a generated provider
   (`provide_scoped::<dyn attach_input::v1::AttachInput>()`). The published
   presentation names that capability in its input endpoint, and attach
   clients invoke `handle-input` there through the generated endpoint. The
   provider runs the event through `PublishedUi::input`, publishes what
   changed and answers with the result.

`tests/both_modes.rs` drives the input path through the generated client,
bundled and as a dynamic library.

The JSON is `bmux_plugin::surface::PublishedPresentation`; see
`docs/plugins.md` and `docs/plugin-ui.md`.
