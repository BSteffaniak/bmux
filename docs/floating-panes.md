# Floating panes

A floating pane lies above the tiled panes of a tab and runs a program like any
other pane. Hiding it does not stop its program.

## Keys

| Key          | Action                                                          |
| ------------ | --------------------------------------------------------------- |
| `ctrl+alt+f` | Hide or show the floating panes of the tab; open one if none is |
| `ctrl+alt+n` | Open another                                                    |
| `ctrl+alt+e` | Float the active tiled pane, or put a floating one back         |

The keys for every pane work on floating ones, too: `alt+t` goes to the next pane
and `alt+plus` and `alt+minus` resize the active one. After the prefix (`ctrl+a f`
and `ctrl+a e` by default), and without it in normal mode, `f` and `e` do what
`ctrl+alt+f` and `ctrl+alt+e` do.

The `tmux_compat` profile adds `ctrl+b *` to open, hide and show and `ctrl+b @` to
float or tile; `zellij_compat` adds `ctrl+p w` and `alt+f`, and `ctrl+p e`. Bind
other commands below as `plugin:bmux.tabs:COMMAND`, such as
`plugin:bmux.tabs:move-active-floating-pane --direction left`.

Emacs uses `C-M-f`, `C-M-n` and `C-M-e` itself, and so do readline and others with
Emacs keys. To move the command to another key, bind that key, and bind the old one
in normal mode only. A key you bind in any mode is no longer the plugin's, so
programs get it in insert mode:

```toml
[keybindings.global]
"alt+f" = "plugin:bmux.tabs:toggle-floating-panes"

[keybindings.modes.normal.bindings]
"ctrl+alt+f" = "plugin:bmux.tabs:toggle-floating-panes"
```

## Mouse

A click focuses a floating pane and raises it above the others. Drag its top
border to move it, and any other border or a lower corner to resize it. With
`behavior.mouse.resize_borders = false` every border moves it.

## Place and size

`--x`, `--y`, `--w` and `--h` take cells or percent of the area of the panes
(`--w 60%`), 60 percent and the middle of the area unless given. Cells of `--x` and
`--y` count from the corner of the screen:

```sh
bmux create-floating-pane --session dev --w 50% --h 20 --program htop
```

The defaults of new ones can be set:

```toml
[plugins.settings."bmux.tabs".floating_pane]
w     = "80%"
h     = "50%"
scope = "session"
```

A pane is always kept within the screen. On a screen that is too small it moves
and shrinks, and it returns to its own place and size when there is room again.

## Scope and layer

`--scope` says where a pane shows: `tab` (default), `session`, `pane` (with the
tiled pane it was opened from, and closed with it), `client` (in every session of
the client that opened it) or `server` (in every session, for every client).
The key hides and shows the first three; `client` and `server` panes always show.

A `client` pane whose client left, also at a restart, waits in the session it was
opened in for the next client there that may type.

Panes with a higher `--z` lie above those with a lower one. `--layer` (`pane`,
`floating`, `overlay`, `top`) comes before that.

Scope, order, place, size and whether they are hidden are kept when clients detach
and when the server restarts.

## Commands

`create-floating-pane`, `list-floating-panes`, `toggle-floating-panes` and
`toggle-pane-floating`; `focus-`, `raise-`, `lower-`, `move-`, `resize-` and
`close-floating-pane` take a `--pane-id`; `focus-next-floating-pane` and
`raise-`, `lower-`, `move-`, `resize-` and `close-active-floating-pane` act on the
focused floating pane, or on the topmost when a tiled pane has the focus. All take
`--session`; without it they act in the session the calling client has selected.

A pane that is put back into the layout goes beside the tiled pane that had the focus
last, half and half, not where it was before it floated. A tab keeps at least one
tiled pane: its only one cannot float.
