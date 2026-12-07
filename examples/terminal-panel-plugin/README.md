# Terminal panel example

`bmux plugin run example.terminal_panel open [--program PROGRAM]` runs `PROGRAM`
(`top`
by default) in a terminal of its own, a program session outside any layout,
and shows it in a right-hand panel of the attach view. Terminals start only on
a user's request, which is why this is a command and not activation.

The panel is a presentation published as retained state on
`example.terminal_panel/presentation`. Under its title it embeds the
terminal's content: an item `{ "Embed": { "rect": ..., "content": PANE_ID } }`.
Attach clients compose embedded content as they compose panes, so the terminal
shows with its colors, cursor and graphics as its output arrives, and the
plugin publishes nothing more. The content keeps its own size: the plugin
starts the terminal at the size of the cells it embeds it in. The embed is
interactive and the plugin shares the terminal's input
(`pane-runtime-shared-input-v1`), so a click on it focuses it and keys, paste
and
the pointer reach the program.

`bmux_plugin_ui` plugins embed with `Element::embed(content)`; Python ones with
`bmux_ui.embed(content, width, height)`. See `docs/plugin-ui.md`.
