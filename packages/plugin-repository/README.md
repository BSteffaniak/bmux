# bmux_plugin_repository

Signed plugin repositories for any host built on `bmux_plugin`: the index
format, its verification, planning, installing, activating and rolling back
plugins, and publishing a repository. It has no user interface and no product
names; the host passes its paths, target, accepted builds, built-in repositories
and bundled plugins.

A repository is a folder of static files, served by any web server or read
directly: `index.json`, which holds a signed payload and its signatures, and
plugin libraries named by digest. The crate documentation describes the format
and the rules.

A signature shows who published a plugin, not that the plugin is safe: plugins
are native code with the user's full access. Say so before installing one.
