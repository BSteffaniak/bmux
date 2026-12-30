# bmux_workspaces_plugin

Owns workspaces and the sessions they make up: names, per-client active/previous
workspace selection, and lifecycle commands. Tabs remain contexts; workspaces add no PTY,
runtime, or process allocation.

- Each workspace belongs to one session, and a session lasts as long as it has a
  workspace. Workspaces saved by builds from before there were several belong to
  the server's main one, which has no name until someone gives it one.
- `next` and `previous` stay in the session the client is in.
- `whole-sessions-state-v1` lists the sessions, `whole-sessions-commands-v1`
  creates, renames, switches to and ends them, and `whole-sessions-list-v1` is the
  retained state presenters follow.
- A client is in the workspace of its selected tab. Listing and `next`,
  `previous` and `last` all start from that one.
- `last` returns to the workspace the client was in before. Client ids are new
  for each connection, so a new attachment starts from what its principal did
  last. A client's own history goes when its connection ends.
- Closing a workspace moves its tabs to another one, then removes its record.
  When a step fails the workspace is still there and can be closed again.
  Closing the only one leaves a new `default`. Should that fail after tabs
  moved, they are in a workspace with a numbered name, which becomes `default`
  when you close the first one again (not after a server restart in between).
- A tab whose workspace is gone belongs to the default workspace or, when that
  was closed, to the first one.
