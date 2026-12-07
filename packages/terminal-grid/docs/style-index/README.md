# Style index: foldhash retired for an owned index

`StylePalette` interns a style on every SGR change. Its index (style → first
id) used to be a
`std::collections::HashMap<Style, u32, foldhash::fast::RandomState>` behind an
`Arc`. It is now
`src/style/index.rs`: private, derived from the palette's id-ordered styles
(still authoritative
for ids and serialization) and rebuilt from them whenever it does not cover them
all.

- Every style packs losslessly into a 59-bit key (two 26-bit colors: two tag bits and 24 payload
  bits; seven flag bits).
- The first 8 keys sit inline in the palette and are compared all at once (no allocation, no
  hashing). The first match is the first id, so duplicated styles need no care.
- Past 8 styles, an open-addressing table of 16-byte slots (the key plus one, so an empty slot is
  zero, and the id) behind an `Arc`, shared by clones until one inserts. A hit is one key
  comparison; a probe never reads the palette's styles. First table 32 slots, doubling past 7/8
  full: tables grow at the same palette sizes as std's map did (28, 56, 112, ...), and each is
  smaller than that map's (16 bytes a slot against 21 a bucket).
- The hash is fixed (`(key ^ SEED) * MULTIPLIER`, 128-bit product folded): no per-process seed, so
  simulations replay it exactly, and no clock or address reads. Programs choosing the styles can
  choose collisions: a lookup examines at most 64 slots; a style finding no room there grows the
  table if it is at least half full (chance), else goes to an ordered overflow `BTreeMap`
  (chosen collisions). Colliding styles cost a bounded probe and a logarithmic lookup, never a
  scan of the palette. `colliding_styles_overflow_and_stay_findable` forces 300 styles onto one
  home and checks every id through growth and a rebuild.
- The hot path is written as few functions with single-expression helpers: the render
  benchmarks' units of work count every function entry and branch taken in this crate.

foldhash leaves bmux's direct dependencies; it stays in the lockfile through
`hashbrown`
(`indexmap`, wasmtime/cranelift).

## Correctness

Every returned id (`style_palette_benchmark <workload> ids`) and every replayed
grid snapshot,
serialized palette included (`replay-<name> digest`), is identical between legs
on all workloads
below. Unit tests (`src/style.rs`, `src/style/index.rs`): a differential test
against a first-id
scan through clones (first lookup and insertion), replica appends with
duplicates, `from_styles`
rebuilds and serde round trips, for palettes of 1 to 700 distinct mixed styles;
lossless keys over
every flag combination and color tag; fixed hashes; forced collisions; a first
table built from
repeated inline keys holding each once; plus the earlier
`replica_append_and_clone_keep_first_id_across_spill` and
`packed_style_words_are_stable`.

## Workloads

Each batch interns into a fresh palette (or a clone of a prebuilt one). Frozen
since the first
experiment: `tiny` (4 RGB styles cycled, 4096 calls), `indexed` (64), `churn`
(4096 new),
`repeat` (1), `conflict` (8192 new with a shared blue channel, then revisited).
Added:
`none` (palette construction only: the floor), `theme` (24 mixed fg/bg/flag
styles cycled),
`wide` (512 mixed cycled), `truecolor` (4096 new mixed true-color styles, then
2048 revisited),
`clone-hit` (64 hits into a clone of a warmed 1025-style palette),
`clone-insert` (32 hits and 32
new into such a clone), `rebuild` (161 lookups into a deserialized 1281-style
palette with
duplicates, index built on first use). Replays run terminal output through a
whole 120x40 grid:
`replay-logs` (six indexed colors), `replay-editor` (40 mixed styles at random
positions),
`replay-gradient` (a full-screen true-color animation, 153,600 distinct styles).

## Results (Apple M5 Pro, macOS 27.2, Nix rustc 1.99.1, release profile)

Control is commit `d8fe2e70` (foldhash). Instructions are whole-process retired
instructions for
512 batches (8 replays for `replay-*`), the minimum of 3 alternating runs per
leg; `spread` in
`owned/instructions.txt` is (max - min) / min over those runs, the noise
(control: 0.10-1.31%).
Allocation calls, requested bytes and peak live bytes are per
batch (per replay), fixtures excluded (`owned/allocations.txt`).

