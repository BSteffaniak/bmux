# bmux_sessions_plugin

Owns the runtime of each tab, which its contracts call a session: listing
them, creating them, ending them, and selecting them. Whole sessions (every
workspace and tab open together) belong to `bmux.workspaces`; see the
[vocabulary](../../docs/concepts.md#canonical-terminology). Dependents consume this plugin via \[`bmux_sessions_plugin_api`\].

This plugin is bundled into the `bmux` CLI by default via the
`bundled-plugin-sessions` feature.
