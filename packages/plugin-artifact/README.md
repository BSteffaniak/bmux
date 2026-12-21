# bmux_plugin_artifact

The metadata record a packaged bmux plugin carries in a dedicated object-file
section (`.bmux_plugin` on ELF, `__DATA,__bmux_plugin` on Mach-O, `.bmuxplg` on
PE), and `bmux-plugin-artifact`, the tool the plugin packager uses to read it.

A plugin's metadata (identity, roles, capabilities and its generated manifest)
is produced by plugin code. `scripts/package-plugin.py` evaluates it once per
build (`bmux-plugin-artifact observe`, a process compiled by the plugin's own
toolchain), and the SDK's packaged entry compiles it into the record (the
packager rebuilds the crate when it changes). Install, discovery and
`--declaration-of` then read the record with `bmux-plugin-artifact inspect`,
which never loads the library: no plugin initializer runs, and the reader's C
library or architecture never has to match the plugin's.

The crate has no dependencies on purpose: the packager compiles it with plain
`rustc` from whichever BMUX checkout a consumer pins, without resolving a Cargo
workspace.
