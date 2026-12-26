# pty-conformance

Runs an external terminal conformance suite against bmux and gates on the
outcome of every test. The suite runs on a real pseudo-terminal whose output
goes through `bmux_terminal_grid`, and its queries (DA, DSR/CPR, DECRQM, OSC
colors, XTGETTCAP, DECRQSS, XTVERSION) are answered by bmux's own
`bmux_terminal_protocol` engine from the grid as of each query, as a pane's
are. The reply profile is the one bmux picks for the suite's `TERM`.

bmux has no XTWINOPS support (a pane's size belongs to its layout), so the
harness itself plays the window: `CSI 8 ; rows ; cols t` resizes the terminal
where it appears in the output, and `CSI 18 t` reports the size. No other
window operation is answered.

## Layout

- `suites/<name>.toml`: the suite's pinned GitHub revision and tarball
  SHA-256, its command line, terminal size and `TERM`, and its log format.
  `[[runs]]` names the arguments of each run of that command; no test may be
  in two of them.
  The tarball is fetched with `curl`, checked, and unpacked with `tar` into
  `$CARGO_TARGET_DIR/pty-conformance/<name>/<revision>/` (or `--cache-dir`);
  it is never vendored (esctest2 is GPLv2).
- `expectations/<name>.toml`: every test's expected outcome (`pass`, `fail`,
  `known-bug`: failed as the suite records for xterm, `skip`: needs a higher
  VT level than the suite is told), and in `[reasons]` why each `fail` fails.

A run fails on any difference from the expectations, in either direction (a
test that newly fails, or one that newly passes and should be promoted), and
on a `fail` without a reason.

## Running

Needs `python3`, `curl` and `tar`.

```bash
nix develop --command cargo run -p bmux_pty_conformance -- esctest2
```

It prints each difference and a summary line such as
`esctest2: 59 pass, 6 fail, 3 known-bug, 130 skip; 0 change(s) from ...`.

## Blessing

After a fix, or a change of revision or arguments, rewrite the expectations to
the run's outcomes and review the diff:

```bash
BMUX_BLESS=1 nix develop --command cargo run -p bmux_pty_conformance -- esctest2
```

Reasons of tests that still fail are kept; add one for each new `fail` (the
run keeps failing until every `fail` has one).

## esctest2 scope

One run takes the cursor-movement and editing tests (the `--include` pattern in
`suites/esctest2.toml`) at VT level 2, matching the VT100 class bmux reports in
its primary device attributes. Higher levels mostly add left/right margin
(DECSLRM) tests, which bmux does not implement.

A second run takes the mode and setting queries (DECRQM, DECRQSS) at VT level 4:
the suite skips them below levels 3 and 4, though bmux answers them. Those that
fail name modes and settings bmux does not have.
