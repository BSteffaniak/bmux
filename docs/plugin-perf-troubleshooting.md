# Plugin Perf Troubleshooting

Use this guide when plugin perf gates fail or CI compare output reports
regressions.

## 1) Reproduce Locally With Artifacts

```bash
./scripts/perf-plugin-command-latency.sh \
  --iterations 20 \
  --warmup 5 \
  --max-p95-ms 250 \
  --max-p99-ms 350 \
  --artifact-json /tmp/plugin-command-latency.json

./scripts/perf-plugin-runtime-matrix.sh \
  --iterations 20 \
  --warmup 5 \
  --artifact-dir /tmp/plugin-runtime-matrix
```

For scale behavior:

```bash
./scripts/perf-plugin-runtime-matrix.sh \
  --iterations 8 \
  --warmup 2 \
  --scale-profile medium \
  --artifact-dir /tmp/plugin-runtime-matrix-scale
```

## 2) Distinguish Startup Noise vs Steady-State Regression

- Compare `startup_ms` to steady-state metrics (`latency_steady_ms`).
- A large startup spike with healthy steady-state can indicate cold cache/process startup noise.
- Re-run with warmup and multiple iterations before treating as a true regression.

## 3) Compare Against the Baseline Commit

Absolute timings from another machine say nothing about a change, so compare
against the baseline commit on your own machine, as CI does:

```bash
./scripts/perf-plugin-ab-gate.sh --pr-base origin/master --artifact-dir /tmp/plugin-perf-ab
```

`/tmp/plugin-perf-ab/runtime-matrix/ab-compare.md` lists, per scenario, both
builds' medians, the paired change and its 95% interval, and a verdict:

- `SLOWER`: the whole interval is above the threshold (the gate fails)
- `FASTER`: the whole interval is below minus the threshold
- `NO_CHANGE`: the interval lies within plus or minus the threshold
- `INCONCLUSIVE`: the interval straddles the threshold; rerun with more
  `--iterations` (or on a quieter machine) to narrow it

To compare two builds you already have:

```bash
./scripts/perf-plugin-runtime-matrix.sh \
  --bmux-bin ./candidate/bmux \
  --baseline-bin ./baseline/bmux \
  --iterations 30 --warmup 3 \
  --artifact-dir /tmp/plugin-perf-ab
```

## 4) What to Include in Perf PRs

- command lines used (`iterations`, `warmup`, scale profile/count)
- the baseline commit and the `ab-compare` table
- whether failures were startup-only or steady-state
