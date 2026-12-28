# bmux_shaders_plugin

Changes the shaders that bterm windows draw while they run: `bmux shaders status`, `toggle`,
`set`, `preset` and the rest, keys bound to them (`plugin:bmux.shaders:toggle crt`), and a panel
with a control for every parameter (`bmux shaders panel` in an attached bmux).

A window decides what it draws and reads shaders from its own machine. It registers with this
plugin and says what it draws; commands wait here until it says that it carried them out. See
`docs/bterm-shaders.md`.
