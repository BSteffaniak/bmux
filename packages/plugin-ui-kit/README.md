# bmux_plugin_ui_kit

The pieces bmux's own panels are made of, for any plugin UI built on
`bmux_plugin_ui`: a palette derived from the active theme, text cut to cells,
cards with a focus ring laid out in a grid, buttons, switches, a search field,
gradient sliders and a color picker.

Everything is drawn in cells (half blocks and box drawing), so it looks the same
in every terminal. Nothing here keeps a timer or talks to a host: a view calls a
function and gets an `Element`.
