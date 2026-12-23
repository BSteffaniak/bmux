# Render path performance: reproducible metrics

Wall time on a developer machine moves with load more than the differences worth
measuring, so
the render path is measured by numbers that do not:

- **Allocations and allocated bytes** per frame and phase, and **bytes written** to the host
  terminal per frame: exact, run to run and machine to machine.
- **Units of work** per frame: every function entry and counted region a scenario executes, from
  a coverage-instrumented build. Exact on any machine and OS, with a per-function profile that
  says which code does the work and how often it runs.
- **Instructions retired** per frame and phase: each scenario runs three times and each frame
  keeps its fewest instructions, which strips interrupts and other noise (they only ever add).
  Run to run they differ by about 0.01% (0.07% at worst); they are tied to the architecture and
  toolchain, so baselines are per OS.

All three gate: CI fails on any increase. Latency on a real terminal
(`bmux-bench replay`) is the
last check, not the gate. None of it touches application code: the counting
allocator, probes and
instrumentation live in the benchmarks, `bmux_bench` and
`scripts/perf-render.py`.

## What is measured

| Benchmark            | Where                                                                                                | Phases per frame                                                                                                                                                                                                                                 |
| -------------------- | ---------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Client pipeline      | `pipeline_bench::pipeline_metrics` (`packages/attach_pipeline`)                                      | `apply` (pane output into the client's grids), `render` (painting and presenting), `observe` (preparing and publishing for an observer), `relay` (an animated decoration's change, from encoding on the server to relaying on the client)        |
| Pane reader          | `runtime::ingest_bench::ingest_metrics` (`plugins/pane-runtime-plugin`)                              | `read`: one PTY read as the reader handles it (`follow_chunk`: shell metadata filtered, then the pane's grid parsed in one pass that also answers queries and finds images; then mode tracking and the output push)                              |
| Root plugin surfaces | `runtime::attach::runtime::surface_bench::surface_metrics` (`packages/cli`, feature `surface-bench`) | `publish` (a producer's publication reaching the surface registry), `wire` (the same publication from an out-of-process producer: JSON encoded, decoded and lowered), `render` (the attach frame, from the registry change to the bytes written) |
| Component frames     | `component_bench::component_metrics` (`packages/tui-components`, feature `all`)                      | `render`: one `Terminal::draw` of composition components (building them, layout, paint and encoding), with the picture cache and without it (`/no-cache`)                                                                                        |
| City racer           | `racer_metrics` (`packages/tui-components`, test `city_racer_bench`)                                 | `step` (the simulation steps a frame runs), `draw` (the 3D view rendered and painted as cells, the HUD and minimap, and the terminal's diff and output; or the frame prepared for a pixel presenter)                                             |

Scenarios: every generated corpus (`bmux_bench::corpus`) at 420×90; the busiest
without scroll
passthrough, with an observer, and across two panes; scattered edits; four panes
decorated by the
decoration renderer (borders and titles, its intent sampled before every frame
as the attach
client samples it), one streaming (`plain-stream/decorated`) or none
(`idle/decorated`), or none
with the first title a clock changing every frame, relayed as the decoration
view pushes it
(`animated/decorated`, deltas) and as whole scenes
(`animated/decorated/whole-scenes`); the busiest
corpora with redaction configured (`/redacted`, one AWS access key pattern);
Kitty and
sixel images beside streaming output and moving each frame; and, for the reader,
text with a Kitty
image every 30 frames, and text with output rules rewriting every colour and
title
(`plain-stream/rewritten`: about 21% more than the same text unfiltered, every
SGR replaced). Each scenario runs 300 frames and measures the 270 after a
30-frame warm-up.

Root plugin surfaces run at 160×48: one pane streaming a log beside a sidebar
split (a list of
cards painted as text runs, a hit region per card and the selection metadata
copying needs) and
under a tab strip (a hit region per tab). Per frame nothing else changes
(`surfaces/idle`), one
card's status changes (`surfaces/sidebar-card`, also measured over the
out-of-process `wire`), the
hovered tab moves and is shown the way producers show hover today, by
republishing and marking the
frame dirty (`surfaces/hover-sweep`), a menu opens or closes over the panes
(`surfaces/menu`), or
a toast stack grows or empties (`surfaces/toasts`).

Component frames run at 200×60 through the terminal presenter's path: 58 rows of
styled text and a ticker row that changes every frame
(`components/static-ticker`), the same rows all changing every frame
(`components/all-change`), the same rows changing every second and every third
frame (`components/period-2`, `components/period-3`: the cache's warm-up worst
case), 120 boxed cards on a plane that pans a column a frame
(`components/plane-pan`), a bordered dialog in an overlay over those rows while
the ticker changes (`components/overlay`), a virtual list of bordered cards and
one of one-line labels scrolling a row a frame (`components/list-cards`,
`components/list-rows`), 56 live items with opaque bodies on a plane panning
a column a frame (`components/plane-bodies`), and 120 such items drawn as
thumbnails while the plane pans a column a frame (`components/plane-thumbnails`)
or zooms a step a frame (`components/plane-thumbnail-zoom`), and a 400-item
selectable list and table painted by their host under the ticker while the
selection moves every ten frames, with the caller's data revision declared
(`components/selectable-list`, `components/table`) and without it
(`components/selectable-list-undeclared`, `components/table-undeclared`); each also without
the picture cache (`/no-cache`). The cached and uncached runs must write the same bytes.

The city racer (`examples/city_racer`) runs at 200×60 with seed 42, a race of 5
rivals and 40 traffic cars, a scripted driver following the racing line and a
fixed 30 fps clock: 30 warm-up frames and 120 measured, with the default options
(`racer/drive`), the 256-colour palette dithered in motion (`racer/drive-dithered`),
and frames prepared for a presenter that draws pictures, so the view is also drawn
at 8×16 pixels per cell and staged as an image (`racer/drive-pixels`, and at night,
with point lights and lit windows, `racer/night-pixels`). See
[the raster3d plan](raster3d-and-city-racer.md#r5-results).

`pipeline_soak` and `ingest_soak` replay workloads ten times over and fail when
live bytes keep
growing through the second half: history, caches, retained images and the image
registry must be
bounded.

The primitives are in `bmux_bench`: `allocations` (a counting global allocator,
per-thread counts,
process-wide live and peak bytes), `instructions` (`perf_event_open` on Linux,
counting this
thread's user-space instructions; `proc_pid_rusage` on macOS, which counts
kernel instructions too,
so the minimum across repeats matters there), `metrics` (per-phase recording,
repeats, the JSON
report, comparison against a baseline) and `work` (reading coverage profiles
into units of work).

## Running

From the repository root, in the Nix shell:

```sh
scripts/perf-render.py check                  # gate against docs/perf-baselines/render/<bench>-<os>.json
scripts/perf-render.py check --soak --work    # and the memory soaks and units of work (what CI runs)
scripts/perf-render.py update [--work]        # rewrite this OS's baselines after an improvement
scripts/perf-render.py compare master         # A/B: master against HEAD, every metric and its change
scripts/perf-render.py work --scenario full-repaint --top 20   # where a scenario's work goes
scripts/perf-render.py profile pipeline --scenario full-repaint # where its time goes, sampled
```

A check prints `improved (the baseline can be lowered)` when a number drops well
below its
baseline; commit the updated baseline with the change so the gain cannot be
lost. Allocations and
bytes allow 1% (or one allocation) for differences between platforms' standard
libraries;
instructions allow 2% plus 1,000 per frame, since code generation moves them by
about a percent (generic code is compiled into each crate using it, and with one
codegen unit a change elsewhere in that crate shifts inlining); units of work,
which code generation cannot move, allow 0.2%. Baselines are per OS; CI
uploads its reports, and a missing Linux baseline is taken from that artifact.
CI's Linux runners
count no instructions, so the Linux baselines gate allocations, bytes and units
of work. A machine whose
instruction counts legitimately differ from the baseline's runs with
`BMUX_BENCH_GATE_INSTRUCTIONS=0`.

Units of work come from a build with `-C instrument-coverage` in its own target
directory
(`$CARGO_TARGET_DIR-coverage`), one process per scenario (`BMUX_BENCH_ONLY`, one
repeat), read with
`llvm-profdata` of the same toolchain: `LLVM_PROFDATA`, the toolchain's
`llvm-tools-preview`
component, or the flake's `llvm-tools` package (kept out of the dev shell so its
toolchain, and the
target directory named after it, stay as they are). The benchmark library and
modules are left out
of the counts. Units count executions, not instructions: they say what ran and
how often, and
instructions say what it cost.

Units of work and instruction totals do not say what each function costs: a call
into a hasher
counts as one unit like a getter, an inlined body counts toward its caller, and
library code such
as `memcpy` is not instrumented. `profile` ranks functions by sampled self time
instead: it builds
a bench with symbols, replays one scenario in a loop (`pipeline_bench_loop`,
`ingest_bench_loop`) and samples it with the system profiler (`sample` on macOS,
`perf` on Linux):

```sh
scripts/perf-render.py profile ingest --scenario full-repaint --top 30
scripts/perf-render.py profile pipeline --scenario idle/decorated   # or plain-stream/decorated
```

Samples vary from run to run; use them to find what to change, and the gated
numbers to prove the
change. To find where allocations come from, use [dhat](https://docs.rs/dhat).

The macOS baselines were last re-recorded at `22826461c` (Apple M5 Pro, `update --work`). The
recording before it was about 340 commits old: client render instructions had grown 15–35% past
it (a full repaint 14.5M to 17.5M) without the gate noticing on CI, which counts no instructions
there. Two further `check --work` runs of the same tree, on a machine loaded by other builds,
stayed within −0.6% and +1.4% of the recorded instructions, with allocations, bytes and units of
work exact. The root plugin surface benchmark had stopped compiling when the presentation
registries gained allocation feedback; it was fixed with that recording, and its units of work
(`work-surface-macos.json`) are gated from then on.

Compact cells (plane phase F1, see
[plane-foundation-plan.md](plane-foundation-plan.md#f1-compact-cells)) then took client render
15% lower for a full repaint (17.5M to 14.8M instructions) and about a third lower for
streaming, scrolling and scattered edits, with observer preparation 51–76% lower and root plugin
surfaces 6–45% lower, allocations and output unchanged; the baselines were re-recorded with it.

## Results

The first revision that measured (`e06ff6ab`: master plus the metrics, nothing
changed) against the
work since, per frame at 420×90 on an Apple M-series machine, from the
committed baselines. The
client now keeps its panes current with frames (see
[terminal-architecture.md](terminal-architecture.md)): `apply` is decoding and applying them, and
`frame` is the server building them, which replaces the client parsing pane
output.

| Scenario                                                    | Phase                 | Allocations    | Instructions           | Bytes written     |
| ----------------------------------------------------------- | --------------------- | -------------- | ---------------------- | ----------------- |
| Full repaint                                                | client apply          | 42,274 → 0     | 65.1M → 4.9M (−93%)    | 128,475 → 128,475 |
| Full repaint                                                | server frame build    | — → 4          | — → 3.2M               |                   |
| Full repaint                                                | client render         | 120 → 24       | 22.8M → 14.5M (−36%)   |                   |
| Streaming text                                              | client apply          | 1,409 → 3      | 2.24M → 0.18M (−92%)   | 4,769 → 4,769     |
| Streaming text                                              | server frame build    | — → 3          | — → 0.13M              |                   |
| Streaming text                                              | client render         | —              | 1.35M → 1.01M (−25%)   |                   |
| Four decorated panes, one streaming                         | client render         | 15,158 → 1,413 | 18.6M → 4.3M (−77%)    | 30,929 → 30,929   |
| Four decorated panes, a clock title (whole scenes → deltas) | relay                 | 24 → 14        | 0.149M → 0.056M (−62%) |                   |
| Four decorated panes, a clock title (whole scenes → deltas) | client render         | 1,505 → 1,481  | 1.69M → 1.64M          | 43 → 43           |
| Full repaint, without → with redaction                      | client render         | 24 → 39        | 14.5M → 17.5M (+20%)   | 128,475 → 128,475 |
| Streaming text, without → with redaction                    | client render         | 27 → 42        | 0.93M → 1.06M (+14%)   | 4,769 → 4,769     |
| Moving sixel image                                          | client apply + render | 7,270 → 52     | 23.6M → 5.0M (−79%)    | 104,180 → 85,639  |
| Full repaint                                                | pane reader           | 101,285 → 2.8  | 136.9M → 14.4M (−89%)  |                   |
| Streaming text                                              | pane reader           | 3,380 → 6      | 4.75M → 0.70M (−85%)   |                   |
| Scrolling (SU)                                              | pane reader           | — → 0.02       | 0.91M → 0.49M (−46%)   |                   |
| Text with Kitty images                                      | pane reader           | 11,715 → 29    | 8.99M → 0.71M (−92%)   |                   |

Bytes written change only where intended (a moving raster image repairs its
footprint, not the
screen). Memory: the pane reader keeps one grid instead of two, history lines
are stored compactly
(10,000 full lines of plain text, 190 columns wide, take 3.3 MiB; a pane keeps at most 8 MiB),
and a client no longer keeps a parser per pane.

What changed, each its own commit with its numbers:

- Allocation: escape-sequence parameters parse into a stack buffer; grid rows are erased and
  scrolled in place; per-chunk buffers keep their storage; the sixel encoder writes straight into
  its output; image keys and pane image bytes are shared; frames are written and applied as bytes,
  each row decoded into the storage of the row it replaces.
- Parser CPU: styles are interned through a hash index; runs of printable ASCII are written a row
  segment at a time; CSI and DCS parameters are taken in runs.
- One pass on the server: input modes come from the grid, and terminal queries are answered by
  an observer of the grid's own parse, instead of separate scanners.
- Frames: clients (desktop and mobile) apply damage frames instead of parsing pane output, so
  their cost follows screen size and frame rate, not how much a program writes.
- Images: the content cache survives raster repairs; a moved raster image repaints only its old
  footprint.
- History lines are stored compactly (this one trades about 8% streaming CPU for memory).
- Found with `profile` (sampled time, which the counts above do not rank): style interning hashed
  two packed words with foldhash instead of SipHash field by field; one-byte cell text and frame
  text written without copy calls; frame lines of ASCII decoded a byte per cell; runs of one-byte
  cells painted and encoded at once; the output buffer's phase scan skips sequence bodies; chunks
  without an image start skip the image interceptor; escapes are found with memchr; control
  sequence parameters reuse one buffer in one pass; no per-chunk allocation or per-sequence
  memset in the reader; image positions follow each grid operation in the one parse, not a byte
  at a time; image strings are found by the grid's own parse instead of a scan ahead of it (text
  reads 1–3% fewer instructions, Kitty image reads 6%). Colour-only SGR changes are written directly, without building the reset and
  difference forms to compare.

## Known costs left

- **Client render** is still the client's largest cost (14.8M instructions for a full repaint,
  about 390 a cell, down from 17.5M before compact cells): converting the replica's rows into
  the compositor's cells and encoding the SGR changes a colourful screen needs. The compositor's
  cells are 16-byte `Copy` values since plane phase F1
  ([plane-foundation-plan.md](plane-foundation-plan.md#f1-compact-cells)), so comparing,
  copying and diffing them is memory work; what remains is per-cell conversion and encoding.
- **The server still runs a separate scanner for shell metadata** (about 0.6% of a read, and only
  where a read holds an OSC), and the raw output fan-out for the readers that remain (playbook,
  recording).
- **The render rebuilds a compositor plan every frame** (about 15 small allocations).
- **Redaction matches every row it paints**: building each painted row's text and running the
  patterns over it (with the regex crate's literal prefilter) is about 33,000 instructions a
  420-column row. Rows a frame skips, and every row when no rules are configured, cost nothing.
- **A changed decoration layer is planned from scratch**: one clock title changing costs the
  render about 1.6M instructions and 1,500 allocations (the layer sampled, lowered from paint
  commands and diffed again), against about 0.1M when nothing changed.
- **Cluster replication** still moves pane output between nodes as bytes.
