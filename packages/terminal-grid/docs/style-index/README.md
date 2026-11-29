# Style index: foldhash retired for an owned index

`StylePalette` interns a style on every SGR change. Its index (style → first id) used to be a
`std::collections::HashMap<Style, u32, foldhash::fast::RandomState>` behind an `Arc`. It is now
`src/style/index.rs`: private, derived from the palette's id-ordered styles (still authoritative
for ids and serialization) and rebuilt from them whenever it does not cover them all.

- Every style packs losslessly into a 59-bit key (two 26-bit colors: two tag bits and 24 payload
  bits; seven flag bits).
- The first 8 keys sit inline in the palette and are compared all at once (no allocation, no
  hashing). The first match is the first id, so duplicated styles need no care.
- Past 8 styles, an open-addressing table of 8-byte slots (32-bit fingerprint, 32-bit id) behind an
  `Arc`, shared by clones until one inserts. A fingerprint's top bits pick the home slot, so
  growing re-homes slots without the keys; a matching fingerprint is confirmed by packing the
  style at that id again. First table 32 slots, doubling past 7/8 full: tables grow at the same
  palette sizes as std's map did (28, 56, 112, ...).
- The hash is fixed (`(key ^ SEED) * MULTIPLIER`, 128-bit product folded): no per-process seed, so
  simulations replay it exactly, and no clock or address reads. Programs choosing the styles can
  choose collisions: a lookup examines at most 64 slots; a style finding no room there grows the
  table if it is at least half full (chance), else goes to an ordered overflow `BTreeMap`
  (chosen collisions). Colliding styles cost a bounded probe and a logarithmic lookup, never a
  scan of the palette. `colliding_styles_overflow_and_stay_findable` forces 300 styles onto one
  home and checks every id through growth and a rebuild.
- The hot path is written as few functions with single-expression helpers: the render
  benchmarks' units of work count every function entry and branch taken in this crate.

foldhash leaves bmux's direct dependencies; it stays in the lockfile through `hashbrown`
(`indexmap`, wasmtime/cranelift).

## Correctness

Every returned id (`style_palette_benchmark <workload> ids`) and every replayed grid snapshot,
serialized palette included (`replay-<name> digest`), is identical between legs on all workloads
below. Unit tests (`src/style.rs`, `src/style/index.rs`): a differential test against a first-id
scan through clones (first lookup and insertion), replica appends with duplicates, `from_styles`
rebuilds and serde round trips, for palettes of 1 to 700 distinct mixed styles; lossless keys over
every flag combination and color tag; fixed fingerprints; forced collisions; plus the earlier
`replica_append_and_clone_keep_first_id_across_spill` and `packed_style_words_are_stable`.

## Workloads

Each batch interns into a fresh palette (or a clone of a prebuilt one). Frozen since the first
experiment: `tiny` (4 RGB styles cycled, 4096 calls), `indexed` (64), `churn` (4096 new),
`repeat` (1), `conflict` (8192 new with a shared blue channel, then revisited). Added:
`none` (palette construction only: the floor), `theme` (24 mixed fg/bg/flag styles cycled),
`wide` (512 mixed cycled), `truecolor` (4096 new mixed true-color styles, then 2048 revisited),
`clone-hit` (64 hits into a clone of a warmed 1025-style palette), `clone-insert` (32 hits and 32
new into such a clone), `rebuild` (161 lookups into a deserialized 1281-style palette with
duplicates, index built on first use). Replays run terminal output through a whole 120x40 grid:
`replay-logs` (six indexed colors), `replay-editor` (40 mixed styles at random positions),
`replay-gradient` (a full-screen true-color animation, 153,600 distinct styles).

## Results (Apple M5 Pro, macOS 27.2, Nix rustc 1.99.1, release profile)

Control is commit `d8fe2e70` (foldhash). Instructions are whole-process retired instructions for
512 batches (8 replays for `replay-*`), the minimum of 3 alternating runs per leg; `spread` in
`owned/instructions.txt` is (max - min) / min over those runs, the noise (control: 0.03-1.9%, one
24.9% outlier sample on churn). Allocation calls, requested bytes and peak live bytes are per
batch (per replay), fixtures excluded (`owned/allocations.txt`).

