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