| Workload        | Instr. M control → owned |      Δ | Alloc calls |     Requested bytes |    Peak live bytes |
| --------------- | -----------------------: | -----: | ----------: | ------------------: | -----------------: |
| none            |            43.59 → 43.00 |  -1.4% |       4 → 2 |            120 → 55 |           120 → 55 |
| tiny            |          408.72 → 247.77 | -39.4% |       8 → 4 |           568 → 235 |          432 → 160 |
| indexed         |          420.89 → 275.62 | -34.5% |     16 → 11 |         9240 → 7467 |        5112 → 4104 |
| churn           |         1043.64 → 699.09 | -33.0% |     28 → 23 |     589896 → 507531 |    319608 → 258120 |
| repeat          |          407.42 → 247.34 | -39.3% |       6 → 3 |           272 → 115 |          256 → 100 |
| conflict        |        2727.08 → 1829.41 | -32.9% |     30 → 25 |   1179728 → 1015451 |    639096 → 516168 |
| theme           |          415.86 → 291.88 | -29.8% |      12 → 7 |         2312 → 1483 |        1368 → 1048 |
| wide            |          496.67 → 338.75 | -31.8% |     21 → 16 |       58416 → 47707 |      40056 → 32328 |
| truecolor       |         1217.69 → 849.55 | -30.2% |     27 → 22 |     467016 → 384651 |    319608 → 258120 |
| clone-hit       |            48.82 → 46.81 |  -4.1% |       0 → 0 |               0 → 0 |              0 → 0 |
| clone-insert    |            61.15 → 57.18 |  -6.5% |       5 → 4 |       89110 → 78814 |      73780 → 63484 |
| rebuild         |          222.45 → 189.78 | -14.7% |      11 → 7 |       86076 → 65136 |      64592 → 49184 |
| replay-logs     |          594.54 → 585.43 |  -1.5% | 4086 → 4082 |     572282 → 571949 |    148778 → 148538 |
| replay-editor   |        1340.97 → 1320.10 |  -1.6% |     61 → 56 |     126904 → 125763 |    122296 → 121920 |
| replay-gradient |        2256.49 → 2069.14 |  -8.3% |     85 → 80 | 18996760 → 16374915 | 10343616 → 8377488 |

`clone-hit` is 64 lookups over a large floor: net of `none`, 5.23M → 3.81M.

Render benchmarks (`scripts/perf-render.py`, 420x90, `owned/render.txt`): pane
reader
instructions per frame -2.3% to -4.4% on every corpus except
`plain-stream/rewritten` (+0.02%;
its output rules rewrite every SGR before the grid); client pipeline within
±0.2%, except idle
and animated decorated frames (about 6.8K instructions a frame, +60 to +80,
measured at a load
of about 60: those frames never intern and their units of work are unchanged, so
this is the
macOS counter's kernel share); allocations and allocated bytes identical in
every scenario;
`check` passes against the committed baselines. Units of work per frame
(`owned/units-of-work.txt`): -0.98% to -1.66% (reader), -0.84% to 0.00%
(pipeline), no
increase.

Two intermediate versions were rejected. Doubling at 3/4 full was faster on
table-heavy
workloads but grew its table inside the reader's measured frames (one 4 KiB
allocation in
`su-scroll` and `region-linefeed`, failing the render gate); 7/8 keeps every
growth where the
old map's was. 8-byte slots (a 32-bit fingerprint and the id, a match confirmed
by packing the
style at that id again) used less memory but were 3.3% slower at the median on
`replay-editor`
(`owned/latency-v1*.txt`: 30 rounds, 5927 µs against 5736 and 5735 for two
copies of control)
with the same retired instructions: the confirmation read the palette's styles
again and
branched twice more on color tags programs choose at random.

## Tail latency

`owned/latency.txt`: 15 rounds of every workload, each round running control, a
second copy of
control (`control-b`, the noise reference) and owned in rotating order. It
started at a 1-minute
load of 2.9 and ended at 8.4. `owned/latency-replay30.txt` has 30 more rounds of
the replays, at
loads of 8 to 13. The figures are µs per batch (per replay). The medians are
taken across rounds
of each process's p50 and p99 (512 timed batches after 32 warmups).

