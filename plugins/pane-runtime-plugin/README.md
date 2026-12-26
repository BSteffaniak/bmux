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

## Shell callback images

Nested shells report to their pane by running a copy of the server's executable
(`BMUX_SHELL_CALLBACK`), so that rebuilding or updating bmux does not take it away from
running panes. Every build a server ran leaves one, in
`<state>/runtime/shell-integration/callback-images`. A server removes what is not needed
each time it starts:

- **Unfinished copies**, once no process is writing them. On Linux a copy has no name until
  it is complete, so a killed server leaves none; only file systems without unnamed files,
  and earlier versions of bmux, do. On macOS an unfinished copy must also be a day old.
- **Images of other builds** (Linux only), unless a live process of the user runs or maps the
  image, has it open, or names it in its arguments or environment. A process without a
  terminal, such as a tmux server or another daemon started from a pane, counts by its
  environment only until the image has been unused for 14 days.

On macOS and Windows, images of other builds stay: which processes use one cannot be told
there. While no bmux server runs, the directory can be deleted.

A shell that such a daemon starts after its image has gone runs without the nested-shell
hooks, and prints nothing.
