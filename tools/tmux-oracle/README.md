# tmux-oracle

Head-to-head VT/screen differential oracle comparing `bmux_terminal_grid`
against a real, isolated `tmux` server (`tmux -f /dev/null -L <socket>`).

Every scenario in `tools/oracle-vectors/screen.toml` is printed into a
detached tmux pane and fed to a `TerminalGridStream`. The oracle compares:

- visible text (`capture-pane -p`, trailing blanks trimmed);
- wrapped lines joined (`capture-pane -p -J`) against bmux's soft-wrap flags;
- every cell's text and attributes (`capture-pane -p -e -N`, decoded by a
  fresh grid);
- cursor position and visibility, alternate screen, insert/origin/wrap modes,
  application cursor/keypad and mouse tracking/encoding, from tmux format
  variables.

A scenario tmux is expected to differ on names an entry of `divergences.json`
(`divergence = { tmux = "<id>" }`). The run fails when a scenario differs
without one, and when an expected divergence no longer reproduces. Graphics
(Kitty, Sixel, iTerm2) and the Kitty keyboard protocol are outside what this
oracle compares: tmux passes them through, bmux interprets them.

## Usage

```bash
cargo nextest run -p bmux_terminal_grid --run-ignored only \
  -E 'binary(tmux_vt_oracle)' --no-capture
```