| Workload | Instr. M control → owned | Δ | Alloc calls | Requested bytes | Peak live bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| none | 43.44 → 42.73 | -1.6% | 4 → 2 | 120 → 55 | 120 → 55 |
| tiny | 408.27 → 250.01 | -38.8% | 8 → 4 | 568 → 235 | 432 → 160 |
| indexed | 420.86 → 364.11 | -13.5% | 16 → 11 | 9240 → 5675 | 5112 → 3000 |
| churn | 1044.53 → 639.98 | -38.7% | 28 → 23 | 589896 → 376715 | 319608 → 188472 |
| repeat | 407.40 → 249.03 | -38.9% | 6 → 3 | 272 → 115 | 256 → 100 |
| conflict | 2718.05 → 1911.93 | -29.7% | 30 → 25 | 1179728 → 753563 | 639096 → 376888 |
| theme | 415.60 → 386.88 | -6.9% | 12 → 7 | 2312 → 1227 | 1368 → 792 |
| wide | 497.66 → 415.72 | -16.5% | 21 → 16 | 58416 → 31579 | 40056 → 20040 |
| truecolor | 1219.62 → 852.09 | -30.1% | 27 → 22 | 467016 → 253835 | 319608 → 159816 |
| clone-hit | 49.03 → 48.20 | -1.7% | 0 → 0 | 0 → 0 | 0 → 0 |
| clone-insert | 61.24 → 55.99 | -8.6% | 5 → 4 | 89110 → 62430 | 73780 → 47100 |
| rebuild | 222.50 → 190.86 | -14.2% | 11 → 7 | 86076 → 32624 | 64592 → 24608 |
| replay-logs | 594.68 → 585.38 | -1.6% | 4086 → 4082 | 572282 → 571949 | 148778 → 148538 |
| replay-editor | 1340.70 → 1338.75 | -0.1% | 61 → 56 | 126904 → 124995 | 122296 → 121408 |
| replay-gradient | 2245.71 → 2045.81 | -8.9% | 85 → 80 | 18996760 → 12180867 | 10343616 → 6149248 |

`clone-hit` is 64 lookups over a large floor: net of `none`, 5.59M → 5.47M. `replay-editor` is
neutral (spreads 0.06-0.09%): interning is a small share of a whole grid's work there.

Render benchmarks (`scripts/perf-render.py`, 420x90, `owned/render.txt`): pane reader
instructions per frame -0.9% to -1.8% on every corpus except `plain-stream/rewritten` (+0.01%;
its output rules rewrite every SGR before the grid); client pipeline within ±0.1%, except idle
decorated frames (about 6.7K instructions a frame, ±40, never interning); allocations and
allocated bytes identical in every scenario; `check` passes against the committed baselines.
Units of work per frame (`owned/units-of-work.txt`): -0.37% to -0.62% (reader), -0.25% to 0.00%
(pipeline), no increase.

An intermediate version doubling at 3/4 full instead of 7/8 was 2-7 points faster on table-heavy
workloads but grew its table inside the reader's measured frames (one 4 KiB allocation in
`su-scroll` and `region-linefeed`, which fails the render gate): 7/8 keeps every growth where the
old map's was.

Tail latency: pending a quiet machine (see below).

## Reproducing

From the repository root in the Nix shell (`d=packages/terminal-grid/docs/style-index/owned`):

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

`candidate.patch`, `inline/`, `keyed/` and `arena/` are earlier, rejected designs with their
measurements: a lossless key under std's randomly seeded `HashMap` (more instructions on every
workload), 64 direct-mapped hints (churn and conflict doubled), a keyed primary table with a
sorted-tree spill (allocation counts unstable across seeds) and with an arena spill (31% more peak
memory). Their READMEs describe the harness as it was then; the frozen workloads are unchanged.
