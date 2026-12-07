# Keyed two-word palette index — keep production control

The unapplied `candidate.patch` is the last of three measured layouts. The style
vector and `Style::hash` are unchanged. Lookup uses a private 59-bit identity
(two tagged 26-bit colors plus seven flag bits, offset by one for an empty
sentinel). Eight unique styles fit inline in the shared index. After that a
per-index secret selects a start bucket: multiply each 32-bit half by a separate
64-bit coefficient, add an offset and take high bits. RandomState derives the
three coefficients once at promotion, not per lookup. Equality compares the
whole key. A probe examines at most 16 slots before an ordered-tree lookup;
overflow entries remain findable after growth. This is not a cryptographic hash.
The probe bound and tree, not secrecy alone, prevent unbounded collision chains.
Growth and lazy index reconstruction still have linear work. Existing palette
limits have not changed.

## Comparison on the frozen workloads

Median of three processes, except allocations (one process here; **see
fresh-seed repeats below**). Instructions are millions per 512 batches. p99 is
microseconds per batch, not per intern call.

| Workload | Instructions: control → final | Calls / requested bytes: control → final | p99: control → final |
| -------- | ----------------------------: | ---------------------------------------: | -------------------: |
| tiny     |                 408.3 → 306.8 |                            8/568 → 5/435 |             105 → 53 |
| indexed  |                 421.1 → 317.5 |                        16/9240 → 13/9795 |            172 → 277 |
| churn    |                1045.2 → 998.8 |                   28/589896 → 124/457827 |           8427 → 410 |
| repeat   |                 408.2 → 287.1 |                            6/272 → 4/315 |              51 → 76 |
| conflict |               2735.8 → 2467.9 |                  30/1179728 → 27/1277763 |         59279 → 1186 |

- `first.txt`: naturally aligned slots, half-load growth, eight probes. Good common instructions but churn allocated 769763 bytes versus 589896.
- `dense.txt`: 12-byte slots at four-byte alignment, three-quarter load, eight probes. Reduced requested bytes but conflict needed 306 allocations.
- `bounded.txt`: same compact slots, half load, 16 probes. Best measured conflict instructions; still not robust on allocations. `allocation-seeds.txt` contains 12 additional independent processes each for churn (25–160 calls) and conflict (27–1050). The allocation benefit is not reliable across seeds. Sequential keys need better dispersion before tuning the table further. Tail samples on the busy shared machine span milliseconds to tens of milliseconds. No end-to-end or cross-platform tail claim.

## Execution

Local Apple M5 Pro; same pinned Nix rustc 1.99.1 and release artifacts as the
previous experiments. No new Cargo target directory. `/tmp/grid65-keyed` was
reused across iterations (8.1 MiB at finish). The control binary and source were
retained from the previous freeze. From repository root:

```sh
d=packages/terminal-grid/docs/style-index
cmp /tmp/grid65-inline-ref/style.rs packages/terminal-grid/src/style.rs
bash "$d/inline/measure.sh" /tmp/grid65-inline-ref
# First and dense, each after rustfmt --edition 2024 packages/terminal-grid/src/style.rs:
bash "$d/inline/build.sh" /tmp/grid65-keyed
bash "$d/inline/measure.sh" /tmp/grid65-keyed
# Final: original build script refused ambiguous dependency filenames after another build.
# Same flags, explicit original release artifact names instead of wildcard selection:
bash "$d/keyed/build.sh" /tmp/grid65-keyed
bash "$d/inline/measure.sh" /tmp/grid65-keyed
for key in churn conflict; do for i in {1..12}; do /tmp/grid65-keyed/style_palette_allocations "$key"; done; done
```

All three completed candidate builds passed 247 package unit tests, including a
zero-coefficient forced-collision test exercising misses, growth, overflow and
retrieval. Reference tests previously passed (246). After restoring control,
source `cmp`, `git diff --check -- packages/terminal-grid` and `patch --dry-run
-p1 < packages/terminal-grid/docs/style-index/keyed/candidate.patch` passed.
Only experiment artifacts remain from this iteration. No production or manifest
changes, global build, nextest, or remote execution. This is not a Cargo
integration, Clippy, simulation or release sign-off.
