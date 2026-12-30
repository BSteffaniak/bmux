# Sharing a tab between terminals of different sizes

A tab has one layout, and each of its panes has one terminal size, but
several terminals (a laptop, a phone, a second monitor) can be attached to it at
once. The `bmux.pane_runtime` plugin sizes the tab from one of them.

## Who sizes a tab

By default the terminal that most recently used the tab sizes it:

- Attaching to the tab, or switching to it, takes its size.
- Focusing, clicking or zooming a pane takes it.
- Resizing a terminal takes it when that terminal has focus. A terminal resized
  while unfocused (for example by a window manager rearranging windows) only
  reports its new size and takes the tab the next time it is used.
- Typing takes it once the terminal that has it has been idle for a moment
  (400 ms by default), so two people typing at once do not resize the programs
  on every keystroke.
- The `claim_viewport` action takes it explicitly: `prefix =` by default, or
  `bmux claim-viewport`.

The mobile app attaches without taking the size: it shows the tab at the
size another terminal gave it (so opening it, rotating the phone or showing the
keyboard leaves a desktop's layout alone) until you type on it, which takes the
tab as attaching would. It names itself after the device in these hints.

When the terminal that sizes a tab detaches, the most recently used terminal
still attached takes over. Terminals that only view a tab (observers, or
clients the policy does not let resize panes) never size it.

## On the other terminals

A terminal that does not size the tab shows it at the tab's size. When
that is smaller than the terminal, the area the tab does not reach is
filled with a dim dotted pattern; when it is larger, the tab is cut off at
the terminal's edge. Either way the status hint says which terminal sizes it,
at what size, and which key takes it:

```text
sized by laptop (120x40) | Ctrl-A = take | Ctrl-A ? help
```

A terminal names itself with `BMUX_CLIENT_NAME`, or its host name.

## Configuration

```toml
[plugins.settings."bmux.pane_runtime".viewport]
# latest (default): the terminal that most recently used the tab.
# first: the earliest attached terminal still attached.
# largest / smallest: the largest or smallest content area on each axis
#   across every attached terminal.
sizing = "latest"
# How long the sizing terminal must be idle before another terminal's typing
# takes the tab (0 to 60000 ms).
typing_hold_ms = 400
```

With `first`, `largest` or `smallest`, using a terminal does not move the size,
and `claim_viewport` reports that the setting decides it.
