# xterm-oracle

Differential terminal recovery oracle backed by `@xterm/headless`.

Verifies that replaying a `bmux_terminal_grid` keyframe
(`full_screen_repaint_bytes` +
cursor/mode restoration) followed by a live `tail` byte stream lands on the
exact same
cell, style, color, and cursor state as feeding `initial + tail` directly to
xterm.js.

## Usage

```bash
cd tools/xterm-oracle
npm ci
cd ../..
BMUX_XTERM_ORACLE=1 cargo test -p bmux_terminal_grid --test xterm_recovery_oracle
```
