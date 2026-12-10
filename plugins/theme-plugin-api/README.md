# bmux_theme_plugin_api

Typed public API of the bmux theme plugin: the settings-provider protocol
(`bpdl/theme-settings.bpdl`). A plugin that owns the settings of a theme's
components provides `theme-settings-form` and `theme-settings-commands`; the
theme plugin calls them through the generated clients for every settings
provider a theme marks `external = true`.
