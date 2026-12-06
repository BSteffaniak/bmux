# pty-conformance

Generic, MPL-2.0 headless PTY conformance harness for running **out-of-tree**
terminal test suites (including copyleft suites such as GPLv2 `esctest2`)
against `bmux_terminal_grid` and `bmux_pty` without vendoring any copyleft code.

## How it works

1. Spawns the external test command on a real `bmux_pty::PtyCommand`.
2. Feeds all PTY output through `bmux_terminal_grid::TerminalGridStream` via
   `process_observed(...)`.
3. Answers live VT queries (`DSR 5n/6n` CPR, `DA1`, `DA2`, `XTWINOPS 14t/18t/8t`,
   and `DECRQM`) directly from the live `TerminalGrid` state back to the child's
   PTY input.
4. Optionally parses an `esctest2` logfile and enforces a `--min-pass N`
   regression floor.

## Running `esctest2` locally (out-of-tree)

```bash
git clone --depth 1 https://github.com/ThomasDickey/esctest2.git /tmp/esctest2
cargo run --manifest-path tools/pty-conformance/Cargo.toml -- \
  --esctest-log /tmp/esctest.log \
  --min-pass 55 \
  -- python3 /tmp/esctest2/esctest/esctest.py \
     --expected-terminal xterm \
     --max-vt-level 2 \
     --timeout 1 \
     --no-print-logs \
     --logfile /tmp/esctest.log \
     --include='test_(CUP|CUU|CUD|CUF|CUB|CNL|CPL|CHA|VPA|HPA|HPR|HPB|VPR|VPB|CHT|CBT|ED|EL|ECH|IL|DL|ICH|DCH|SU|SD|DECSC|DECSTBM|BS|CR|LF|HT|NEL|RI|IND|REP)_'
```
