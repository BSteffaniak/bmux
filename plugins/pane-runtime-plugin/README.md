# bmux_pane_runtime_plugin

Owns pane runtime for bmux: PTY handles (spawned via `bmux_pty` terminal pairs),
per-session layout tree, per-pane output fanout buffer, per-pane
terminal-protocol + structured cursor + shell-integration parsers, per-pane
resurrection state, per-session attach viewport.

Other plugins and the attach client reach it through its generated BPDL
services. Its host reaches it through the host extension points it
contributes to (snapshot participant, connections, and the
`bmux.host.lifecycle/v1` release step that stops every pane at shutdown).
It reaches its host through host ports: the wire-event sink, client
principals, attach tokens, shutdown progress, and the recording producer
sink its pane output and input are recorded through. The shell and terminal
its panes run come from its `terminal` activation settings, which a server
selects from its configuration.
