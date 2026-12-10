# Plane foundation plan and the picture-cache decision

The foundation for a zoomable, pannable view in the TUI framework (the Plane) and
the one invariant change it needs. This document records an approved
architectural decision and the phased plan that carries it out; it does not
change any invariant yet.

## Status

- **Decision:** approved by the maintainer (Braden Steffaniak), 2026-12-09.
- **Invariant text:** unchanged until phase F4. `INVARIANTS.md`,
  `docs/tui-framework.md` and the architecture checks keep their current wording
  until pictures (F3) exist and the picture cache (F4) lands with the updates
  listed under [What F4 must change](#what-f4-must-change).
- **Plan progress:** F0 is complete (frame snapshots and baselines; see
  [F0 deliverables](#f0-deliverables)). F1 to F8 are not started.

## Vocabulary

Generic framework code uses these names. Nothing generic in BMUX may be named
"graph", "node" or "edge"; applications built on the framework keep their own
domain names.

| Term | Meaning |
| --- | --- |
| Plane | The zoomable, pannable component (`bmux_tui_components` feature `plane`). |
| Item | A thing placed on a plane, identified by a stable caller-owned `ItemId`. |
| Connector | A line drawn between items. |
| Zone | A grouped area of a plane, behind or around items. |
| Overview | The small map of the whole plane and the visible region. |
| Detail level | How an item is drawn at a zoom: `live`, `reflowed`, `thumbnail`, `label`, `point`. |
| Picture | A retained recording of a component subtree's complete paint output, in local coordinates. |
| Projection | The transform family pictures and planes are drawn through: integer translate, uniform scale, affine, projective. |

## Decision: picture caches

### Context

The framework currently forbids keeping paint output between frames:

- `docs/tui-framework.md` (Validation) requires architecture checks to prove
  that rendered-row caches are not reintroduced.
- `packages/tui-components/README.md` lists wrapped-row caches as an
  unsupported integration pattern.
- `INVARIANTS.md` (Reusable TUI and interaction) allows the framework to retain
  only reconstructible derived data, never application authority, and requires
  painting and interaction to use the same layout, transforms and clipping.

These rules exist because past row caches were partial (cells without hit,
selection or semantic metadata), were rebuilt by the application from terminal
cells, and drifted from the layout that painted them.

A plane needs to draw many component subtrees at once, at several detail
levels, through scaling projections, at interactive frame rates. Repainting
every subtree every frame does not meet that; replaying a recording of a
subtree's output through a projection does.

### Decision

Allow **picture caches**: retained recordings of a component subtree's full
paint output, once pictures (F3) exist. A picture cache is permitted only when
all of the following hold.

1. **Complete.** A picture records everything the subtree's paint produced:
   every cell (symbol, width, wide continuation, complete style), cursor
   requests, hit regions, focus scopes, semantics, selection scopes, fragments
   and text runs, image contributions and occlusions, hyperlinks, damage, scroll
   hints and moves, and it reports the cells it writes exactly as the paint
   did, so the runtime's write tracking (written and painted spans, and the
   changed cells of a frame painted in place) cannot tell them apart. Replaying a
   picture is indistinguishable from painting the subtree: the frame snapshot of
   a replay, taken with write tracking on in both modes, equals the frame
   snapshot of a paint, byte for byte.
2. **Local.** A picture is recorded in the subtree's local coordinates and is
   drawn only through the painting context's projection and clip, so every
   channel follows the same transform. Offscreen content contributes no visible
   or interactive metadata, as for a paint.
3. **Derived and reconstructible.** A picture is produced by painting. It is
   never edited, never assembled from terminal cells, and never consulted as
   application or control state.
4. **Keyed.** A cached picture is keyed by (component identity, paint revision,
   size, layout environment). A change to any of them misses the cache; a
   layout revision change implies a new size or a new paint.
5. **Droppable.** The framework may drop any cached picture at any time, for
   memory pressure, environment change or no reason, and repaint instead. No
   behavior depends on a cache hit.
6. **Bounded.** Cache memory is bounded and its use is reported with the other
   structural performance counters.
7. **Framework-owned.** Applications and components do not read or write cache
   entries; they supply stable identities and honest revisions, as for
   `LayoutCache`.

### Scope of the exception

The exception covers only framework picture caches meeting every condition
above. It does not readmit:

- application-side row, line or text caches rebuilt from rendered cells;
- caches of cells without their metadata;
- any cache that substitutes for layout, or that applications consult as
  state.

These remain forbidden, and the architecture checks continue to reject them.

### Proposed invariant wording (lands with F4)

Added to *Reusable TUI and interaction* in `INVARIANTS.md`:

> **Retained pictures are complete, local and disposable.** The framework may
> retain recordings of a component subtree's paint output only as complete
> pictures (cells with every interaction, selection, semantic, image and damage
> contribution), in local coordinates, keyed by component identity, paint
> revision, size and environment. Replaying a picture is indistinguishable from
> painting; any picture may be discarded at any time. Applications neither read
> nor maintain them, and partial or cell-derived caches remain forbidden.

### What F4 must change

Per *Invariant evolution* in `INVARIANTS.md`, the change updates the
architecture coherently, in the same change as the picture cache:

- `INVARIANTS.md`: add the invariant above.
- `docs/tui-framework.md`: replace the blanket rendered-row cache prohibition in
  Validation with the picture-cache rules and the remaining prohibitions;
  document the cache key, eviction and counters in the Performance contract.
- `packages/tui-components/README.md`: keep wrapped-row caches unsupported and
  point to pictures.
- Architecture checks: keep rejecting application row caches; admit only the
  framework picture cache type.
- Tests: replay-equals-paint parity on every component scene in
  `packages/tui-components/tests/component_frames.rs`, under translation,
  clipping and partial visibility; cache key invalidation; eviction under a
  memory bound.

## Foundation plan

Each phase leaves the tree releasable and proves parity with the frame
snapshots before it moves on.

| Phase | Goal | Exit criteria |
| --- | --- | --- |
| F0 | Frame snapshots and baselines. | Canonical snapshots of every paint channel; full-frame snapshots of every painting component; cell primitive baselines recorded. |
| F1 | Compact `Copy` cells. | `Cell` becomes a small `Copy` value (symbol storage interned or inline, packed style); every frame snapshot unchanged; cell write, copy, diff and encode at or below the F0 baselines. |
| F2 | One projection type. | A single projection value (integer translate, uniform scale, affine, projective) replaces the separate translation and transform paths in painting, events and metadata; integer translation stays the fast path; snapshots unchanged. |
| F3 | Pictures: record and replay. | Painting can record a subtree into a picture holding cells and all metadata in local coordinates; replay through any integer translation and clip equals a direct paint, snapshot for snapshot. |
| F4 | Picture cache. | Framework cache keyed by (component id, paint revision, size, environment), bounded and droppable, with counters; the invariant change above lands with it. |
| F5 | Cell resampler and transformed hit regions. | Pictures drawn through scaling and affine projections resample cells to the target grid (with the detail levels); hit regions, selection and semantics carry transformed geometry and route pointer input correctly at any zoom. |
| F6 | Plane. | The `plane` feature: items with stable `ItemId`s, connectors, zones, overview, pan and zoom input, detail levels chosen by zoom, all painted from pictures. |
| F7 | Presenter capabilities. | Presenters that can draw pictures natively do so: GPU textured quads in bterm's renderer, CSS transforms in the web presenter, an optional pixel fallback; terminals keep the cell resampler. Capability negotiation is explicit. |
| F8 | Projective planes and a 3D world. | Projective projections (perspective planes) and a world of planes placed in 3D, with input routed through the inverse projection. |

## F0 deliverables

- **Frame snapshots:** `bmux_tui::snapshot` (crate tests, and other crates'
  tests through the `testing` feature). `frame_snapshot` serializes a painted
  frame: text rows, a per-row list of every cell that is not one plain
  single-width character, a style palette with per-row style runs over physical
  cells, then the cursor, focus scope, images-declared flag, presence of a
  presentation clock, hit regions, semantics, selection scopes, selection
  content (eager fragments and text runs in registration order, plus the
  materialized fragment count), image contributions (payloads by size and
  digest), occlusions, the link table, damage, scroll hints, moves, and
  metadata-availability declarations. Write tracking is paint output too: after
  `track_writes` the snapshot adds the written and painted spans (and whether a
  move carried painted cells away), and after `track_paint_over` (a frame whose
  buffer starts as the last frame's cells) it adds the changed cells, including
  wide-grapheme spill, and each move with its clean-edges verdict;
  `tracking_snapshot` serializes those sections alone. `check_snapshot`
  compares with a committed file, or rewrites it when
  `BMUX_UPDATE_FRAME_SNAPSHOTS` is set.
- **Component snapshots:** `packages/tui-components/tests/component_frames.rs`
  paints a scene per painting component with write tracking on, then repaints
  it over its own committed cells with paint-over tracking and appends that
  repaint's cells (when they differ) and changed cells; `virtual_list_scrolled_over`
  paints a scrolled list over the unscrolled one, and `rows_moved_over` moves
  rows in place as a scrolling presenter does. `golden.rs` and
  `theme_surfaces.rs` record their frames with write tracking too; the
  snapshots live in
  `packages/tui-components/tests/frame_snapshots/`. Run
  `cargo test -p bmux_tui_components --features all` to check them, and add
  `BMUX_UPDATE_FRAME_SNAPSHOTS=1` to rewrite them after an intended change.
  Components that paint nothing (`compact`, `completion`, `form`,
  `resident-window`) have no scene. The virtual-list motion tests run through
  the runtime's program harness, which does not expose its frames, and are not
  snapshotted.
- **Baselines:** `packages/tui/src/cell_bench.rs`, run with
  `cargo test -p bmux_tui --release cell_bench -- --ignored --nocapture`.

### Cell primitive baselines

Apple M5 Pro, release build, commit `8f161f48c`, 420x90 buffers of styled,
highlighted-code-like content (a style change every six cells). Each figure is
the median of nine timed batches; the table gives the best of three runs and,
in parentheses, the slowest, since the machine was shared with other work.
Compare like with like: rerun the benchmark on the same machine before and
after a change.

| Operation | Cells | Best | (Slowest) |
| --- | ---: | ---: | ---: |
| Cell write: `Buffer::set_cell`, every cell | 37,800 | 173 µs | (219 µs) |
| Cell write: `PaintCx::replace_cells`, every row | 37,800 | 244 µs | (262 µs) |
| Cell clone: `Buffer::clone` | 37,800 | 100 µs | (110 µs) |
| Cell copy: `Buffer::clone_from` | 37,800 | 67 µs | (102 µs) |
| Cell copy: `copy_regions_from`, three regions | 29,400 | 64 µs | (76 µs) |
| Buffer diff: `Buffer == Buffer`, equal | 37,800 | 114 µs | (193 µs) |
| Buffer diff: `write_ansi_frame_diff`, 10% of rows changed | 37,800 | 162 µs | (318 µs) |
| Buffer diff: `write_ansi_frame_diff`, equal | 37,800 | 124 µs | (159 µs) |
| ANSI encode: `write_ansi_frame`, full frame (108,754 bytes) | 37,800 | 318 µs | (337 µs) |
| Region blit: `PaintCx::copy_cells`, 140x90 | 12,600 | 34 µs | (41 µs) |

The render-path baselines in `docs/perf-baselines/render/` are unchanged by F0.
