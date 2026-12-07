# Inline common lookup + keyed spill: do not switch

The tested, unapplied `candidate.patch` adds 64 direct-addressed ID hints (256
inline bytes per palette). A hit validates the full style against the
append-only ID vector without hashing, allocation, or Arc mutation. On a miss,
palettes of at most eight entries scan for the first ID. Larger palettes use
`std::collections::HashMap` with standard randomized keys and the original
packed `Style::hash`. Hint collisions cannot choose a wrong ID or create a
linear scan of a large palette. The vector still determines IDs and wire shape.
The hint array also increases clone size; allocation counters do not measure
that cost.

Same local Nix toolchain and machine as the first experiment. Control was frozen
and measured before implementing the candidate. The previous three workload
definitions are unchanged. `repeat` uses one RGB style for 4096 requests.
`conflict` uses 8192 unique RGB foregrounds with identical blue channels and
then revisits them in reverse (16384 calls/batch, same inline slot). Every
metric ran in a separate process. Each instruction sample covers 512 fresh
batches including process overhead; p99 is the nearest-rank sample from 512
timed batches after 32 warmups. Allocation counts and requested bytes cover one
batch without fixture construction.

| Workload | Retired instructions, millions (control → inline) | Allocations / requested bytes |   p99 µs/batch |
| -------- | ------------------------------------------------: | ----------------------------: | -------------: |
| tiny     |                                     409.9 → 330.3 |                 8/568 → 5/307 |   162.5 → 52.7 |
| indexed  |                                     421.5 → 358.7 |             16/9240 → 15/9247 |    41.3 → 61.4 |
| churn    |                                   1043.3 → 2027.7 |         28/589896 → 27/589903 | 1289.0 → 374.1 |
| repeat   |                                     407.6 → 329.6 |                 6/272 → 4/187 |    64.1 → 52.7 |
| conflict |                                   2755.5 → 5937.0 |       30/1179728 → 29/1179735 | 3173.8 → 908.0 |

Instructions and p99 are medians of three processes; `reference.txt` and
`candidate.txt` preserve **all** samples. Shared-machine p99 was unstable (one
control conflict p99 exceeded 27 ms); it does not establish a churn latency win.
Even median batch time roughly doubled for conflict. Reject on the repeatable
instruction regression, irrespective of tail noise. Real replay, clone footprint
impact and other platforms are unverified. No integration edits are needed.

## Commands from repository root

```sh
d=packages/terminal-grid/docs/style-index/inline
bash "$d/build.sh" /tmp/grid65-inline-ref
bash "$d/measure.sh" /tmp/grid65-inline-ref
# After implementing candidate.patch, without changing the harness:
bash "$d/build.sh" /tmp/grid65-inline-cand
bash "$d/measure.sh" /tmp/grid65-inline-cand
```

Both builds and all measurements succeeded; 246/246 terminal-grid unit tests
passed on each leg, including a control-first replica-append/clone/duplicate-ID
regression. The scripts specify all compiler flags, allocator and timing
commands. `cargo build --offline --locked --release -p bmux_terminal_grid
--example style_palette_benchmark --example style_palette_allocations` timed out
waiting for the shared cache lock (120 s and 30 s). Both legs instead used the
Nix `rustc` and identical existing release dependency artifacts; no claim of a
full Cargo integration run. On the restored source, `patch --dry-run -p1 <
packages/terminal-grid/docs/style-index/inline/candidate.patch`, scoped `git
diff --check` and `rustfmt --edition 2024 --check
packages/terminal-grid/src/style.rs
packages/terminal-grid/examples/style_workload/mod.rs` succeeded. Package Clippy
did not complete (cache lock); package Machete timed out, and nextest was not
rerun. No global suite was invoked.
