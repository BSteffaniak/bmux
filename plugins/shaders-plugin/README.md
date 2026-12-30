# bmux_shaders_plugin

Changes the shaders that bterm windows draw while they run: `bmux shaders status`, `toggle`,
`set`, `preset` and the rest, and keys bound to them (`plugin:bmux.shaders:toggle crt`). Its panel
is the Effects section of the theme plugin's Appearance panel; `bmux shaders panel` opens it.

A window decides what it draws and reads shaders from its own machine. It registers with this
plugin and says what it draws; commands wait here until it says that it carried them out. See
`docs/bterm-shaders.md`.
