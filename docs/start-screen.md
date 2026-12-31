# The start screen

`bmux` without a command asks where to go on: every session of the server is there as a small
picture of what is in it, with its workspaces and tabs, the one used last first. The last card
starts a new session. [Bterm has the same screen](bterm-configuration.md) in its window, drawn on
the GPU.

| Key | What it does |
| --- | --- |
| arrows | choose another session |
| letters | find a session by its tabs, workspaces, folders or programs |
| `enter` | go into the chosen one |
| `space` | look closer, and back |
| `ctrl a` | always do this |
| `tab` | another scene |
| `esc` | back, and in the end out of `bmux` |

A click chooses a session, and one on the chosen session goes in. In a small terminal the
sessions are a list.

"Always do this" makes every later start go straight in: into the session used last, or into a new
one. `bmux --start-screen` asks again. What was ticked is kept in `start.json` in the state
directory (`bmux config path` tells where the configuration is). Settings come before it:

```toml
[start]
on_launch = "ask"        # or "continue", "fresh"
scene = "deep-space"     # or "living-light", "retro-glass", or "random" for another each time
motion = "calm"          # or "full", "off"
```

`on_launch = "saved"` is the same as `"continue"` here: a server brings its saved sessions back by
itself. Over SSH the sky stands still unless `motion` says otherwise, and after 20 seconds without
a key it rests everywhere.

Nothing is asked when a command names what to do (`bmux attach NAME`, `bmux new-session`), or when
`bmux` does not run in a terminal: that goes on in the session used last.
