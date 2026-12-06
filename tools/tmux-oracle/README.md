# tmux-oracle

Head-to-head VT/screen differential oracle comparing `bmux_terminal_grid`
against a real isolated `tmux` server.

Feeds identical byte sequences into a detached `tmux` pane (`tmux -f /dev/null -L ...`)
and `TerminalGridStream`, then compares rendered visible text, joined wrapped
lines, cursor coordinates, alternate-screen state, and resize reflow.

Known intentional divergences are tracked in `divergences.json`.

## Usage

```bash
BMUX_TMUX_ORACLE=1 cargo test -p bmux_terminal_grid --test tmux_vt_oracle -- --nocapture
```
