# Perf Baselines

`render/<bench>-<os>.json` are the render path's reproducible metrics
(allocations, bytes
written and instructions per frame) and `render/work-<bench>-<os>.json` its
units of work, written
by `scripts/perf-render.py update --work`. They gate: CI fails on any growth.
See `docs/development/render-performance.md`.

Wall-clock timings are not stored here. They differ between machines (the same
`bmux plugin list --json` measures 160–270 ms across CI runners), so the
plugin
runtime perf gate measures the baseline commit and the candidate on the same
machine instead; see `docs/plugin-performance-usability-gates.md`.

`bterm/*.json` are the exception: recorded measurements of bterm's
keystroke latency, idle cost, renderer CPU and server memory on one named
machine (see `docs/bterm-performance.md`, "Measurement harness"), kept so later
work can be compared with them by rerunning the same tools on that machine.
They are records, not gates: nothing checks a run against them.
