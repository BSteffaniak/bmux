# Contiguous overflow arena: allocation count fixed, cutover rejected

`candidate.patch` keeps the keyed primary table and its 16-probe cap. Overflow
is a compressed binary trie in one geometrically growing `Vec`: one leaf for the
first key, then a branch and a leaf per distinct additional key. Child indices
survive relocation. Branch bit positions strictly decrease, bounding each
descent by key width regardless of seed; leaf equality checks the entire key.
Insert needs at most two descents and amortized arena growth, not a
sorted-vector suffix shift. A resize or clone can still copy storage. Palette
IDs and packed `Style::hash` are unchanged.

## Worst observations, not median seeds

32 fresh allocation processes and 32 separate timing processes per workload per
leg. Timing uses 32 warmups and 512 timed batches per process (fresh palette per
batch). Seeds are natural and unpaired; row numbers are **not** reproducible
seed values. Peak is allocator-accounted live requested bytes above the
post-fixture baseline, not RSS or realloc-internal overhead. All entries below
except instructions are maxima, taken independently; the p99 column is the
largest within-process p99. Max single batch includes scheduling pauses. Control
was measured first, not interleaved; do not attribute all wall-clock differences
to the implementation.

| Workload | Calls, control → arena |      Peak bytes | Worst p99, µs | Slowest batch, µs | Median retired instructions, millions / 512 batches |
| -------- | ---------------------: | --------------: | ------------: | ----------------: | --------------------------------------------------: |
| tiny     |                  8 → 5 |       432 → 360 |       80 → 51 |        1399 → 125 |                                           409 → 311 |
| indexed  |                16 → 13 |     5112 → 6768 |    101 → 1172 |        644 → 5154 |                                           422 → 319 |
| churn    |                28 → 25 | 319608 → 418032 |     490 → 348 |        5073 → 759 |                                          1055 → 909 |
| repeat   |                  6 → 4 |       256 → 300 |       73 → 44 |         174 → 213 |                                           407 → 292 |
| conflict |                30 → 31 | 639096 → 835824 |    886 → 3382 |      3758 → 27791 |                                         2736 → 2311 |

Conflict's old per-node overflow reached 1050 allocation calls in a previous
sample; this arena's worst observed was 31, **not** a guarantee for all seeds.
Unlike individual tree nodes, overflow growth now makes logarithmically many
allocation requests. But churn and conflict both used ~31% more peak live memory
than production. Instruction improvement is insufficient to switch. Revisit the
primary table's growth/slot footprint before optimizing spill again; worst tails
also need independent confirmation on a quieter host. Both full measurement
logs, including cumulative requested bytes, are adjacent.

## Execution (repository root, local Nix rustc 1.99.1)

```sh
d=packages/terminal-grid/docs/style-index
bash "$d/keyed/build.sh" /tmp/grid65-inline-ref
bash "$d/arena/measure.sh" /tmp/grid65-inline-ref > "$d/arena/control.txt"
# Candidate implementation after control freeze (reproduce with candidate.patch)
bash "$d/keyed/build.sh" /tmp/grid65-keyed
bash "$d/arena/measure.sh" /tmp/grid65-keyed > "$d/arena/arena.txt"
```

Control 246/246 and arena 248/248 package unit tests passed, including forced
primary collisions, first-ID preservation and deep trie misses. Reused existing
release artifacts/output directories. Restored control source passed `cmp
/tmp/grid65-inline-ref/style.rs packages/terminal-grid/src/style.rs`; `patch
--dry-run -p1 < packages/terminal-grid/docs/style-index/arena/candidate.patch`,
scoped `git diff --check`, example rustfmt check, and `CARGO_NET_OFFLINE=true
cargo machete --with-metadata packages/terminal-grid` passed. `cargo clippy
--offline --locked -p bmux_terminal_grid --all-targets -- -D warnings` timed out
waiting for the shared build lock (60s); dependent nextest did not run. No
global suite, prohibited test, root integration edit or push.
