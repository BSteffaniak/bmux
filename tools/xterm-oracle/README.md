# xterm-oracle

Differential oracle backed by `@xterm/headless`. For each vector it feeds the
original bytes into one xterm.js terminal and bmux's recovery output into
another, feeds both the same tail, and compares cells, styles, cursor position
and visibility, the active buffer and the modes xterm.js exposes (including
mouse encoding). A recovery path that does not carry some of that state says
so per vector (`unrestored`).

The Rust side is `bmux_test_support::xterm_oracle`; the tests using it are:

- `packages/terminal-grid/tests/xterm_recovery_oracle.rs`: viewport repaint and
  snapshot hydration, over `tools/oracle-vectors/screen.toml`;
- `packages/attach_pipeline/tests/xterm_resync_oracle.rs`: the attach
  presenter and desync/resync pipeline, over
  `tools/oracle-vectors/attach-resync.toml` and seeded random streams.

Expected differences are listed in `divergences.json` and referenced by
scenario (`divergence = { xterm = "<id>" }`); an entry that stops reproducing
fails the run.

`@xterm/headless` is pinned exactly in `package.json` and `package-lock.json`
(installed with `npm ci`), and `divergences.json` records the version it was
blessed against (`blessed_against`); the oracle fails on any other version.

## Usage

```bash
(cd tools/xterm-oracle && npm ci)
cargo nextest run -p bmux_terminal_grid -p bmux_attach_pipeline --run-ignored only \
  -E 'binary(xterm_recovery_oracle) | binary(xterm_resync_oracle)' --no-capture
```