| Workload                    | med p50: control / control-b / owned | med p99: control / control-b / owned |
| --------------------------- | -----------------------------------: | -----------------------------------: |
| tiny                        |                   25.9 / 26.1 / 10.5 |                   34.3 / 36.0 / 14.6 |
| indexed                     |                   27.1 / 27.1 / 11.9 |                   34.6 / 35.6 / 15.2 |
| churn                       |                 111.5 / 111.8 / 53.3 |                 148.8 / 142.8 / 81.6 |
| repeat                      |                   21.7 / 21.6 / 10.5 |                   27.2 / 27.7 / 12.0 |
| conflict                    |                259.9 / 254.5 / 139.4 |                342.4 / 300.3 / 199.0 |
| theme                       |                   27.7 / 27.7 / 14.6 |                   35.3 / 32.6 / 19.5 |
| wide                        |                   41.4 / 41.5 / 19.6 |                   50.8 / 52.5 / 29.3 |
| truecolor                   |                 160.1 / 160.0 / 62.0 |                195.9 / 193.7 / 139.7 |
| clone-hit                   |                      0.4 / 0.4 / 0.2 |                      0.5 / 0.5 / 0.3 |
| clone-insert                |                      1.6 / 1.7 / 1.4 |                      2.0 / 2.0 / 1.8 |
| rebuild                     |                   17.8 / 17.7 / 10.5 |                   23.9 / 25.1 / 15.9 |
| replay-logs                 |             2557.2 / 2547.7 / 2492.9 |             2860.4 / 2910.3 / 2907.4 |
| replay-editor               |             5732.3 / 5755.4 / 5687.8 |             6688.6 / 6567.2 / 6790.2 |
| replay-gradient             |          11696.5 / 11467.0 / 10894.4 |          23191.9 / 16413.0 / 15448.7 |
| replay-logs (30 rounds)     |             3635.1 / 3635.4 / 3413.5 |             4610.2 / 4442.9 / 4138.5 |
| replay-editor (30 rounds)   |             6730.6 / 6807.5 / 6655.6 |             8999.5 / 8640.5 / 8519.1 |
| replay-gradient (30 rounds) |          13840.2 / 13540.3 / 11813.4 |          24471.4 / 24442.6 / 18864.9 |

Owned's median p50 is lower than both controls on every workload. On the palette
workloads, its
median p99 is about half of control's. Two replay p99s in the 15-round run came
out above one or
both controls: replay-logs (+1.6% over control) and replay-editor (+1.5% and
+3.4%). Neither held
up: in the 30-round run owned's median p99 is the lowest of the three on all
three replays
(replay-editor -5.3% and -1.4%). Worst p99 and the slowest single batch differ
by up to 17x
between the two controls, so they cannot rank the legs. They are recorded in the
files.

## Reproducing

From the repository root in the Nix shell
(`d=packages/terminal-grid/docs/style-index/owned`):

```sh
git checkout d8fe2e70 && bash $d/build.sh /tmp/style-control   # control
git checkout - && bash $d/build.sh /tmp/style-owned
cp -r /tmp/style-control /tmp/style-control-b                  # noise reference for latency
bash $d/check.sh /tmp/style-control /tmp/style-owned > alloc.txt && python3 $d/cmpcheck.py alloc.txt
bash $d/instr.sh 3 /tmp/style-control /tmp/style-owned > instr.txt && python3 $d/cmpinstr.py instr.txt
bash $d/latency.sh 15 /tmp/style-control /tmp/style-control-b /tmp/style-owned > lat.txt
python3 $d/cmplat.py lat.txt
```

## Earlier candidates (kept for the record)

`candidate.patch`, `inline/`, `keyed/` and `arena/` are earlier, rejected
designs with their
measurements: a lossless key under std's randomly seeded `HashMap` (more
instructions on every
workload), 64 direct-mapped hints (churn and conflict doubled), a keyed primary
table with a
sorted-tree spill (allocation counts unstable across seeds) and with an arena
spill (31% more peak
memory). Their READMEs describe the harness as it was then; the frozen workloads
are unchanged.
