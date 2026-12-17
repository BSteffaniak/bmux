# Plane foundation plan and the picture-cache decision

The foundation for a zoomable, pannable view in the TUI framework (the Plane) and
the one invariant change it needs. This document records an approved
architectural decision and the phased plan that carries it out; it does not
change any invariant yet.

## Status

- **Decision:** approved by the maintainer (Braden Steffaniak), 2026-12-09.
- **Invariant text:** changed with F4, as listed under
  [What F4 must change](#what-f4-must-change): `INVARIANTS.md` carries the
  picture invariant, `docs/tui-framework.md` the picture-cache rules, and
  `scripts/check-tui-paint-caches.sh` the architecture check.
- **Plan progress:** F0 is complete (frame snapshots and baselines; see
  [F0 deliverables](#f0-deliverables)). F1 is complete (compact cells; see
  [F1: compact cells](#f1-compact-cells)). F2 is complete (one projection type for
  painting, events and metadata, with no output or measurable performance change; see
  [F2: one projection type](#f2-one-projection-type)). F3 is complete (pictures; see
  [F3: pictures](#f3-pictures)). F4 is complete (the picture cache, on by
  default; see [F4: picture cache](#f4-picture-cache)), F5 is complete (the cell
  resampler; see [F5: the cell resampler](#f5-the-cell-resampler)), and F6 is
  complete (the plane, painted from pictures; see
  [F6: the plane, painted from pictures](#f6-the-plane-painted-from-pictures)).
  F7's core (capabilities, the native draw channel, the pixel fallback and a
  reference presenter) has landed, and so have bterm's renderer (see
  [bterm progress](#bterm-progress)) and the web presenter (negotiated per
  viewer over the web host's wire, drawn with CSS `matrix3d`; see
  [The web presenter](#the-web-presenter)), so F7 is complete; the open items are
  listed under [F7: presenter capabilities](#f7-presenter-capabilities). F8 is
  complete (projective planes and a 3D world of surfaces, with input through the
  inverse projection; see
  [F8: projective planes and a 3D world](#f8-projective-planes-and-a-3d-world)).
- **Solid 3D:** scenes of solid meshes (the planned `city_racer` example) are drawn by a
  separate z-buffered rasterizer, feature `raster3d`, beside the F8 world, which stays the path
  for component surfaces; its design, results and the city racer's phases are in
  [Solid 3D in the terminal](raster3d-and-city-racer.md).

## Plane progress

The `plane` feature already holds the camera, spatial index, overview, zoom
control, connectors, items, labels, zones, the composed paint and the input
controller, each with bdag parity fixtures. Live items have landed too:

- **Live items** (`plane::live`): an item's `PlaneItems::content` embeds any
  component or paint closure, painted live inside the item and laid out once per
  paint; `PlanePaint::live` reports the layouts and `LiveInput` routes pointer,
  wheel and keyboard input through them (focus and capture are caller-owned).
  Cells that an item painted later covers (the selection, a widened hovered card
  or pill) are reported in `LiveItem::covered` and route nothing to the content.
- **Smart detail ladder**: `DetailThresholds::content_level` with
  `ContentThresholds` steps content from live to reflowed (repainted at the size
  it gets while readable), thumbnail, label and point, each level overridable per
  item. Items without content draw exactly as before; every parity fixture and
  frame snapshot is unchanged.
- **Thumbnails** are pictures of the component's paint at its natural size drawn
  through `ThumbnailRenderer` (default `ProjectedPictures`, i.e.
  `PaintCx::draw_picture_projected`). With F5's resampler they draw at any scale
  (`ProjectedPictures::supports` probes the framework; a projection it refuses
  falls back to the label). Since F6 they are recorded once per item, content
  revision, natural size and style through the picture cache, and their scaled
  drawing is replayed while the plane pans (see
  [F6](#f6-the-plane-painted-from-pictures)).
- **`plane-arrange`**: `ArrangedPlane` converts a `bmux_arrange` arrangement into
  items, connectors and zones with one call, its direction and layer gap flowing
  into the plane options.
- **Changing graphs**: `bmux_arrange::arrange_with` with `Hints` (or an
  `Arranger`) lays out a growing input close to the previous arrangement:
  layers, order within each layer and component positions stay, unchanged
  components are placed exactly as before, and pinned items stand where
  pinned. `ArrangedPlane::arrange_with` converts the result with stable item
  ids; `ItemTransitions` eases items to their new places and fades them in and
  out, `ActivityClock` gives animated status a caller-clocked phase, and
  `Lineage` and `PlaneAnchor` keep the selection's roles and screen point.
- **Clusters and authoring**: `ClusterItems` draws folded groups as summaries
  (count, rolled-up status ink, per-status bar), and the opt-in `PlaneEditor`
  moves items, connects them from ports and resizes them from corner and edge
  handles (minimum size, optional aspect ratio, live preview) in front of the
  controller, with its own `EditOutcome`s so `PlaneOutcome` is unchanged.
- **Lifted items**: `ItemLift` and `Plane::lifted` take one item out of its
  arrangement (its slot stays reserved and empty) and draw it at an eased
  rectangle above connectors, items and labels; its live content lays out at the
  drawn size, and hits (`PlanePaint::expanded`, `PlaneInputContext::lifted`)
  and live input follow the drawn rectangle mid-animation.
- **Example**: `examples/plane_showcase` (live tables, charts, code viewers and
  text), with frame snapshots of its key states in
  `tests/plane_showcase_frames.rs`.
- **Nested worlds and camera lock**: `PlaneState::rebase` re-expresses the
  world through a `WorldTransform` (scale plus translation) with the target,
  a zoom's fixed point and the lock, so a motion in flight continues along the
  mapped path (`PlaneController::rebase` and `ItemTransitions::rebase` follow).
  `FrameStack` nests caller-supplied frames to any depth: the camera lives in
  an anchor frame that re-roots with hysteresis, and a bounded window of
  frames flattens into one index. `PlaneState::lock` flies to the camera at
  which a rectangle fills the viewport exactly and keeps it there across
  resizes; `PlaneState::visible_from` lists what any camera (the target) will
  show. Example: `examples/plane_nested` (fourteen levels).
- **Rendering showcases** (`packages/tui-components/examples/README.md`):
  `resample_showcase` (a live component drawn through scale, rotation, skew and
  perspective, clicks inverse-mapped through `PictureMapping`), `cache_showcase`
  (a dashboard with `PictureCacheStats` live and the cache toggled),
  `picture_stamp` (one picture stamped at whole-cell offsets against painting
  it N times) and `plane_large` (2,400 generated items with pan, zoom, overview
  and box selection), each with frame snapshots in `tests/<name>_frames.rs`.
- **Large-plane paint**: the composed paint is at least as fast as bdag's hand-written canvas
  for a bdag-sized graph, and allocates a fraction of its bytes; see
  [Plane paint performance](#plane-paint-performance).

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

## F1: compact cells

A render-buffer cell is now a 16-byte `Copy` value (`bmux_tui::buffer::Cell`) with no heap
of its own, where it was 40 bytes with a symbol that could allocate. Every frame snapshot is
byte-identical before and after.

### Encoding

- **Text:** eight bytes. A grapheme of up to seven UTF-8 bytes (every ASCII character, CJK
  ideograph, accented letter and most emoji) is stored inline, zero padded; the eighth byte
  holds its length, the cell's width (two bits) and the wide-continuation flag. A longer
  grapheme (skin-tone and ZWJ emoji, flags, stacked combining marks) is an index into the
  buffer's symbol table, with the same width and flag bits.
- **Style:** eight bytes. A style with no underline colour and no link is packed: foreground
  and background (25 bits each: none, default, the sixteen ANSI colours, a palette index, or
  24-bit RGB) and the twelve modifier bits. Any other style (and, defensively, one with
  undefined modifier bits) is an index into the buffer's style table.
- **Canonical:** text is inline exactly when it fits, a style is packed exactly when it can be,
  and each table holds a value once. Two cells of one buffer are therefore equal exactly when
  their 16 bytes are, so comparing, copying and moving cells is comparing, copying and moving
  memory, and the encoder compares a cell's style word with the active one instead of a
  20-byte style.

### Decision: table ownership

The tables are **per buffer**, shared copy-on-write between clones (`Arc`), not a process-wide
interner.

- **Copies are memory copies.** Copying cells between buffers (`copy_span_from`,
  `copy_regions_from`, `copy_row_span_from`, `copy_cells_from`, `PaintCx::copy_cells`) copies
  the cells with `copy_from_slice`. Only when the source names table entries and the target has
  tables of its own are the copied cells naming entries re-interned in the target; a target
  with no entries adopts the source's tables (an `Arc` clone), and `clone`/`clone_from` share
  them, so the common cases, including F3's pictures copied into frames, never look at a cell.
  `shift_band` moves rows with `copy_within` (one move for full-width bands) and blanks with
  `fill`.
- **Determinism.** Indexes depend on the order values were interned in, so nothing may depend
  on them: cells of different buffers are compared by what they resolve to (`CellRef`,
  `Cells`, `Buffer == Buffer`, the diff encoder), frame snapshots print resolved symbols and
  styles, and compaction renumbers entries in cell order. No output changes with interning
  order (tested by painting the same content in different orders).
- **Bounded memory.** A process-wide interner would grow without bound under a program printing
  endless distinct graphemes or hyperlinks. Per-buffer tables live and die with their buffer,
  `reset` empties them (keeping their storage when unshared), and a buffer painted over in place
  for ever compacts its tables at the start of a write once they hold more than 256 entries and
  twice what was live at the last compaction, so they stay within about twice the entries its
  cells name (at most two per cell).
- **Lookups.** Each table is indexed by an open-addressed slot array (Fibonacci hashing,
  linear probing, kept at most half full; entries are only appended or all cleared), not a
  map, and the tables keep the style word last looked up as a hint checked against the entry
  it names. A run of cells in one rich style (an underline colour, a link) costs one
  comparison per cell after the first; a change of rich style costs one probe. Copies between
  buffers with tables of their own remember the last style imported, and comparisons across
  tables the last style pair found equal. The index only says where a value is, so no output
  depends on the hash.
- **Thread safety.** A buffer's tables are immutable while shared: one shared with an observer
  through `Arc<Buffer>` is never written, and a write to a clone copies the tables first. No
  locks, no global state. The one exception is the lookup hint, an atomic word that readers
  of shared tables may overwrite and that every reader checks before trusting.

### Public API changes

Cells can no longer be read without their buffer, so reading goes through a view that resolves
them, keeping the old field syntax:

- `Buffer::get` returns `Option<CellRef<'_>>` (was `Option<&Cell>`). `CellRef` has public
  fields `symbol: CellSymbol<'_>` and `style: Style`, and `width()`,
  `is_wide_continuation()`, `is_wide_leader()`. `CellSymbol` dereferences to `str` and has
  `as_str()`, `is()` and comparisons with `str`, `&str`, `String` and `Symbol`, so
  `cell.symbol.as_str()`, `&cell.symbol`, `cell.symbol == "x"` and `cell.style.fg` read as
  before. `CellRef` and `CellSymbol` are `Copy`, so `.clone()` on them is now
  `clippy::clone_on_copy`.
- `Buffer::cells` returns `Cells<'_>` (was `&[Cell]`): `len`, `is_empty`, `get`, `at`
  (panicking, for `cells()[i]`), `first`, `last`, `slice` (for `cells()[a..b]`), `iter`,
  `chunks_exact`, `IntoIterator`, and equality by content. Indexing with `[]` is gone.
- Removed: `Buffer::get_mut`, the public `Cell::symbol` and `Cell::style` fields, `Cell::new`,
  `Cell::set`, and serde on `Cell` (a `Buffer` serializes exactly as before, every cell as
  `{symbol, style, width, wide_continuation}`; decoding refuses widths above 3).
- Added for what `get_mut` did: `Buffer::restyle(area, f)` (restyle cells in place, keeping
  symbols), `Buffer::copy_cells_from(source, from, to)` (copy cells as they are, between buffers
  of any areas), `Buffer::set_cell_verbatim(point, symbol, style, width, continuation)` (install
  one cell exactly, for decoders that validate topology themselves), and
  `Buffer::symbol_bytes()`.

### Measurements

Render path (`scripts/perf-render.py` at 420×90, against the macOS baselines re-recorded on
master just before F1, commit `72c18d633`). Instructions per frame:

| Scenario | Phase | Before | After | Change |
| --- | --- | ---: | ---: | ---: |
| Full repaint | client render | 17,456,653 | 14,511,622 | −16.9% |
| Full repaint, observed | observe | 3,581,704 | 876,107 | −75.5% |
| Streaming text | client render | 1,158,883 | 758,269 | −34.6% |
| Streaming text, observed | observe | 1,340,967 | 662,686 | −50.6% |
| Streaming text, two panes | client render | 8,677,480 | 6,565,866 | −24.3% |
| Scrolling (SU) | client render | 1,078,556 | 721,683 | −33.1% |
| Scattered edits | client render | 464,763 | 321,265 | −30.9% |
| Four decorated panes, one streaming | client render | 2,313,304 | 1,827,950 | −21.0% |
| Kitty image beside streaming text | client render | 4,427,184 | 3,373,860 | −23.8% |
| Root plugin surfaces, idle | render | 765,876 | 365,766 | −52.2% |
| Root plugin surfaces, menu | render | 1,193,567 | 744,170 | −37.7% |

Units of work (the coverage count of function entries and branches taken, gated in CI), per
frame:

| Scenario | Before | After | Change |
| --- | ---: | ---: | ---: |
| Full repaint | 5,842,462 | 5,800,752 | −0.7% |
| Streaming text | 274,503 | 257,634 | −6.1% |
| Streaming text, two panes | 1,057,763 | 915,053 | −13.5% |
| Four decorated panes, one streaming | 283,877 | 250,637 | −11.7% |
| Scattered edits | 137,806 | 125,876 | −8.7% |
| Kitty image moving | 540,731 | 468,889 | −13.3% |
| Root plugin surfaces, idle | 63,807 | 32,378 | −49.3% |

Every pipeline and surface scenario's units of work are at or below the pre-F1 baseline; the
pane reader does not use these cells and is unchanged. The encoder writes a run of one-byte
cells sharing a style with one call (`ascii_run`) and decodes palette colours by index, so it
runs fewer counted branches than the old cells did. Allocation counts and bytes written to the
terminal are unchanged everywhere; allocated bytes grow by 8 a frame where a frame's buffer is
shared through an `Arc` (the tables handle). The smallest client renders (an idle or animated
decoration, an unclosed synchronized update, under 100,000 instructions a frame, or 600,000 for
an animated title) move by −0.7% to +0.8%, within run-to-run variation on this machine. The
Linux baselines (`*-linux.json`) cannot be recorded on macOS (allocation counts differ between
the two, and they were already stale on master: the pane reader, which F1 does not touch, is
about 2% over them), so they are re-recorded from the CI `render-metrics` artifact.
`pipeline`, `work-pipeline`, `work-ingest` and `components` have been; `surface-linux`,
`work-surface-linux` and `work-components-linux` are still owed until the first master run
with the `wasm32` target produces them.

Cell primitives (`cell_bench`, Apple M5 Pro shared with other builds, master and F1 run
alternately three times each; best and median of the runs). The rich rows paint the same
content with styles that cannot be packed (an underline colour on every word, a link on every
third: about 2,800 distinct styles, a new one every six cells) and a grapheme too long to
store inline every 16th cell, which is the worst case for the tables:

| Operation | Cells | Master best (median) | F1 best (median) | Change (best) |
| --- | ---: | ---: | ---: | ---: |
| Cell write: `Buffer::set_cell`, every cell | 37,800 | 195 µs (203) | 174 µs (179) | −11% |
| Cell write: `PaintCx::replace_cells`, every row | 37,800 | 262 µs (280) | 251 µs (254) | −4% |
| Cell clone: `Buffer::clone` | 37,800 | 108 µs (122) | 7.7 µs (8.1) | −93% |
| Cell copy: `Buffer::clone_from` | 37,800 | 83 µs (91) | 7.5 µs (8.0) | −91% |
| Cell copy: `copy_regions_from`, three regions | 29,400 | 68 µs (70) | 11 µs (12) | −84% |
| Buffer diff: `Buffer == Buffer`, equal | 37,800 | 108 µs (112) | 19 µs (20) | −82% |
| Buffer diff: `Buffer == Buffer`, equal, painted separately | 37,800 | 119 µs (119) | 19 µs (20) | −84% |
| Buffer diff: `write_ansi_frame_diff`, 10% of rows changed | 37,800 | 156 µs (166) | 58 µs (59) | −63% |
| Buffer diff: `write_ansi_frame_diff`, equal | 37,800 | 120 µs (123) | 22 µs (22) | −82% |
| ANSI encode: `write_ansi_frame`, full frame | 37,800 | 307 µs (327) | 252 µs (253) | −18% |
| Region blit: `PaintCx::copy_cells`, 140x90 | 12,600 | 32 µs (33) | 5.0 µs (5.2) | −84% |
| Rich: `Buffer::set_cell`, every cell | 37,800 | 226 µs (230) | 369 µs (373) | +63% |
| Rich: `PaintCx::replace_cells`, every row | 37,800 | 262 µs (274) | 420 µs (420) | +61% |
| Rich: `Buffer::clone` | 37,800 | 105 µs (108) | 8.2 µs (8.8) | −92% |
| Rich: `copy_regions_from` into a buffer with its own tables | 29,400 | 61 µs (64) | 130 µs (131) | +115% |
| Rich: `Buffer == Buffer`, equal, painted separately | 37,800 | 131 µs (142) | 104 µs (107) | −21% |
| Rich: `write_ansi_frame_diff`, 10% of rows changed | 37,800 | 209 µs (218) | 78 µs (81) | −63% |
| Rich: `write_ansi_frame`, full frame | 37,800 | 534 µs (566) | 433 µs (437) | −19% |
| Rich: `PaintCx::copy_cells` into a buffer with its own tables | 12,600 | 32 µs (35) | 56 µs (57) | +75% |

Writing a cell in a style that cannot be packed costs one comparison with the tables' hint
while the style repeats and one probe of the style index when it changes; the old cell copied
a 20-byte style either way. Copying such cells into a buffer that has tables of its own
re-interns each style change in the target. Both cost most in this content, where the style
changes every six cells and is new each time; before the slot index and the hint, the rich
writes took about 2.7 times master's time. Copies into a buffer without tables of its own
(F3's pictures into a frame cleared for them), clones, comparisons and the encoder are faster
for rich content as for plain. The row writers pack a packable style per cell (a few shifts),
`put_ascii_run`, `put_blank_run` and fills once per run.

## F2: one projection type

Before F2 every layer moved geometry its own way. `Projection` (a matrix and its class) described
how a picture is drawn, but the resampler's `PictureMapping` held it beside the drawing context's
integer origin and added that origin by hand at every step (samples, anchors, covered cells, the
visible rectangle). `PaintCx` and `EventCx` carried integer translations, and pointer input into a
resampled picture had to leave `EventCx` for `PictureMapping::forward_mouse`. Prepared grid
fragments and `ProjectedBounds` used `GridTransform` (an origin and a scale in thousandths). The
plane camera mapped world to screen with its own formulas, and `PlaneState::projection()` only
approximated them ("may round differently in the last bit"), so a picture drawn through the camera
could land one cell away from the geometry the camera painted.

F2 makes `bmux_tui::projection::Projection` the one value all of them use, keeps integer
translation as the fast path, and changes no output: every frame snapshot, picture replay check,
parity fixture and resampler test is unchanged.

### F2 encoding

A projection maps a local point `p` to `M·(p − pre) + post`:

- `M` is the normalised 3x3 matrix it always held (affine maps with `i = 1`, homographies with
  `|i| = 1`), with its *kernel* class, which picks the formula that evaluates it (an addition, one
  fused multiply-add per axis, two, or a division by `w`).
- `pre` and `post` are exact translations kept outside the matrix, as `f64` pairs. `pre` is a pivot
  subtracted before `M` (a camera's world point); `post` an offset added after it (a context's
  origin, a placement in whole cells).
- The *class* is the class of the combined matrix `T(post)·M·T(−pre)`: the simplest of integer
  translate, uniform scale, affine and projective that represents the map. Consumers branch on it.

Why the parts: composing a matrix with a translation is a matrix product, which rounds (each entry
is a chain of fused multiply-adds). A picture drawn at a context's origin or through a camera would
then be sampled a last bit away from the arithmetic that placed the rest of the frame, and a cell
edge can fall either side of it. Kept apart, one value reproduces each layer's existing arithmetic
bit for bit: `PictureMapping`'s `M⁻¹(t − origin)` and `M(p) + origin`, and the camera's
`(w − camera)·zoom + centre` and `(s − centre)/zoom + camera`.

- **Evaluation.** `apply(p)` evaluates the kernel at `p − pre` and adds `post` as `− (0 − post)`,
  which leaves a result of `−0` as `−0` when `post` is zero, so a projection without parts
  evaluates exactly as before F2. `apply_inverse(t)` evaluates the kernel's inverse at `t − post`
  and adds `pre` the same way. `project` and `unproject` (the checked forms, which refuse points
  behind a projective horizon) test `w` at `p − pre`.
- **Matrix and equality.** `matrix()` returns the combined, normalised matrix (it is no longer
  `const`); without parts it is `M`, as before. Equality compares the map, not the encoding: two
  projections are equal when their classes and combined matrices are, so `offset(3, 4)` equals
  `translate(3.0, 4.0)` and a pivoted camera equals the plain matrix of the same map (where the
  combined matrices round alike), and `PictureMapping`s built either way compare equal. The
  matrix constructors (`from_matrix`, `from_affine`, `translate`, `scale`, `scale_xy`,
  `scale_about`, `rotate`, `skew`, `quad_to_quad`) build projections without parts, so they
  validate, classify, compare and evaluate exactly as before.
- **Composition.** `offset_by(dx, dy)` (the projection followed by a whole-cell translation: `post`
  grows) and `child(dx, dy)` (a whole-cell translation followed by the projection, for a child
  placed at `(dx, dy)`: `pre` shrinks) are exact and infallible and never change the class.
  `then` multiplies the combined matrices, as before; the result has no parts. `inverse` inverts
  the kernel as before and swaps the parts (`pre` becomes `post`), so pivots and offsets stay
  exact through it. (`apply_inverse`, not `inverse().apply`, is the exact inverse formula, as
  before F2.)
- **Size.** Thirteen `f64` and two class bytes: 112 bytes, `Copy`. Nothing stores one per cell.

### F2 fast path

Integer translation stays integers wherever it is hot:

- `PaintCx` keeps its origin as `i32`/`i64` fields: that origin *is* the integer-translate class,
  unboxed. Every cell write, clip and metadata registration is unchanged, with no float.
  `PaintCx::projection()` reports the origin as a projection (`Projection::offset`).
- `EventCx` keeps its translation as integers and never holds another class: below a
  `with_projection` that is not an integer translation it localizes the event instead (see
  below), so it is the same size as before F2 and every lookup is the integer arithmetic it was.
- Drawing a picture through a projection asks `Projection::translation()`, which answers the whole
  cells of an integer translation (`None` for any other class); those draws take F3's exact replay,
  as before.
- The plane camera's `to_screen` and `to_world` stay inline: they are the camera projection's
  uniform-scale formula with no projection built per point, and a property test checks them bit
  for bit against `PlaneState::projection()`.

### F2 API changes

- `bmux_tui::projection::Projection`: added `offset` (`const`), `offset_by`, `child`,
  `scale_from(scale, from, to)` (the uniform scale about a pivot `from` placed at `to`, a camera's
  map) and `translation`; `matrix()` is no longer `const` and returns the combined matrix.
- `PaintCx`: added `projection()` and `paint_projected(projection, bounds, paint)`, painting a
  subtree through any projection: an integer translation paints it directly as a child (nothing
  recorded), any other projection records it into a picture and resamples it. It returns the
  `PictureMapping` either way, for routing input.
- `PictureMapping` holds one projection from picture to terminal (`terminal_projection()`); every
  sample, anchor, covered cell and visible rectangle is computed through it, and no origin
  arithmetic remains. `projection()` returns the projection to the drawing context by value (it
  returned a reference), and `origin()` is kept.
- `EventCx`: added `with_projection(projection, clip, event, f)` and `projection()`. An integer
  translation routes as `with_transform`, with the event unchanged. Any other class localizes: the
  pointer moves to the local cell its cell centre samples (what `PictureMapping::to_local` and
  `forward_mouse` return for the draw), and `f(cx, event)` routes the localized event in the
  child's local cells, with no translation and a clip that is unbounded for a pointer inside the
  routing clip and empty otherwise (a captured pointer keeps its local position). Every lookup
  below it (`visible_rect`, `find_visible_rect`, `local_point`, `with_child`) is then an exact
  rectangle test in local cells, under rotation, skew and perspective as on an axis-aligned grid;
  a rectangle test there finds the region the picture's own hit test finds for every visible
  cell, for every projection class (tested). Nested projections localize in turn, as nested
  resampled paints sample in turn. A pointer with no local cell (behind a horizon, outside `u16`,
  or a whole-cell translation beyond `i32`) moves to `(u16::MAX, u16::MAX)` with nothing visible.
  Above a projection, nothing changed.
- `ProjectedBounds::from_projection(area, projection)`; `ProjectedBounds::new(area, transform)` is
  `from_projection(area, &transform.projection())`. `GridTransform` stays as the restricted form
  prepared grid fragments carry (a checked scale in thousandths, `Eq`), defined as a projection.
- `bmux_tui_components::plane`: `PlaneState::projection()` is exact (built with `scale_from`), and
  `Projection` implements `WorldToScreen`, so connectors, items, zones and labels can be drawn
  through any projection.

### F2 migration

Every changed signature was searched for across the workspace. `PictureMapping::projection()`
callers (the resample showcase and its frame test) read `.class()`, which works on the value. No
caller used `Projection::matrix()` in a `const` context. `PaintCx`, `EventCx::with_transform`,
`EventCx::with_child` and `GridTransform` keep their signatures, so the CLI, attach pipeline and
plugins compile unchanged.

The resample showcase routes its clicks through `EventCx::with_projection` with the mapping's
`terminal_projection()`, in place of `PictureMapping::forward_mouse`, and a click through its
rotation reaches the same table row as the same click unrotated
(`a_click_through_the_rotation_reaches_the_same_row`). A first version of `with_projection`
projected rectangles into terminal space instead of localizing the event; under rotation the
covering rectangles of neighbouring rows overlapped and that test caught the wrong row, which is
why events are localized.

### F2 measurements

Nothing that paints with integer translations evaluates a projection, so F2 is measured to show
it stayed where it was. Master (`68dce5bc8`) and F2 ran alternately on an Apple M5 Pro shared
with other builds (load average 14 to 50 during the runs).

**Render path** (`scripts/perf-render.py`'s pipeline and components benchmarks, the best of two
alternating runs each): allocations, allocated bytes and bytes written are identical in every
scenario. Instructions per frame:

| Scenario | Master | F2 | Change |
| --- | ---: | ---: | ---: |
| Pipeline: full repaint, render | 14,638,654 | 14,640,277 | +0.01% |
| Pipeline: streaming text, render | 760,818 | 761,753 | +0.12% |
| Pipeline: streaming text, two panes, render | 6,570,601 | 6,569,939 | −0.01% |
| Pipeline: scattered edits, render | 320,668 | 320,713 | +0.01% |
| Pipeline: Kitty image moving, render | 4,438,249 | 4,437,933 | −0.01% |
| Pipeline: animated decoration, render | 580,266 | 583,046 | +0.48% |
| Pipeline: unclosed synchronized update, render | 63,181 | 63,752 | +0.90% |
| `components/static-ticker` | 8,534,103 | 8,529,103 | −0.06% |
| `components/all-change` | 11,474,300 | 11,465,861 | −0.07% |
| `components/period-2` | 10,558,751 | 10,548,262 | −0.10% |
| `components/plane-pan` | 5,671,245 | 5,672,310 | +0.02% |
| `components/plane-pan/no-cache` | 7,582,850 | 7,584,960 | +0.03% |

Every other pipeline scenario moves by less than 0.3%. The pipeline does not call the projection
code at all; its smallest renders (under 100,000 instructions) move by about a percent between
builds, as at F1, from code layout.

**Cell primitives** (`cell_bench`, four alternating runs each, best of four, µs):

| Operation (420x90) | Master | F2 |
| --- | ---: | ---: |
| `PaintCx::replace_cells`, every row | 223 | 214 |
| Direct paint into a reset frame | 225 | 214 |
| Record a picture | 361 | 342 |
| Replay through cells into a reset frame | 23.8 | 21.0 |
| Replay through operations into a reset frame | 246 | 241 |
| 300 cards of 20x6: replay | 62.7 | 64.7 |
| Picture cache: 300 cards pan, cached | 103 | 100 |
| Resample: downscale 0.5, Braille | 4,721 | 4,319 |
| Resample: rotate 0.2 rad | 1,867 | 1,816 |
| Resample: upscale 2x | 1,108 | 1,091 |
| Resample: half-cell offset | 1,382 | 1,238 |

Medians move both ways by up to about 10% between runs of the same build on this machine; no
operation is slower in its best run beyond that, including the resampler, which now evaluates one
projection per sample where it added the origin by hand (the same operations, in the same
order).

**Plane** (`plane_bench`, two alternating runs each): frame digests, allocations and bytes are
identical at every zoom; the lower of the two runs' median frame times (ms):

| Zoom | Master slice | F2 slice | Master source | F2 source |
| --- | ---: | ---: | ---: | ---: |
| 0.01 | 1.14 | 1.16 | 1.14 | 1.17 |
| 0.1 | 2.85 | 2.53 | 2.49 | 2.63 |
| 0.3 | 2.95 | 2.83 | 2.82 | 2.60 |
| 1.0 | 1.27 | 1.49 | 1.33 | 1.24 |

**Parity.** No committed snapshot changed: the frame snapshot suites, every
`check_picture_replay` scene, the plane parity fixtures and the resampler's golden frames pass
unchanged. New tests check that whole-cell offsets evaluate exactly as the origin arithmetic they
replace, that a pivot evaluates as the camera's formulas, that composed parts agree with their
combined matrix, that the plane camera's projection equals `to_screen` and `to_world` bit for
bit, that `ProjectedBounds::new` is bit for bit the earlier formula, that `paint_projected`
equals drawing a recording of the paint through the same projection, that equal maps built
different ways compare equal, and that event contexts below every class of projection (entered at
the origin, below a placed child, nested, and beyond the integer fast path) route every visible
cell to the local cell it shows, where a rectangle test finds the region the picture's hit test
finds. `EventCx` is the same integer-only structure as before F2 (localizing replaced a held
projection), so event routing above a projection runs the code it ran on master.

## F3: pictures

A paint can be recorded into a `bmux_tui::picture::Picture` and drawn again at any integer
offset and clip with exactly the result painting there would have: every frame snapshot of a
replay, write tracking included, equals the paint's. Nothing existing changed behaviour; no
committed snapshot changed.

### Design

A picture is an immutable `Arc` holding, in the painter's local coordinates:

- **Cells:** the scratch frame's final buffer over the picture's bounds, compact cells with their
  own tables (F1), and per cell its *coverage*: transparent (never written: the cell under it
  shows), opaque (replaced outright), drawn over (the picture's symbol in the style under it
  patched by the picture's style), restyled (the symbol under it, patched), or dependent (a blend
  of the colours under it). Coverage is kept as runs per row. Because `Style::patch` is
  associative, a cell drawn over several times is one patch, and its style in the scratch buffer
  (which started blank) *is* that patch, so set-cell's "draws over" semantics survive replay over
  any background: unset fields keep what is under the cell at replay time.
- **Write tracking:** the columns each write reported (the union per row, as runs). Replay reports
  them again clipped, so the frame widens them for wide-grapheme repair exactly as it widened the
  paint's.
- **Operations:** every `PaintCx` call the paint made (set and replace cells, rows, ASCII runs,
  blanks, fills, lines, restyles, blends, symbols, moves, copies, selection highlights, cursor,
  focus scope, hits, focus geometry, semantics, selection scopes, fragments and text runs, images,
  occlusions, damage, scroll hints, availability, image declarations, links, and nested pictures),
  with its arguments as given and the context it ran in (origin, clip and inherited style relative
  to the picture; consecutive operations share one). Text lives in one string per picture.
- **Channels:** what the scratch frame staged (cursor, hits, focus scope, semantics, selection,
  images, occlusions, images-declared, links, damage, scroll hints, moves, availability), clipped
  to the bounds, for consumers that read a paint rather than replay it.
- **Identity:** an optional `PictureIdentity` (component `LayoutId` and paint revision; filled in by
  `record_component`), the bounds, the byte size charged against its budget, and `Picture::same`
  for recording identity. These are the parts of the F4 key that the picture can carry.

Recording runs the paint against a scratch frame of the bounds with a recorder attached. Each
recording `PaintCx` method runs itself unrecorded, then records its operation and folds the cells
it reported writing into the coverage as its kind says (replace, draw over, restyle, blend; text
covers only the columns of its graphemes, since `write_line` leaves the rest of its area
untouched). When nothing records, each method pays one test of the frame's recorder field (a
macro, not a call, so it adds no counted unit of work to the render gate), and a write notes the
recorder only when the frame does not paint over committed cells (a scratch frame never does),
so a frame painted over the last one pays nothing more per write. With both, the render gate
(`scripts/perf-render.py check --work`) passes against the baselines master re-recorded at
`f1e6b5ac6`: units of work within 0.002% (full repaint 5,800,752 to 5,800,780), where the first
version of this change grew them 0.25–0.6% (a call per paint method and a test per write).
Nested pictures are
recorded as one operation, and their coverage folded in.

A *cells-only* recording (crate-internal, `PictureRecording::cells_only`) drops the operations
that only write cells as they are recorded, with their text, and keeps the cells, coverage,
write runs and metadata operations. It is drawn only with `PaintCx::draw_picture_cells`, which
draws through the cells path when that is exact and otherwise draws nothing and returns `None`,
for a caller that then paints the subtree itself; it also declines inside a recording frame,
which would record the picture as itself and might need its operations to replay it. Such a
picture is never handed out.

### Replay

`PaintCx::draw_picture(picture, x, y)` is `with_child(x, y, bounds)` painting the recording. When
the clip leaves nothing visible, nothing happens (as a clipped-away child paints nothing). Two
paths, both exact:

- **Cells** (memory-copy class). Opaque runs are pasted with `Buffer::paste_run`: a wide grapheme
  of the frame cut by a run's first or last cell is cleared first, as a narrow write there clears
  it, then the run is a `copy_from_slice`, and a frame with no tables of its own adopts the
  picture's (an `Arc` clone), so plain and rich cells copy alike. Drawn-over cells go through
  `Buffer::overlay_cell` with the recorded patch, restyled cells through a patch of the cell
  under them. The write runs are reported, clipped. Then the metadata operations are reissued in
  order through the context (an occlusion reissues only its metadata half: its cells are in the
  copy). Taken when the picture wrote no wide grapheme (clipping and repairing one depend on the
  clip and the frame, and on the history of the cells, not just their final state), blended no
  cell it had not painted, moved or copied frame cells or painted terminal-space highlights, and
  drew no nested picture (`Picture::cell_replay_blocker` says which); and when the frame does not
  paint over its committed cells (which reports, per write, only the cells it changes), no cell it
  draws over holds a wide grapheme, and its links register with the keys they had.
- **Operations.** Every operation is issued again, in order, through a context whose origin, clip
  and inherited style are the recorded ones translated by the offset (operations whose context is
  clipped away are skipped, as a clipped-away child never ran them). This is the paint without its
  layout, shaping or component code, so it reproduces every interaction with the frame by
  construction: drawing over, wide-grapheme clipping and repair (and the spill they report),
  occlusion of earlier metadata, focus-scope inheritance (later focusable hits take the frame's
  scope; selecting a scope disables the frame's earlier selection scopes), changed-cell reporting
  over committed cells, and moves. A link key the frame's table refuses (it names another link) is
  remapped to none in the operations' styles, as the paint would have received none.

`draw_picture_projected` takes any `Projection`: integer translations draw as above; F3 returned
`PictureReplayError::UnsupportedProjection(class)` for every other class, and F5 resamples them
(see [F5: the cell resampler](#f5-the-cell-resampler)).

| Channel | Replayed as |
| --- | --- |
| Cells | copied and layered (cells path) or repainted (operations path) |
| Written and painted spans | the recorded write runs, clipped, reported again (the frame widens them) |
| Paint-over changes and spill | repainted (operations path only) |
| Cursor (including `hide_cursor`) | reissued: translated and clipped as painted |
| Focus scope | reissued in order: it scopes later hits and disables earlier selection scopes, the frame's included |
| Hits, focus geometry, semantics | reissued: translated and clipped |
| Selection scopes, fragments, text runs | reissued: partly clipped fragments and units drop as painted; runs stay runs |
| Images, occlusions, image declarations | reissued in order: occlusions count the frame's images; `Contain` allocations follow the offset |
| Links | registered again; same keys, or remapped to none when refused |
| Damage, scroll hints, availability | reissued: translated and clipped |
| Moves | repainted (operations path only) |

**Limits of recording.** A paint that reads frame state it did not produce (`PaintCx::cursor`,
`selection`, `focus_scope`) reads the scratch frame's, and one that decides output from its clip
(`PaintCx::area`) decides it at the picture's bounds. The differential suite found one such paint:
`Overlay` parked a hidden cursor at the corner of its visible area, read from its clip. It now
calls `PaintCx::hide_cursor`, which does exactly that as one recorded operation, so a replay parks
it at the corner of the area it is drawn in. A picture also keeps the inherited style it was
recorded under: it is part of its environment (F4's key).

**Budgets.** `PictureBudget` bounds the cells of the bounds, the operations recorded and the bytes
held (cells, tables, coverage, operations and their text, lines, image payloads and copied
buffers, estimated); a recording over budget returns `PictureError` and keeps nothing. Defaults:
a million cells, a million operations, 64 MiB.

### Differential harness

`bmux_tui::snapshot::check_picture_replay(name, size, paint)` records `paint` once, then draws it
through both paths at four placements (inside the frame; cut by its top left; cut by its bottom
right; cut by an enclosing clip through its middle), over three backgrounds (blank; styled cells
with a link, hits, selection scope and fragment, semantics, an image, availability, a cursor and a
focus scope; the same with wide graphemes across it), with written-span tracking and again painted
over committed cells (paint-over tracking, as an attaching presenter paints): 48 draws, each
compared with `with_child` painting `paint` there, snapshot for snapshot.

Every scene of the frame snapshot suite runs through it: the 49 tests of `component_frames.rs`
(through their `scene` helper, plus `virtual_list_scrolled_over` and `rows_moved_over`), the six
frames of `golden.rs` and the three of `theme_surfaces.rs` (59 scenes), and in `bmux_tui` the
snapshot module's every-channel scene and scenes for each kind of operation (drawn-over and
restyled cells, blends, moves, highlights, occlusions over their own and the frame's metadata,
nested clips and negative origins, nested pictures, links, offset bounds, `Contain` images). 46 of
the 59 suite scenes replay through cells wherever the conditions allow; the other 13 write wide
graphemes on purpose and replay through operations. Mutating the replay (dropping the write
reports, or treating text as opaque) fails the suite.

### Existing partial implementations

- **`embedded_surface::RetainedSurface`** records its paint into a cells-only picture of the
  raster, lazily at the first viewport paint that can use it (shared by clones), and later
  paints copy its cells. The recording refills the surface's extent with the blank the viewport
  was just filled with (no cell changes, no reported span grows), which makes every cell
  opaque, so a surface without wide graphemes replays as a copy of its cells instead of a
  `set_cell` per cell. The picture is charged to `SurfaceLimits::max_bytes` with the surface's
  own bytes: recording runs with what admission left as its byte budget, and a surface whose
  picture does not fit keeps none. A 100x100 surface's picture is charged 191,600 bytes, about
  19 per cell (16 of them the cells; the per-cell coverage and write marks charged are scratch
  while recording, kept as runs), where a full recording held about 84 per cell (one operation
  per cell); a 9x4 surface with one image keeps one operation. The surface paints itself,
  through the same function as before, when it has no picture, under an inherited style other
  than the empty one it was recorded with, where the cells path is not exact (wide graphemes, a
  frame painting over its committed cells, as an attaching presenter does) and inside a
  recording frame. A unit test
  compares it with the previous implementation, kept verbatim, over placements, clips, inherited
  styles, wide content, images and both tracking modes, and with a picture over the limit.
- **Plugin `ComponentViewport`**: not adopted. It paints once into a scratch frame and reads the
  result once; recording a picture there cost about 1.8x the paint for nothing kept, and a
  recording budget would have made an oversized paint come back blank where painting has no
  limit. When F4 caches pictures keyed by component identity and paint revision, a viewport
  can draw a cached one.
- **Attach compositor** (`bmux_attach_pipeline::RetainedSurfacePayload`,
  `grid_fragment::PreparedGridFragment`): not adopted. Their payloads are transport, not paint
  recordings: plugin render operations and content ids that cross a process boundary (a picture
  holds in-process values, shared image payloads and link registrations, and is not serialized),
  and pane grids written by a terminal emulator that, by their own contract, no repaint may
  reconstruct. Where the host lowers a plugin's render operations into cells each frame, a
  picture of that lowering keyed by surface and revision is the natural F4 cache entry.

### API changes

- Added: `bmux_tui::picture` (`Picture`, `PictureRecording`, `PictureBudget`, `PictureError`,
  `PictureIdentity`, `PictureReplay`, `ReplayPath`, `PictureReplayError`, `CellReplayBlocker`);
  `PaintCx::{picture_recording, record_picture, record_component, draw_picture,
  draw_picture_with, draw_picture_projected, hide_cursor}`; `snapshot::check_picture_replay`
  (testing). Crate-internal: `PictureRecording::cells_only`, `PaintCx::draw_picture_cells`.
- Changed: `PaintCx::declare_images` is no longer `const` (it records).

### F3 measurements

`cell_bench` (`cargo test -p bmux_tui --release cell_bench -- --ignored --nocapture`), Apple M5
Pro shared with parallel builds (absolute times are about twice the F1 table's; compare within a
run). Median of nine batches, one run:

| Operation (420x90 unless noted) | Plain | Rich |
| --- | ---: | ---: |
| Direct paint: `replace_cells` rows into a reset frame | 544 µs | 1,484 µs |
| Record into a picture | 979 µs | 1,658 µs |
| Replay through cells into a reset frame (tables adopted) | 39.5 µs | 42.8 µs |
| Replay through cells over a painted frame (own tables) | 22.9 µs | 425 µs |
| Replay through operations into a reset frame | 599 µs | 1,459 µs |
| 300 cards of 20x6: direct paint | 1,059 µs | |
| 300 cards of 20x6: replay | 239 µs | |

Replay through cells is about 14x (plain) and 35x (rich) faster than painting; recording costs
about 1.8x a paint. Rich cells copied into a frame with tables of its own are re-interned (F1).

Retained surfaces (`cell_bench`, a later run on the same loaded machine, 420x90 viewport paint
into a reset frame with written-span tracking):

| Surface viewport paint | Plain | Rich |
| --- | ---: | ---: |
| Painted (limits leave no room for a picture) | 882 µs | 1,424 µs |
| From its cells-only picture | 32.4 µs | 33.2 µs |
| First paint, recording the picture | 1,646 µs | 2,392 µs |

The first paint costs about 1.7–1.9x a painted one and every later paint about 1/27 (plain) to
1/43 (rich) of one, so a surface painted twice is ahead. Plugin component viewports no longer
record (see above), so their paint cost is unchanged from before F3.

## F4: picture cache

The framework keeps pictures of component paints across frames and draws them instead of
painting while nothing the paint depends on changed. It is on by default for every frame a
`PresentationState` (so a `Terminal`, so the runtime's terminal presenter) prepares; no committed
frame snapshot changed.

### Recording through the frame

`PaintCx::paint_through` (crate-internal) paints a subtree into the real frame with a cells-only
recorder attached, then copies the cells it covered out of the frame (one memory copy per row,
sharing the frame's tables) and keeps only its metadata operations: operations that only write
cells are not even built. The recorder works in frame coordinates with the picture's local origin
as an offset, so the operations it keeps carry contexts relative to the picture, as a scratch
recording's do. The frame ends up exactly as a plain paint leaves it, write tracking included.

A picture recorded this way is kept only when its cells path is exact anywhere:

- no replay blocker (wide graphemes, blends of unpainted cells, moves and copies, terminal-space
  highlights);
- every cell it drew over or restyled was blank before it painted, so the frame's cell there is
  the patch a scratch frame would hold (a copy of the cells before the paint is taken for that
  check); a component writing text over a parent's fill keeps no picture of its own (until
  [Pictures over a parent's cells](#pictures-over-a-parents-cells)), and is
  cached as part of its parent;
- its paint read no metadata other paints staged (`cursor`, `logical_cursor`, `selection`,
  `focus_scope`) and no presentation clock (`clock`, `layout_cx`), whether or not the frame has
  one: a paint that saw no clock must not be drawn once a clock appears. These accessors
  now note the read on the frame (and are no longer `const`); a paint that read its clip (`area`,
  `clip`, `project_raster_rect`) is kept but reused only where it is wholly visible, as recorded.

Inside such a recording a child may be drawn from its own picture: its cells and coverage become
the recording's, and its metadata operations, link registrations and occlusions are recorded as
the parent's own as they replay, so the parent holds no nested picture and stays replayable
through its cells.

`snapshot::check_picture_replay` now also records every scene through a real frame (over each
background, with each kind of tracking): the frame must equal the plain paint, the picture must
equal the scratch cells-only recording (`Picture::same_paint`), and every draw of it through the
cells path, at every placement, background and tracking mode, must snapshot exactly as the paint
(`check_picture_replay_counts` reports the draws). All 49 suite scenes that replay through cells
keep a picture recorded this way; the 13 that write wide graphemes keep none, as their scratch
recordings replay through operations.

### Cache

`bmux_tui::picture::cache::PictureCache`, lent to a frame with `Frame::lend_picture_cache` and
taken back after its paint (one lending is one frame of the cache). `PaintCx::paint_retained`
(and `paint_retained_at`, for a child placed other than by one of its parent's `ChildLayout`s)
consults it. Composition containers paint every child through it (`Surface`'s child and
`Overlay`'s foreground included, since the direct child paint cleanup below), and so do the
`bmux_tui_components` containers that place children (`Dialog`, `FormField`, `ModalFrame` panel,
child and title, `PanelGroup`, `PickerFrame` chrome and content, `Pane` surface and title,
`ScrollView` content, `VirtualList` items (one-row leaves too since
[Cheaper hits](#cheaper-hits)), a `Plane`'s live item
bodies). `PaintCx::paint_component` paints through it when the component's layout is exactly the
requested area; a layout of another size (one that ignored its tight constraints) is painted
directly clipped to the area, as before F4. Components that paint their own pieces
directly (surfaces, rows, glyphs) are cached as part of whatever paints them through the cache.

- **Key.** An entry is found by `LayoutId` and matches only when the component's
  `ComponentRevision` (layout and paint), a fingerprint of the resolved `LayoutNode` (identity,
  size, metadata, child placements, recursively; a fixed-key multiply-rotate hash computed only
  once the rest of the key repeats), the size and the inherited style all equal the recording's.
  The revision must be *declared*: `ComponentRevision` gained a private `declared` flag, set by
  `new`, unset in `Default` (what `Component::revision` returns unless overridden), and kept by
  `combine` only when both sides are, so components that never reported revisions, and containers
  holding one, are always painted. `ComponentRevision::paint` is now used.
- **Warm-up and confirmation.** A key is recorded on its second consecutive frame, and the
  recording must be reproduced exactly by one more recording before it is drawn (from the fourth
  frame). A difference for an unchanged key proves the revisions incomplete: the identity is never
  cached again while its entry lives (`revision_mismatches`). With `verify` (the default in debug
  builds) every reuse is such a confirmation and nothing is drawn from the cache, so debug runs
  and tests report dishonest revisions instead of showing stale frames. Content that changes every
  frame never records and never fingerprints its layout. Content that changes every few frames
  would be recorded on most repeat frames and seldom drawn, so the warm-up backs off: each time a
  key changes before its picture was drawn as often as it was recorded (recording plus
  confirmations), or a recording keeps no picture, the streak the identity's next recording needs
  doubles, up to `PictureCache::MAX_BACKOFF` (6) doublings; drawing a picture as often as it was
  recorded resets it (verifying, a confirmation that stands for a draw counts as one). Content
  changing every 2, 3 or 4 frames stops recording after a few periods; content that settles is
  still cached within `warmup_frames << 6` frames.
- **Drawing.** Only through the exact cells path (`draw_picture_cells`); where it would not be
  exact (a frame painting over its committed cells, wide graphemes under drawn-over cells, link
  keys the frame gives differently) the component paints and the decline is counted. Inside
  another component's recording a child may only be drawn (flattened), never recorded.
- **Memory.** Pictures are bounded by `max_bytes` (32 MiB) of their charged bytes; recordings by
  their own budget (256 Ki cells, 64 Ki operations, 16 MiB). When a frame ends, entries unpainted
  for 120 frames are dropped, then pictures are evicted least recently painted first, ties in
  `LayoutId` order, until the rest fit.
- **Counters.** `PictureCacheStats`: hits, misses, recorded, declined, replay declines, confirmed,
  revision mismatches, evicted, entries and bytes, from `PresentationState::picture_cache_stats`
  and `Terminal::picture_cache_stats`.
- **Opt-out.** `PresentationState::set_picture_cache(None)` / `Terminal::set_picture_cache(None)`
  (or another `PictureCacheConfig`); a terminal presenter reaches it through `terminal_mut()`.
  `Terminal::draw_over` frames, which paint over the committed cells, are not lent the cache.
- **Ownership.** `PresentationState` keeps the cache behind a mutex slot (preparation takes
  `&self`); clones start with an empty cache of the same configuration: it is derived data.

### Invariant and checks

`INVARIANTS.md` has the invariant proposed above verbatim. `docs/tui-framework.md` replaces the
rendered-row cache prohibition with the picture-cache rules and the remaining prohibitions, and
documents the key, verification, eviction and counters in the performance contract.
`packages/tui-components/README.md` keeps wrapped-row caches unsupported and points to pictures.
`scripts/check-tui-paint-caches.sh` (run in CI with `bmux_tui`) rejects rendered-row, wrapped-row
and line caches in the TUI layers and any use of `PictureCache`, `lend_picture_cache` or
`take_picture_cache` outside `bmux_tui`, and (see "Direct child paints") any direct `.paint(`
or `::paint(` call in the TUI layers' library code that `scripts/tui-direct-paints.allow` does
not list.

### F4 API changes

- Added: `bmux_tui::picture::cache` (`PictureCache`, `PictureCacheConfig`, `PictureCacheStats`),
  `PaintCx::{paint_retained, paint_retained_at}`, `Frame::{lend_picture_cache, take_picture_cache}`,
  `PictureCache::MAX_BACKOFF`,
  `PresentationState::{set_picture_cache, picture_cache_stats}`,
  `Terminal::{set_picture_cache, picture_cache_stats}`, `ComponentRevision::is_declared`,
  `snapshot::{check_picture_replay_counts, ReplayCounts, check_picture_cache,
  cached_frame_snapshots}` (the frame snapshot suite runs every scene through
  `check_picture_cache`: six frames drawing from a cache and six verifying must each snapshot
  exactly as the plain paint, with no revision mismatch).
- Changed: `ComponentRevision` has a private field (construct it with `new`); `PaintCx::{clock,
  layout_cx, clip, cursor, selection, focus_scope}` are no longer `const` (they note the read);
  `PaintCx::paint_component` (when the layout is exactly the area), composition children and the
  child-placing `bmux_tui_components` containers paint through `paint_retained`; since the direct
  child paint cleanup, so do `Surface`'s child, `Overlay`'s foreground, `VirtualList` items
  (except one-row leaves, until [Cheaper hits](#cheaper-hits)) and a `Plane`'s live item bodies.

### F4 measurements

Apple M5 Pro shared with parallel builds; times are medians of nine batches and vary run to run
by 10–20% on this machine, so compare within a run. Instruction and allocation counts (the
components bench) repeat.

**Recording through the frame** (`cell_bench`, 420x90 unless noted; best of three runs):

| Paint | Plain paint | Recorded through the frame | Overhead |
| --- | ---: | ---: | ---: |
| `replace_cells` rows, plain styles | 242 µs | 289 µs | +19% |
| `replace_cells` rows, rich styles (tables) | 538–637 µs | 617–736 µs | +3% to +37% (noisy) |
| 300 cards of 20x6 (a fill, 40 border cells, text, a hit each) | 400 µs | 743 µs | +85% |
| Scratch recording of the rows, cells only (for comparison) | | 276–283 µs | |

The target of at most ~5% over a plain paint is **not met**. Rows of many cells cost about a
fifth more (two region copies, coverage and write marks, run extraction); small items cost
nearly double, about 0.45 µs of fixed cost per recording (a dozen allocations) and some 14 ns per
cell write recorded. What makes the cache cheap anyway is that a key is recorded only twice (its
recording and its confirmation) and content that changes every frame is never recorded; with
verification on (debug builds) every reuse records.

**The cache** (`cell_bench::picture_cache_bench`: 300 card components through
`paint_component`, a frame lent the cache with verification off, against no cache; paint only):

| Scenario | No cache | Cached | Change |
| --- | ---: | ---: | ---: |
| One card of 300 changes each frame | 428 µs | 93 µs | 4.6x faster |
| All 300 change each frame | 427 µs | 442 µs | +3.5% (+0.6% to +13% under load) |
| The plane pans (cards move, some cut by the edges) | 520 µs | 138 µs | 3.8x faster |

**Whole frames through `Terminal::draw`** (`components` bench in `scripts/perf-render.py`,
200x60: building the components, layout, paint and encoding), instructions and allocations per
frame:

| Scenario | No cache | Cached | Change |
| --- | ---: | ---: | ---: |
| `components/static-ticker` | 9,471,868 instr, 9,881 allocs | 8,512,899 instr, 8,605 allocs | −10.1% instr, −12.9% allocs |
| `components/all-change` | 11,337,122 instr, 9,882 allocs | 11,474,077 instr, 9,882 allocs | +1.2% instr |
| `components/period-2` (every row changes every second frame) | 10,416,731 instr | 10,559,253 instr | +1.4% instr |
| `components/period-3` (every row changes every third frame) | 10,112,890 instr | 10,252,545 instr | +1.4% instr |
| `components/plane-pan` | 7,583,508 instr, 733 allocs | 5,633,013 instr, 579 allocs | −25.7% instr, −21% allocs |

Paint is only part of these frames: the application builds 59 text blocks and lays them out
every frame, and a panning plane encodes most of the screen again, which the cache does not
change. The cached and uncached frames write the same bytes (tested).

Units of work (coverage counts, exact on any machine) per frame for the same scenarios:
static ticker 677,485 to 574,297 (−15.2%), all changing 1,128,241 to 1,131,701 (+0.31%), plane
panning 1,341,816 to 1,059,749 (−21.0%), period 2 903,125 to 907,644 (+0.50%), period 3
828,048 to 835,264 (+0.87%). The periodic scenarios are the warm-up's worst case: without the
back-off a key changing every other frame was recorded on every repeat frame and never drawn;
with it, each row is recorded a few times while the streak it needs doubles, then never
(`periodic_content_stops_recording` checks no recording happens after the warm-up frames), and
what remains is the layout fingerprint on repeat frames. Both reports are committed as the components baselines
(`docs/perf-baselines/render/components-macos.json`, `work-components-macos.json`), so the gate
now also holds the cached scenarios to these numbers.

The existing render gate (`scripts/perf-render.py check --work`) passes against master's
baselines: allocations, bytes and instructions for the pipeline, pane reader and surfaces, and
units of work (full repaint 5,800,779.57 units a frame, as at F3; idle root surfaces 32,383.58,
against 32,378 at F1). Those paths prepare frames through `PresentationState` and now lend it the
cache each frame, which costs no counted work beyond noise; they paint no `paint_retained`
components, so their output is unchanged.

### Direct child paints

A child painted with a direct `child.paint(layout, cx)` call never reaches the cache: it has no
entry of its own and is cached only as part of whatever ancestor reaches it through
`paint_retained`. Every direct `.paint(` call in the library code of `bmux_tui`,
`bmux_tui_components`, `bmux_tui_runtime` and `bmux_arrange` was audited: of the 315 `.paint(`
calls in those crates, 52 were library code (the rest are tests painting the component under
test), and one more is a path call (`Element::paint(self, ..)`, found once the guard matched
`::paint(`); 4 of them painted a reusable child component subtree past the cache.

Routed through `paint_retained` (no output changes; every frame snapshot, picture replay and
cached-frame check is unchanged):

- `Surface`'s child (under its content style). It keeps a picture when it paints over blank cells
  or opaquely, so a panel whose border or background changes (focus) draws its content.
- `Overlay`'s foreground: the background's cells under it are cleared to blank first, so a dialog
  over live content keeps a picture and is drawn while the content beneath it changes.
- `VirtualList` items (built per frame from their source, at their item's layout) that have
  children or span more than one row: scrolling moves items to new rows, and pictures are local,
  so items shown again are drawn. A one-row leaf (a label, a log line) still painted directly
  (until [Cheaper hits](#cheaper-hits) made drawing it cheaper than painting it):
  routed, a list of one-line labels scrolling a row a frame cost 3.2% more per frame scrolling
  every other frame and 6.3% more scrolling every frame, because finding, fingerprinting and
  drawing a picture costs about what painting a short line does.
- A `Plane`'s live item bodies at `Live` and `Reflowed` detail, when their layout is exactly the
  item's size (as `paint_component`); a body of another size paints clipped to the item, as
  before (since F6 it too is drawn from a picture, through a wrapper keyed by the item). A body painting text over the card's interior fill keeps no picture (until
  [Pictures over a parent's cells](#pictures-over-a-parents-cells); as any child
  writing over its parent's fill); one that paints opaquely is drawn while the plane pans.

The 51 library calls that paint directly, each listed with its reason in
`scripts/tui-direct-paints.allow`:

- **Framework (5)**: `paint_retained_at`'s own paint, `paint_component` for a layout that ignored
  its tight constraints, `PictureRecording::record_component`, and `Element` forwarding to what it
  erases (two calls). The snapshot harness's scene backgrounds (2) are test support.
- **Delegation (11)**: a wrapper painting the component it wraps or builds from the same layout
  node (`Padding` and `Fill` to their `Surface`, `Disclosure`, `DialogComponent`,
  `TextInputBoxComponent`, `ModalFrame`'s tree, scrim and borrowed child, `Pane`'s and
  `VirtualList`'s borrowed components, `TextInputComponent`). The wrapper's entry is keyed by the
  same `LayoutId`, so a second entry would collide with it.
- **Not components (19)**: scrollbars, lists, menus and date pickers painted from caller state into
  an area, rasters, the plane's overview and zoom control. They have no layout node, identity or
  revision; they are cached with the component that calls them.
- **Background fills (9)**: an empty `Surface` built during paint to fill a component's own layout
  child before the component writes over it (status, key hint and progress bars, sparklines,
  empty states, text views, selectable lists, the picker frame's panel). Drawing its picture
  copies as many cells as the fill writes, plus a lookup and fingerprint every frame and two
  recordings; the component's entry includes it.
- **Viewports declaring no revision (2)**: `SelectableList`'s `ItemRows` and `Table`'s `BodyRows`
  borrow paint-time state and report no revision, so the cache would always paint them, after
  hashing the scroll view's revision (an allocation) every frame.
- **The text view's viewport (1)**: its revision includes the scroll offset and its text is the
  view's, so whenever the view repaints its viewport changed too; routed, it only added a lookup a
  frame (cache_showcase: two more entries, a miss on each changing frame, no hit), and it paints
  over the view's background fill, which keeps no picture anyway.
- **A plane body of another size (1)**, painted clipped to its item as `paint_component` does.
  Since F6 this call is the plane's own wrapper painting the body it holds as its only child (a
  body of another size, or a thumbnail's content at its natural size), whose entry covers it.
- **A virtual list's one-row leaf items (1)**, as above.

`scripts/check-tui-paint-caches.sh` lists every direct `.paint(` call, and every path call such as
`Component::paint(`, outside test modules (a `#[cfg(test)] mod name {` at the top level up to its
closing brace in column one, so library code after it is still scanned; `tests.rs`,
`*_tests.rs`, `tests/`) and benches, and fails on any the allowlist does not name (one entry per
call: `path: the trimmed source line`) and on any entry that no longer matches a call. The guard
covers the TUI layers only: component hosts elsewhere (the plugin UI's element tree, the
presenter's components, plugins) still painted children directly; [Cheaper hits](#cheaper-hits)
extends the guard to them.

Tests check that the routed paths draw from the cache, by counting the paints of the routed child
itself (so hits of an ancestor or descendant cannot satisfy them), and each fails with its routing
reverted:
`an_overlay_foreground_is_drawn_from_the_cache_while_its_background_changes` and
`a_surface_child_is_drawn_from_the_cache_while_its_border_changes` (`bmux_tui`),
`scrolled_items_are_drawn_from_the_picture_cache` (items three rows tall in a list scrolled a row
every frame, so the list itself never hits) and
`opaque_bodies_are_drawn_from_the_picture_cache_while_the_plane_pans` (`bmux_tui_components`).
They and `one_row_leaf_items_paint_directly` and
`a_body_ignoring_its_constraints_paints_clipped_with_the_cache_on` also compare every byte
written with and without the cache.

**Measurements.** The `components` bench (`scripts/perf-render.py`, 200x60, instructions per
frame, `docs/perf-baselines/render/components-macos.json`) has a scenario for each routed path,
each also run without the cache. Without the routing (the four calls painting directly) and with
it, the same build otherwise:

| Scenario | Before | After | No cache | Change |
| --- | ---: | ---: | ---: | ---: |
| `components/overlay`: a 12-row bordered dialog over 58 styled rows whose ticker changes every frame | 8,927,254 | 8,841,262 | 9,804,251 | −1.0% |
| `components/list-cards`: a `VirtualList` of bordered two-line cards scrolling a row every frame | 9,212,661 | 6,101,050 | 9,176,281 | −33.8% |
| `components/list-rows`: a `VirtualList` of one-line labels scrolling a row every frame | 1,649,037 | 1,649,277 | 1,587,246 | 0.0% |
| `components/plane-bodies`: 56 live items with opaque, revision-declaring bodies panning a column every frame | 13,243,640 | 8,666,605 | 13,248,337 | −34.6% |

Allocations fall with the instructions (cards 703 to 577 a frame, plane bodies 6,365 to 839,
overlay 8,855 to 8,825) and bytes written are identical. Before, the cached card list cost more
than no cache at all (the list recorded and missed while its items were painted); after, it is a
third cheaper. The overlay gains little here because the 58 rows beneath it dominate the frame.
One-line labels are painted directly, so their list is unchanged; it costs about 4% more with the
cache than without because the list itself changes every frame it scrolls. The five earlier
scenarios do not reach the routed paths (their rows are a `Column`'s children and their cards are
painted with `paint_component`): each is within 0.02% of instructions, with identical
allocations and bytes. The `cache_showcase` counters are unchanged (warm-up: 94 hits, 42 misses;
100 steady frames: 1,185 hits, 110 misses, 91.5%; 100 frames with everything changing: no hit,
2,098 misses; settling again: 1,147 hits, 162 misses; 21 entries, no revision mismatch): it uses
none of the routed containers, and with the text view's viewport routed it only gained two
entries and 200 misses over the 100 changing frames, which is why that call stays direct. Hit
rates as a ratio can fall where caching moves up a level (a bordered panel: one hit a frame on its
content instead of one per row), so the instruction counts above are the measure.

The work baselines (`work-components-macos.json`) are not updated: they need a coverage build;
until they are, the new scenarios have no work baseline and are not gated on units of work.

### Cheaper hits

Drawing a picture cost about what painting a short row does (above), so one-row leaves painted
directly. A profile of `components/list-rows` with them routed put the hit path's own cost in
four places, each removed with no change in output:

- **Lookup.** Entries were a `BTreeMap` keyed by `LayoutId`: a text comparison (`memcmp`) at
  every level, and a second full lookup to count the draw. They are now found by a fixed-key hash
  of the identity's text first (integers compared down the tree, the text once; identities
  sharing a hash are kept apart), and a draw is counted when `begin` hands the picture out (the
  rare replay that cannot be drawn exactly takes it back), so a hit looks its identity up once.
- **Confirmation.** `Picture::same_paint` resolved every covered cell of both pictures (text
  decoded, styles looked up); cells stored alike in rasters sharing their tables, or naming no
  table entry, are now the same without resolving them (`Buffer::same_run`).
- **Revisions.** A hit asks the component for its revision, and the composition components
  hashed theirs (and a text block its text, on every `TextBlock::new`) with `SipHash`. They now
  use the framework's fixed-key multiply-rotate hasher (`bmux_tui`'s internal `fingerprint`
  module, the one layout fingerprints use): a few instructions a word, the same in every process.
  This also makes text blocks cheaper without the cache.
- **Allocations in revisions.** `ScrollViewComponent` and `VirtualListComponent` formatted
  `Debug` text into a `String` to hash it; they now hash the formatted text without building it
  (`common::hash_text`, the same value).

With those, a one-row leaf drawn from its picture costs less than painting it, so every virtual
list item now goes through `paint_retained_at` (`one_row_leaf_items_are_drawn_from_the_picture_cache`,
which compares every byte written with and without the cache). Measured with the components bench
(instructions per frame, 200x60; each column's two values are alternating runs of separate
builds):

| `components/list-rows` | Leaves painted directly | Leaves routed |
| --- | ---: | ---: |
| Master's hit path | 1,652,874 / 1,649,343 | 1,760,126 / 1,759,575 (+6.6%) |
| One lookup, raw-cell confirmation | 1,643,099 / 1,644,405 | 1,648,650 / 1,649,923 (+0.3%) |
| And the revisions' hasher | 1,617,602 | 1,583,277 (−2.1%) |

**Viewports with data revisions.** `SelectableList`'s `ItemRows` and `Table`'s `BodyRows`
borrowed paint-time state and declared no revision. The caller can now declare a revision of its
data (`SelectableList::items_revision`, `SelectableListComponent::items_revision`,
`Table::rows_revision`, `TableComponent::rows_revision`: it changes whenever any item or row
does); with it the rows declare a revision of that data, the policy, styles, state, fallback and
scroll position (and for a table its column widths and body), and their scroll viewport is painted
through `paint_retained_at`, so they are drawn from a picture while only what surrounds them
changes (`item_rows_with_a_declared_items_revision_are_drawn_from_the_picture_cache`,
`body_rows_with_a_declared_rows_revision_are_drawn_from_the_picture_cache`, each comparing every
byte with and without the cache, and against the undeclared run). With it the component's own
revision also hashes that revision instead of formatting every item's or cell's text. Without
it nothing changes. Both calls left the allowlist. `ScrollViewComponent::revision` declared a
revision even when its content declared none (so a viewport of undeclared content could be drawn
stale from a picture); it is now undeclared with its content
(`a_viewport_of_undeclared_content_is_never_drawn_from_a_picture`, and
`a_viewport_of_declared_content_follows_its_scroll_offset`).

The rows' revisions must cover all the state they paint: `item_rows_under_one_items_revision_follow_selection_hover_focus_and_scroll`
and `body_rows_under_one_rows_revision_follow_selection_hover_focus_and_scroll` hold each
selection, hovered row, focus, selected column and scroll offset long enough to be recorded under
one data revision and compare every byte with the plain paint (dropping the state from either
revision fails them). Callers declaring a revision: `SelectDropdown`'s open list (a revision of
its options' ids, labels and disabled flags,
`open_option_rows_follow_their_options_through_the_picture_cache`) and the presenter gallery's
sample list and table (constant). Not yet: `Menu` (its items are rich lines, which it would hash
every paint as its own revision already does; worth it only with a caller-held revision),
completion (the application paints the list and owns the candidates' revision) and the broadcast
plugin's source list.

Measured with two new components scenarios, a 400-item list (table) painted by its host with
`SelectableList::paint` (`Table::paint`) under a ticker row that changes every frame, the selection
moving every ten frames (instructions per frame, two alternating runs; bytes written identical):

| Scenario | Undeclared | Declared | Change |
| --- | ---: | ---: | ---: |
| `components/selectable-list` | 1,914,797 / 1,914,827 | 1,518,437 / 1,516,168 | −20.8% (1,972 to 1,168 allocations) |
| `components/table` | 1,474,151 / 1,473,767 | 878,215 / 878,231 | −40.4% (1,780 to 567 allocations) |

Without the cache they cost 1,910,011 / 1,910,140 and 1,473,600 / 1,473,470: undeclared rows cost
what no cache does. The pictures add about 59 KB of allocated bytes a frame to the list (they are
recorded again whenever the selection moves) and 2 KB to the table.

**Component hosts.** `scripts/check-tui-paint-caches.sh` now also scans the plugin host's
component viewport, the plugin UI, the presenter and its runtime, and every plugin's sources: 63
more direct paints, each listed with its reason (roots painted into a frame of their own, the
plugin UI's element tree, which is not made of components, painters that are not components,
delegation to a component of the same layout node, and the presenter viewer's scroll viewport,
which writes its scroll state back while it paints). The presenter browser's header, a placed
child of its playbook, is now painted through `paint_retained_at` (not measured: the presenter has
no frame bench). Six calls are listed as not routed yet: children a plugin lays out during its own
paint and places by a rectangle (the presenter player's slide, overlay and notes, the sidebar's tab
list) and the sidebar card's field text; routing them needs a check that each honoured its size and
a measurement in the plugin's frames, which do not exist yet, so these stay open rather than
decided. `packages/cli`'s child paints are still outside the guard.

**Open: `surfaces/idle` units of work.** The render gate's units of work for idle root surfaces
were 32,377.87 a frame in the baseline (32,383.58 when F4 landed); master measures about 0.31%
more, above the gate's 0.2%. It has not been bisected: units of work need a coverage build, which
the shared machine this was done on could not take, and wall-clock or instruction counts cannot
see 0.3% here (macOS instruction counts include the kernel's, and the gate allows them 2%). Read
from the code, the idle path prepares frames through `PresentationState`, which lends its picture
cache each frame but paints no `paint_retained` component. F4's own commits (`e95bbd786`,
`bdd4a80a8`) measured 32,383.58 when they landed, so the candidates are master's later commits on
that path: keying cached pictures by the frame's picture capabilities (`f107bec54`), presenters
declaring those capabilities (`296ab973d`), staging projected pictures (`8510c1beb`) and keeping a
prepared frame's size (`5f2cb4d11`). Next step: `scripts/perf-render.py work --scenario idle`
(surfaces) at `e8d62f7a8` and at master, diffing the per-function units, then bisecting those
four.

**All scenarios** (`component_bench`, instructions per frame, master and this change alternating
twice; allocations and bytes written identical unless noted):

| Scenario | Master | After | Change |
| --- | ---: | ---: | ---: |
| `components/static-ticker` | 8,528,914 / 8,536,275 | 8,032,377 / 8,030,818 | −5.8% |
| `components/all-change` | 11,457,394 / 11,468,800 | 10,987,405 / 10,993,223 | −4.1% |
| `components/period-2` | 10,545,010 / 10,551,573 | 10,071,893 / 10,068,050 | −4.5% |
| `components/period-3` | 10,240,039 / 10,250,945 | 9,763,791 / 9,763,967 | −4.7% |
| `components/plane-pan` | 5,673,522 / 5,672,937 | 5,601,991 / 5,602,128 | −1.3% |
| `components/overlay` | 8,823,406 / 8,832,823 | 8,270,768 / 8,266,860 | −6.3% |
| `components/list-cards` | 6,100,233 / 6,101,859 | 5,924,470 / 5,927,215 | −2.9% (577 to 569 allocations) |
| `components/list-rows` | 1,648,134 / 1,646,999 | 1,566,908 / 1,567,272 | −4.9% (1,875 to 1,776 allocations) |
| `components/list-rows/no-cache` | 1,584,618 / 1,585,268 | 1,559,869 / 1,560,157 | −1.6% |
| `components/plane-bodies` | 8,667,633 / 8,672,853 | 8,639,502 / 8,638,613 | −0.3% |
| `components/plane-thumbnails` | 16,199,617 / 16,207,979 | 16,162,796 / 16,148,257 | −0.3% |
| `components/plane-thumbnail-zoom` | 62,206,227 / 62,304,698 | 62,308,525 / 62,324,434 | +0.0% to +0.2% |

The uncached scenarios fall by 0–4% too (text blocks hash their text faster). A list of one-line
labels scrolling a row a frame now costs 0.5% more with the cache than without (it was 4%): the
list itself changes every frame it scrolls, and its revision still formats each visible key
(`K: ToString`).

### Pictures over a parent's cells

A component that wrote text over its parent's fill (or restyled cells it did not paint) kept no
picture: recorded through the frame, its cells there are the fill patched by its text, and the
patch itself is gone. Now such a recording keeps the cells that were under it (its *underlay*, the
copy of the frame's cells taken before it painted, which the blank check already made) and is drawn
only over the same cells:

- **Recording.** `finish_through` declines only when a cell it drew over or restyled held a wide
  grapheme (whose repair only its operations know). When every such cell was blank the picture is
  the patch a scratch frame holds, as before, and draws over anything. Otherwise it keeps its
  underlay (charged to its bytes, and declined when that takes it past the picture's byte budget,
  `an_underlay_counts_toward_the_picture_budget`) and its drawn-over and restyled cells are the
  frame's cells after it painted.
- **Drawing.** Such a picture draws through the cells path only where the cells under its
  drawn-over and restyled runs are its underlay's (`Buffer::same_run_at`, raw cells when stored
  alike); those runs are then copied like opaque ones. Elsewhere it declines and the component
  paints. A paint is a function of its key and of the cells under it, so where they are the same
  the copy is the paint: replay stays indistinguishable from painting. Inside a parent's recording
  the flattened picture covers those runs as drawn over (`Overlay`/`Restyle`), so the parent's own
  picture depends on what is under them exactly as before.
- **The cache.** A confirmation recorded over other cells is no evidence about the revision (it
  differs because the cells under it did): the picture is dropped and the warm-up starts again,
  backing off as a changed key does; so is a picture whose draw declines. A dishonest revision is
  still caught by a confirmation over the same cells.
- **Checks.** `check_picture_replay` records every scene through a frame over busy and wide
  backgrounds too, and draws each picture kept at every placement over every background: one with
  an underlay must match the paint wherever it draws (and draws only where the cells under it are
  the same), and the scratch recording is compared only for pictures recorded over blank cells.
  `text_drawn_over_painted_cells_is_drawn_only_over_the_same_cells` (drawn over the same dots,
  declined and re-recorded over other dots), `a_confirmation_over_other_cells_starts_the_warm_up_again`
  and `text_a_surface_child_writes_over_its_fill_is_drawn_while_the_border_changes` compare every
  frame with the plain paint.

Measured with a new components scenario, `components/panel-pulse` (20 bordered panels whose border
colour changes every frame, each holding nine lines of notes written over the panel's fill), this
build against the same build declining such recordings, alternating twice:

| Scenario | Declined | Kept with underlay | Change |
| --- | ---: | ---: | ---: |
| `components/panel-pulse` | 5,938,516 / 5,938,213, 781 allocations | 5,655,827 / 5,656,462, 421 allocations | −4.8% |
| `components/panel-pulse/no-cache` | 5,907,654 / 5,907,444 | 5,907,604 / 5,907,728 | 0.0% |

Bytes written are identical. Every other scenario moves by −0.02% to +0.15%, the uncached ones as
much as the cached, which is the two builds' code layout: none of them records over cells that were
not blank. The panels themselves still repaint (their border changes); their notes are drawn.

## F5: the cell resampler

A picture can be drawn through any projection: `PaintCx::draw_picture_resampled(picture,
projection, options)` (and `draw_picture_projected`, with the default options). Integer
translations take F3's exact path, unchanged; every other class resamples the picture's cells onto
the terminal grid, and maps every metadata channel through the same sampling. No committed
snapshot changed.

### Sampling

Each terminal cell inside the picture's projected bounds and the clip maps back through the
inverse projection at its centre (`PictureMapping::sample`, which is `Projection::unproject`); the
picture cell that point lands in is the cell it shows. The four corners of the terminal cell map
back too, giving its *footprint*: on an axis-aligned grid (no rotation, skew or perspective; flips
allowed) a cell is *magnified* when its footprint spans at most one picture cell each way, and
elsewhere when its footprint covers at most one cell of area; otherwise it is *minified*. A
projective footprint is computed per cell, so one draw can magnify near the viewer and minify
toward the horizon. Cells landing outside the picture, behind the horizon, or on cells the
picture never wrote are left alone.

**Magnification.**

- *Text* is drawn once per glyph, in the terminal cell whose sample lies closest to the centre of
  the glyph's first column, ties to the upper left (`PictureMapping::anchor_cell`; on an
  axis-aligned grid the column and the row are chosen independently, from per-column and per-row
  tables). The other cells the glyph covers show its background. So text reads normally at scale 1
  under any sub-cell offset (no glyph lost or repeated), is spaced out at 2x on the upper row of
  each block (`l e t   r o w s`), and is never smeared.
- *Wide glyphs* are drawn only where the next terminal cell samples the same glyph; otherwise the
  cell shows the glyph's background. A wide glyph is never split, and a recorded draw clipped
  through the glyph blanks the same cell a direct draw does. A glyph whose continuation falls
  outside the clip is dropped and its cell left alone, as the exact path leaves it.
- *Box drawing* on an axis-aligned grid is redrawn from the arms crossing each terminal cell's
  edges: a cell holding the glyph's centre lines draws the joint with the glyph's own arms leaving
  through its far edges, and other cells draw the strokes passing through them (`┌` at 2x is `┌─`
  over `│` and a blank; at 3x the joint is the middle cell). Weights (light, heavy, double) and rounded
  corners are kept; flips flip the arms. Under rotation, skew or perspective the strokes are
  sampled into Braille dots.
- *Block elements* are sampled on an 8x8 grid per terminal cell and redrawn with the block glyph
  closest to the result (halves, quadrants and eighths); *Braille* is sampled dot by dot; *shades*
  repeat.

**Minification.** Each terminal cell takes one sample per dot of the chosen glyph set (two per dot
each way when a dot spans more than a picture cell), looks each distinct picture cell up once, and
summarizes:

- colours: the dominant background of the samples and the dominant foreground of the inked ones,
  or with `ColorSummary::Average` the mean of 24-bit colours (dominant otherwise); earlier samples
  win ties;
- glyph, by `GlyphSummary`: `Representative` (the most common inked narrow glyph), `Density`
  (`░▒▓█` by the fraction of inked samples), or `Subcell` (Braille 2x4, quadrant 2x2, sextant 2x3
  or half-block 1x2 dots set where the picture has ink). `Auto`, the default, is `Representative`
  while a cell covers at most two picture cells on an axis-aligned grid (a mild zoom out stays
  legible) and Braille beyond. Text inks its whole cell, a light shade none; box strokes, thinner
  than a dot, ink their arms' half-cells so point samples cannot miss them.
- coverage: skipped when most samples are transparent, else the most common coverage of the
  shown samples (opaque, drawn over or restyled; ties to the more opaque). An opaque summary takes
  its background from the opaque samples alone, so a drawn-over sample's unset background never
  erases the frame's. Summaries carry no link and no modifiers.

**Coverage.** Opaque picture cells replace the frame's, drawn-over cells are drawn over (their
style a patch, as painted), restyled cells restyle the frame's, and blended cells are drawn as the
scratch frame blended them over blank (a resampled cell cannot be blended again exactly).

Cells are written through `PaintCx` (opaque runs with `replace_cells`, drawn-over cells with
`set_cell`, restyles with `restyle`) in a context clipped to the visible cells with no inherited
style, so write tracking, wide-grapheme repair and recording behave as for any paint. Every call,
cells and metadata, is issued in the drawing context's local coordinates (the resampler reaches
the context only through a wrapper that translates its terminal geometry), so a resampled draw
records the same operations wherever it is drawn: a picture recorded through the frame at an offset
equals the scratch recording, and the picture cache confirms a component drawing resampled content
while it moves (`resampled_draws_record_the_same_at_any_offset`,
`a_component_drawing_resampled_content_is_cached_while_it_moves`).

### Metadata

Every channel uses the cells whose samples land in a region, the cells that show it, so painting
and interaction agree. Geometry is computed without the clip (on an axis-aligned grid in closed
form: the sampled columns and rows of a rectangle form one rectangle, found from the projection of
its edges and checked against the samples) and clipped only as it is registered, so a resampled
draw recorded into a picture replays exactly through any clip.

| Channel | Through a resampled projection |
| --- | --- |
| Hits and focus geometry | the cells sampling the region, with its id and properties, in the picture's order: one rectangle on an axis-aligned grid, a run per row otherwise. A region no cell samples anywhere (minified away; checked over its projected cells when they are few) keeps the cell its centre projects into, so it stays reachable. `Hit::local` is relative to the rectangle: forward events with `PictureMapping` instead. |
| Focus scope | selected after the picture's hits (which keep their scopes) and before its selection scopes, as painted |
| Semantics, selection scopes, metadata availability | the cells sampling the area on an axis-aligned grid; the cells covering its projection otherwise (conservative) |
| Selection fragments and text runs | runs become fragments; on an axis-aligned grid each covers exactly the cells sampling it and is dropped when none does or when the clip cuts it (as a paint drops a partly clipped fragment); dropped under rotation, skew and perspective, where the scope stays and input reaches local cells through the mapping |
| Cursor | the cell showing the cursor's cell, else the cell its centre projects into |
| Occlusions | the frame's earlier metadata loses the cells sampling the occluded area |
| Images | not resampled (a cell presenter cannot scale them; F7 presenters can); the cells painted under them are drawn; image declarations are kept |
| Links | registered again; magnified cells keep theirs under the frame's key, summaries have none |
| Damage | the cells covering each damaged area's projection (a superset) |
| Scroll hints and moves | dropped: whole-cell motion does not survive resampling; the written cells are reported |
| Written spans | reported by the writes, as for any paint |

### Input: `PictureMapping`

The draw returns `ProjectedDraw { path, mapping }`; `PaintCx::picture_mapping` returns the same
mapping without drawing, for an event handler that recomputes the layout it painted. The mapping
is the paint's sampling, so routing cannot drift from the picture:

- `to_local(terminal)`: the picture cell a visible terminal cell shows (its centre's sample);
- `forward_mouse(event)`: the event with its position in the picture's local coordinates;
- `hit_test(picture, terminal)`: the picture's topmost hit region there, with the local cell;
- `to_terminal(local)`: the visible cell showing a picture cell (the anchor rule), with
  `to_local(to_terminal(cell)) == Some(cell)` whenever it is `Some`; `project_cell(local)` is
  where a minified cell appears;
- `local_point` and `sample` for fractional positions, `visible`, `origin`, `projection`.

### Thumbnails

`Picture::thumbnail(size, options)` records the picture drawn through the scale that fits its
bounds onto exactly `size` cells (each axis on its own), as a new picture with bounds at the
origin: the generic `thumbnail` detail level for the plane (F6), with every channel the resampler
carries. A thumbnail the size of the picture is the picture replayed exactly.

### Tests

- `packages/tui/src/resample/tests.rs`: golden frames (`packages/tui/tests/resample_snapshots/`)
  of a card (box border, linked title, wide glyph, block bars, Braille, shades, button, every
  metadata channel), a chart and a code view through 2x, 1/2, 1/4, a sub-cell offset, a
  non-uniform stretch, a rotation, a skew and a perspective quad, and the card at 1/2 with every
  summary; integer translations take the exact path; text legibility at scale 1 and 2x; box
  arms at 2x, 3x and flipped; wide glyphs never split (also cut by a clip's edge, matching the
  exact path); summaries' majority coverage over drawn-over and opaque cells; metadata mapping at 2x, rotated and at 1/4;
  drawn-over cells; round-trip routing (every visible cell's frame hit equals the picture's hit at
  its local cell, every shown local cell round-trips, every cell is shown when magnified on an
  axis-aligned grid, a click on the projected button forwards to its local cell); the mapping
  without painting equals the paint's; resampled draws of two scenes through all eight
  projections recorded and replayed exactly (`check_picture_replay`, 48 draws each); thumbnails;
  and a property test over random scales, aspect ratios, rotations, skews, translations and
  perspective rows: deterministic, nothing written outside the visible cells, wide glyphs intact,
  routing as above; and one over random projections and clips of rows of wide glyphs: nothing
  written outside the clip, wide glyphs intact.
- `packages/tui/src/resample/glyphs.rs`: every block element and box glyph round-trips through
  its pattern or arms; sextants cover every mask once.
- `packages/tui-components/tests/picture_thumbnails.rs`: thumbnails of a table, text, a line chart
  with a bar chart, and a code view at 1/2 and 1/4 (snapshotted as `thumbnail_*`), checked for ink
  rows following the picture's, text colour, density by line length, chart extent and bar
  lengths, the code card's frame, legible code at 2x, and hit regions; each thumbnail's draw also
  replays exactly from a picture.

### Resampler measurements

`cell_bench` (`cargo test -p bmux_tui --release cell_bench -- --ignored --nocapture`), Apple M5
Pro heavily shared with parallel builds (load average about 20; compare within a run), 420x90
frame with written-span tracking, median of nine batches:

| Operation | Plain | Rich |
| --- | ---: | ---: |
| Direct paint (`replace_cells` rows into a reset frame), for reference | 290 µs | 744 µs |
| Downscale 0.5 of an 840x180 picture, Braille | 5,631 µs | 6,160 µs |
| Downscale 0.5, representative glyphs | 4,792 µs | 5,184 µs |
| Rotate 0.2 rad at scale 1 | 2,576 µs | 3,475 µs |
| Upscale 2x | 1,493 µs | 1,849 µs |
| Half-cell offset at scale 1 | 1,618 µs | 2,199 µs |
| Thumbnail 840x180 to 84x18 (recorded) | 2,598 µs | 2,988 µs |

Instructions retired per frame (a fixed frame count under `/usr/bin/time -l`, unaffected by the
load): the minified full screen fell from 135 to 84 million and the half-cell offset from 40 to 34
million with per-axis anchor tables, decoding compact cells directly (a one-byte ASCII fast path
with static symbols) and looking each distinct source cell up once per minified cell, with output
unchanged. What remains is per-sample work (landing, lookup, decode, ink test) of about 250
instructions; the next step, if the plane needs it, is per-row decoded caches on axis-aligned grids,
where a row of terminal cells samples the same few picture rows. A plane draws most items through
thumbnails cached as pictures (F4), which replay at F3's cost.

### Resampler API changes

- Added: `bmux_tui::resample` (`ResampleOptions`, `GlyphSummary`, `SubcellGlyphs`,
  `ColorSummary`, `PictureMapping`, `ProjectedDraw`); `PaintCx::{draw_picture_resampled,
  picture_mapping}`; `Picture::thumbnail`; `ReplayPath::Resampled`.
- Changed: `PaintCx::draw_picture_projected` resamples every class other than integer translation
  instead of refusing it.
- Removed: `PictureReplayError::UnsupportedProjection` (nothing returns it).

## F6: the plane, painted from pictures

The `plane` feature has every part the phase table names (items with stable `ItemId`s,
connectors, zones, the overview, pan and zoom input, detail levels chosen by zoom; see
[Plane progress](#plane-progress)), and its item content is now painted from pictures: thumbnails
are recorded once and redrawn through the resampler at each zoom, and every live body is drawn from
its picture. Item chrome and zones stay painted, by measurement (below). No committed snapshot
changed.

### Thumbnails from pictures

- **Sources.** `PaintCx::record_component_retained(component, size)` records exactly what
  `record_component` records (a complete picture, for drawing through a projection), but through
  the frame's picture cache: the cache keeps it as a *source* entry under the F4 key (`LayoutId`,
  declared `ComponentRevision`, layout fingerprint, size, inherited style). Drawing through a
  projection records anyway, so a source needs no warm-up: the first recording is kept, the next
  of the same key confirms it (`Picture::same_recording`, every operation compared), and from
  then on it is handed out instead of recording. A source whose paint read the presentation clock
  is not kept, and whatever draws it notes the clock read too. Sources sit beside the painted
  entries (an identity may have both), share the memory bound, idle dropping, least-recent
  eviction and counters (a source handed out is a hit), and with `verify` every reuse records and
  compares. Nothing outside `bmux_tui` holds them: the plane only asks the frame.
- **The plane's thumbnail** is a component (`plane::live::Thumbnail`, crate-internal) the size of
  the content rectangle on screen, keyed `{prefix}.item.{id}.thumbnail` and painted with
  `paint_retained_at`: it fills the interior as the frame did (so it covers its cells itself and
  its picture replays over anything), takes the content's picture at its natural size from
  `record_component_retained` (under `{prefix}.item.{id}.thumbnail.content`, so closures'
  content, which shares one identity, is keyed by item), and draws it through the scale onto its
  own origin with the plane's `ThumbnailRenderer`. Its revision combines the content's revision,
  the renderer's (`ThumbnailRenderer::revision`, declared by `ProjectedPictures`, undeclared by
  default), the natural size and the fill. So a thumbnail is recorded once per (item, content
  revision, natural size, style) and drawn at every zoom from that picture; and while the plane
  pans at one zoom (whole-cell moves), the scaled drawing itself is a cached picture replayed
  exactly, without resampling.
- **Content revisions.** `ItemContent::revision(ComponentRevision)` declares a revision for
  content whose component declares none (a closure's), and `ItemContent::content_revision` is
  the one used (the given one, else the component's). The examples declare it for their charts
  and code viewers (fixed data); content with an undeclared revision is recorded every frame, as
  before.
- **Translation.** The thumbnail now draws through the scale at its own origin, placed at the
  item's cell, instead of through the scale and the item's translation from the viewport's origin;
  for whole-cell placements the two sample alike, which every snapshot and the output digests
  below confirm.

### Live bodies of any size

A body laid out to exactly its item's content size was already painted with `paint_retained_at`.
A body that ignored its tight constraints is now painted through a wrapper (`ClippedBody`) keyed
`{prefix}.item.{id}.body`, whose node is the content size with the body's layout as its only
child (so the fingerprint covers both), and which paints the body clipped to the item, exactly as
before: it is drawn from its picture while the plane pans
(`a_body_ignoring_its_constraints_is_drawn_clipped_from_the_picture_cache`). A body laid out to
exactly its content size whose content declares the revision (`ItemContent::revision`, as the
examples' charts and code viewers do) is painted through the same wrapper under that revision,
so it too is drawn from its picture
(`bodies_whose_revision_their_content_declares_are_drawn_from_the_picture_cache`). The one direct paint
the wrappers need (`paint_body`) replaces the plane's earlier allowlisted one.

### Chrome and zones

Measured with the plane benchmark (`plane_bench`, 3000 items, best frame of 60, three alternating
rounds, a build that could skip each part; output otherwise unchanged): cards and pills are 6–7%
of a frame (zoom 1: 0.99 ms to 0.92 ms without them; zoom 0.3: 2.27–2.31 ms to 2.13–2.16 ms),
zone bands 10–24% (zoom 0.3: 2.07–2.09 ms without them; zoom 1: 0.75 ms).

- **Cards and pills stay painted.** Replaying a card saves part of its paint (F4's cards drew in
  about a third of their paint), so at most about 4% of these frames, and only with a revision for
  each item, which `PlaneItems` does not have: one would mean hashing the item's name, emphasis,
  flags and the caller's `card_lines` (built every frame anyway) per card per frame, about what
  painting a 30 x 4 card costs. A pill is one row (F4 measured one-row leaves as cheaper painted
  than drawn) and its cap draws over whatever is under it, which keeps no picture. Hit regions are
  reported to the caller's `ItemSink` while drawing, which a replay would have to repeat anyway.
- **Zones stay painted.** A band is as large as its zone, so at any zoom worth caching it runs
  past the viewport, and F4 records only wholly visible paints; bands are tinted over the canvas
  and the connectors' cells, which keeps no picture either; and a picture of the viewport's bands
  changes with every pan. Their cost is filling cells, which a picture's copy would not reduce much.

### Exit criteria

| Criterion | Evidence |
| --- | --- |
| Items with stable `ItemId`s, connectors, zones, overview, pan and zoom input | the plane module and its parity fixtures (`plane_parity`, `plane_drawing_parity`, `plane_interaction_parity`), all unchanged |
| Detail levels chosen by zoom | `DetailThresholds::level` and `content_level`, the showcase and `plane_large` frame snapshots, unchanged |
| Painted from pictures | thumbnails recorded once per key and resampled from it (`thumbnails_are_recorded_once_across_zooms`: two recordings in 16 frames of changing zoom), their scaled drawing replayed while panning (`thumbnails_are_recorded_once_and_drawn_from_the_picture_cache_while_the_plane_pans`), live bodies of any size drawn from pictures; chrome and zones painted by measurement |
| Output unchanged | every plane parity fixture, plane frame snapshot and showcase snapshot; cached, verified and uncached runs write the same bytes (`verified_thumbnails_record_every_frame_and_find_no_mismatch`, `showcase_thumbnails_draw_the_same_through_the_picture_cache`, `cached_and_uncached_frames_write_the_same_bytes`); output digests equal before and after |
| Sources follow F4's rules | `bmux_tui` tests: recorded, confirmed then reused; every key part records again; undeclared never cached; verifying records every reuse; a dishonest revision caught; a clock-reading source never reused (and its drawing reads the clock); idle, invalidated and over-bound sources dropped |

### F6 measurements

Apple M5 Pro shared with parallel builds (load average 10–17). Master and this change were built
once each and run alternately three times; instruction ranges are over the rounds, allocations
and bytes repeat exactly.

**Component frames** (`component_bench`, 200x60 through `Terminal::draw` with the cache as release
builds have it; instructions, allocations and allocated bytes per frame):

| Scenario | Master | F6 | Change |
| --- | ---: | ---: | ---: |
| `components/plane-thumbnails` (120 thumbnails, panning) | 108.20–108.29 M, 66,071.71, 5,245,319 B | 16.20–16.21 M, 2,153.99, 261,149 B | −85.0% instr, −96.7% allocs |
| `components/plane-thumbnail-zoom` (zoom steps every frame) | 112.00–112.12 M, 67,803.49, 5,347,391 B | 62.26–62.36 M, 6,580.35, 1,112,457 B | −44.4% instr, −90.3% allocs |
| `components/plane-thumbnails/no-cache` | 108.18–108.28 M, 66,071.71 | 103.50–103.55 M, 60,361.8 | −4.3% instr |
| `components/plane-thumbnail-zoom/no-cache` | 112.03–112.04 M, 67,803.49 | 111.28–111.41 M, 66,940.89 | −0.6% instr |
| `components/plane-pan` | 5,674,320–5,679,696, 578.79, 36,762 B | 5,674,387–5,679,450, 578.79, 36,762 B | none |
| `components/plane-bodies` | 8,665,227–8,672,617, 838.73, 189,210 B | 8,663,627–8,671,139, 834.73, 184,917 B | −0.5% allocs, −2.3% bytes |

Bytes written are identical in every scenario. `components-macos.json` records the new scenarios
and the plane-bodies numbers. Without the cache this scenario's thumbnails also got slightly
cheaper (their content is recorded under the plane's wrapper; not investigated further). The
content table of a frame is now reserved once (it grew by doubling, and each entry grew by the
optional revision), which is the plane-bodies saving.

**A thumbnail-heavy scene** (`plane_showcase` at 200x60, zoom 0.375: its tables, code viewers and
charts as thumbnails; `thumbnail_metrics` in `tests/plane_showcase_frames.rs`), panning three
columns a frame, or zooming between 0.35 and 0.4 a step a frame:

| Scenario | Master | F6 | Change |
| --- | ---: | ---: | ---: |
| Pan, cached | 6.83–6.85 M, 2,300, 377,259 B, 287–388 µs | 2.33 M, 425, 162,811 B, 100–132 µs | −66% instr, −82% allocs |
| Zoom steps, cached | 7.28–7.30 M, 2,594, 410,147 B, 329–409 µs | 4.99–5.01 M, 780, 207,364 B, 204–314 µs | −31% instr, −70% allocs |
| Pan, no cache | 6.76–6.77 M, 2,300, 377,259 B | 6.82–6.85 M, 2,333, 378,728 B | +0.9% instr, +33 allocs |
| Zoom steps, no cache | 7.27–7.29 M, 2,594, 410,147 B | 7.30–7.33 M, 2,631, 411,836 B | +0.4% instr, +37 allocs |

The frames' output digests are equal before and after (`05e7de28885eb994` panning,
`3c16421967d1c595` zooming). With the cache opted out, each thumbnail now formats its identities
and builds its wrapper's node (about six allocations); asking the content's revision once per
recording (a table's revision formats every cell) keeps the rest at master's cost.

**The plane benchmark** (`plane_bench`, no content): frame snapshots, allocations and bytes are
identical at every zoom; times are within the machine's noise (zoom 1 source frames 1.09–1.62 ms
on master and 1.13–1.63 ms with F6, medians over the rounds).

### F6 API changes

- Added: `PaintCx::record_component_retained`; `ItemContent::{revision, content_revision}`;
  `ThumbnailRenderer::revision` (default undeclared; `ProjectedPictures` declares one).
- Changed: `PictureCacheStats` counts sources with the painted entries; `PictureCache::invalidate`
  drops an identity's source too.

## Plane paint performance

bdag drew its 3000-asset graph (about 5,400 connectors) through the composed `Plane` paint
byte for byte, but frames were 20–50% slower in release than its own canvas and allocated 1.4–4.6
times the bytes. Five causes were removed, with no change in any output: every frame snapshot,
plane parity fixture (camera, drawing, interaction, connectors) and resampler test is unchanged.

- **Sub-cell raster** (`bmux_tui::subcell`): a cell was its mask and an `Option<SubcellInk>`
  holding a whole `Style`, copied on every dot, and each dot recomputed the extents and matched
  on the mode; painting built a `String` per cell. Cells are now eight bytes (mask, priority, ink
  index). Each primitive interns its style once in a per-raster table (open-addressed over a fixed
  FNV hash, last style first; indexes are never observable: rasters compare, read and paint by
  resolved style). Dot positions come from shifts and masks worked out once per raster, a stroke
  applies its dots a cell at a time (equal to dot by dot: one ink per stroke, cells independent),
  and `PaintCx::rasterize_chars` writes glyphs without a string per cell (the same cells, order
  and write tracking as `rasterize`). `SubcellRaster::reset` reuses storage.
- **Spatial index** (`PlaneIndex`): queries cloned the wide set into a `BTreeSet` of every
  candidate and looked each up in a `BTreeMap`. Entries now live in a vector by order (holes
  compacted once they outnumber items), buckets are sorted vectors, candidates are deduplicated
  by sorting or, when many, a bitmap (both buffers reused), and a query holding the cached index
  bounds walks the items in order, reporting the same stats as gathering every bucket.
  `query_into`, `query_where_into` and `PlaneState::visible_into` fill a caller's vector;
  `visible_by_distance` uses them.
- **Connectors**: `&[Connector]` made callers build every connector and compute every ink each
  frame. A `ConnectorSource` (count, bounds, route, target, ink by index; slices are one, and
  `ArrangedPlane::connector_source` keeps bounds beside its routes) is drawn through a
  `ConnectorSelection`. Each frame asks for every connector's bounds, for targets until one is
  drawn larger than a point (deciding arrowheads), and for the route and ink, at most once each,
  only where bounds touch the viewport grown by three cells (a connector farther off leaves no
  mark: snapped ends stay within a cell of their items, arrowheads within two); a test counts the
  calls. `Plane::connector_source` takes one; the slice API remains.
- **Composed paint**: visible items went into an unsized vector of item and content (about 400
  bytes each) and points were cloned again for labels. The visible list is now sized once, content
  sits in a side table for the items that have it, labels take points by position
  (`LabelPolicy::place_by`), and `Plane::paint_with_scratch` reuses a caller-owned `PlaneScratch`
  (visible items, orders, raster, connector selection, occupancy, label candidates).
  `PlaneItems::overview_emphasis` spares the overview from building every item.
- **Building blocks**: `ZonePainter`, `LabelPolicy::place`/`place_by` and `ItemPainter` (cards,
  pills and points, reporting drawn cells and every widened item to an `ItemSink`;
  `ItemHits` is the plane's own) are public for applications composing their own paint.

### Plane paint measurements

`plane_bench` (`cargo test --release -p bmux_tui_components --features all --lib
plane_bench::plane_metrics -- --ignored --nocapture`): 3000 items of 30 x 4 in four outer zones of
five inner zones (24 zones), 5,371 S-curve connectors (arrowheads from zoom 0.1), one item
selected, arranged by `bmux_arrange` with bdag's graph generator; 200 x 60 frames, the camera on
the plane's centre. A frame is what a caller does every frame: describe the connectors and paint.
*Slice* builds every connector with its ink and calls `paint`; *source* uses
`ArrangedPlane::connector_source` and `paint_with_scratch`. Times are the median (and fastest) of
60 frames; allocations and bytes are per frame on the painting thread. Apple M5 Pro shared with
other builds (load average 13–20); master, this change and bdag ran alternately three times, and
the middle round is shown (master and this change agree within about 10% across rounds). bdag's
column is its own `graph_perf` test (`--release`, the fastest of three whole-app frames: canvas,
chrome and panels), with its range over the three rounds.

| Zoom | Master (slice) | Slice | Source | bdag's canvas |
| --- | ---: | ---: | ---: | ---: |
| 0.01 | 1.72 ms (1.53) | 1.53 ms (1.28) | 1.34 ms (1.20) | 2.06 ms (1.55–2.06) |
| 0.1 | 3.14 ms (2.99) | 2.71 ms (2.40) | 2.63 ms (2.32) | 2.94 ms (2.55–2.94) |
| 0.3 | 3.36 ms (2.98) | 2.77 ms (2.44) | 2.65 ms (2.45) | 3.13 ms (2.80–3.13) |
| 1.0 | 1.59 ms (1.43) | 1.17 ms (1.05) | 1.17 ms (1.01) | 1.73 ms (1.73–1.98) |

| Zoom | Master bytes (allocations) | Slice | Source | bdag's canvas |
| --- | ---: | ---: | ---: | ---: |
| 0.01 | 4,275,026 (699) | 1,732,482 (118) | 483,962 (78) | 923,918 (10,941) |
| 0.1 | 1,857,837 (4,307) | 1,159,139 (1,253) | 143,163 (1,203) | 935,335 (11,626) |
| 0.3 | 1,374,912 (6,756) | 1,069,659 (2,287) | 166,411 (2,242) | 965,597 (12,534) |
| 1.0 | 1,017,773 (4,661) | 764,282 (301) | 24,370 (267) | 904,713 (11,623) |

Most of a frame is now stroking the connectors' visible dots (about 0.3 million line steps at
zoom 0.01 and 0.8 million at 0.1 and 0.3, the same algorithm and work as bdag's canvas). The slice
path's bytes are mostly the caller's 5,371 connectors (about 0.5 MB) and buffers a scratch would
keep; the source path's are mostly the visible items' descriptions (about 150 bytes each). Each
frame digest (`frame_snapshot`) is identical between master and this change at every zoom, and
`every_path_paints_the_same_frames` checks the source path against the slice at four camera
positions per zoom.

### Strokes

Drawn through the plane, bdag's graph was 4–8% slower at zoom 0.01 than its own canvas, with
`SubcellRaster::line` about half the frame: far zoomed out a frame is tens of thousands of strokes
a few dots long, where per-stroke and per-dot overheads dominate. With no change in output:

- A stroke applies each dot to its cell as it comes (as `dot_id` does). Grouping consecutive dots
  per cell (equal to dot by dot) cost a compare and a branch per dot, more than the writes it
  saved on short strokes.
- Samples skip the per-dot finiteness test: a stroke's endpoints and parameter are finite once
  it is accepted.
- A segment inside the raster grown by one dot is not clipped: neither clipping cuts it, so it is
  sampled exactly as before, without four divisions.
- `SubcellRaster::stroke` returns a `SubcellStroke` pen interning its ink once for any number of
  lines, polylines and curves; the connector layer draws each connector's segments with one.

`subcell::bench` (`cargo test -p bmux_tui --release --lib subcell::bench -- --ignored
--nocapture`) strokes 60,000 short segments (up to 12 dots, some crossing the edge, four inks) on
a 200 x 60 Braille raster under each clipping, then 6,000 short S-curves, and prints the median
and fastest of 31 batches with a digest of the raster. Before and after, run alternately three
times on a loaded Apple M5 Pro (medians, ranges over the rounds; digests identical):

| Case | Before | After |
| --- | ---: | ---: |
| 60,000 lines, parametric clipping | 4.41–4.48 ms | 2.36–2.44 ms |
| 60,000 lines, snapped clipping | 4.24–4.28 ms | 2.39–2.43 ms |
| 6,000 S-curves | 1.05–1.20 ms | 0.82–0.94 ms |

`plane_bench` does not move beyond noise (medians over the same three alternating rounds; frame
digests, allocations and bytes identical): its 5,371 connectors are long S-curves whose time is
the per-dot sampling itself, which both versions do identically.

| Zoom | Slice before | Slice after | Source before | Source after |
| --- | ---: | ---: | ---: | ---: |
| 0.01 | 0.97–0.98 ms | 0.98–1.00 ms | 0.97–1.02 ms | 0.95–0.96 ms |
| 0.1 | 2.12–2.24 ms | 2.09–2.14 ms | 2.10–2.13 ms | 2.10–2.11 ms |
| 0.3 | 2.28–2.43 ms | 2.23–2.33 ms | 2.22–2.28 ms | 2.29–2.30 ms |
| 1.0 | 1.03–1.10 ms | 1.03–1.05 ms | 1.00–1.02 ms | 1.00–1.03 ms |

### Arrowheads far out and the unclipped stroke loop

Two per-frame costs left after [Strokes](#strokes), removed with no change in output:

- **The arrowhead decision.** Every frame asked every connector's target whether it would be
  drawn larger than a point, so far zoomed out (every item a point, no arrowheads) a frame looked
  at all 5,371 targets. A source may now offer `ConnectorSource::target_extent`: a width and a
  height at least as large as every target's. An item's level only rises with its size at a zoom
  that is not negative, so when a target that large is a point, every target is, and the plane
  decides there are no arrowheads without asking for any target; otherwise it asks as before (the
  first target larger than a point decides). `ArrangedPlane` works the extent out when it is made
  and its `connector_source` offers it; its routes are read-only (`ArrangedPlane::routes`), so the
  extent cannot go stale under a replaced route. The default offers none, so other sources behave
  as before
  (`a_source_offering_its_target_extent_is_asked_for_no_target_when_every_item_is_a_point`: frames
  equal with and without it at four zooms, no target asked at 0.02 and 0.05).
- **The unclipped stroke loop.** A sample's parameter was `(t1 - t0).mul_add(s / steps, t0)`.
  For every segment not cut by parametric clipping `(t0, t1)` is `(0, 1)`, where that is
  `1.0 * q + 0.0`, exactly `q`; that case now samples `s / steps` without the multiply-add. A
  reciprocal of `steps` with a correction step (exact for these quotients) was tried and was
  slower than the division, so it is not used.

`plane_bench` (source path, medians and fastest of 60 frames, master and this change alternating
three times on a loaded machine; frame digests, allocations and bytes identical at every zoom):

| Zoom | Master | After |
| --- | ---: | ---: |
| 0.01 (every item a point) | 1.549 / 1.219 / 1.451 ms (best 1.182 / 1.018 / 1.230) | 1.439 / 1.085 / 1.348 ms (best 1.058 / 0.972 / 1.020) |
| 0.1 | 3.259 / 2.455 / 3.195 ms | 3.003 / 2.410 / 2.925 ms |
| 0.3 | 3.753 / 2.599 / 3.423 ms | 3.584 / 2.881 / 3.241 ms |
| 1.0 | 1.512 / 1.219 / 1.691 ms | 1.256 / 1.299 / 1.491 ms |

At zoom 0.01 these rounds put the frames 7–11% faster, but a review's two further alternating
rounds measured source medians of 0.993 / 0.976 ms on master and 0.959 / 0.963 ms with the change:
a small gain, about 2–3%, inside this loaded machine's wall-clock noise. The other zooms, which
have arrowheads, are within the noise. `subcell::bench` (medians of 31 batches, three alternating rounds;
digests `eedf708ddfa9fe3a` and `2882fb771281d865` identical):

| Case | Before | After |
| --- | ---: | ---: |
| 60,000 lines, parametric clipping | 3.29 / 3.44 / 3.46 ms | 3.24 / 3.28 / 3.30 ms |
| 60,000 lines, snapped clipping | 3.31 / 3.49 / 3.40 ms | 3.30 / 3.39 / 3.40 ms |
| 6,000 S-curves | 1.12 / 1.22 / 1.20 ms | 1.12 / 1.11 / 1.12 ms |
| (reciprocal and correction, not shipped) | | 3.43–3.70, 3.47–3.81, 1.21–1.31 ms |

### Widened items and the pointer

The hovered card or pill widens to show its whole name, over its neighbours. Two gaps made bdag
work around the plane after adopting it, both closed:

- `PlanePaint::expanded` held one `ExpandedItem`, the widened item, so the selection (painted
  after every other item) lost the pointer where it is drawn over a widening: the controller
  tests expanded items before the index. It is now a list in paint order (`ItemHits::expanded`):
  every widened item, and every item drawn after one of the listed items over some of its cells,
  each with all the cells it was drawn over. Passed to `PlaneInputContext::expanded` as is, the
  last entry containing a cell (the one on top) wins.
- A widened pill registered its hit region over its box only (a card already covered its
  widened cells). Both now register over the cells drawn, widened ones included, so painting and
  interaction use one layout. This is the one deliberate difference from bdag's canvas at the
  drawing fixture's commit (bdag has since done the same): `plane_drawing_parity` maps a widened
  pill's region back to its box, and the two `plane_composed_paint` frame snapshots record the
  hovered pill's widened region. Cells are unchanged everywhere.

## F7: presenter capabilities

Until F7 every projected picture (`PaintCx::draw_picture_projected`, `draw_picture_resampled`,
`paint_projected` through a projection other than an integer translation) was resampled into
cells, whoever presented the frame. A GPU window or a browser can draw the same picture at pixel
resolution through the projection itself. F7 lets a presenter say so, explicitly, and carries
each projected picture to it as a native draw beside the cells. This section is the core: the
capability, the frame channel, the pixel fallback and a reference presenter. bterm's renderer
implements it ([bterm progress](#bterm-progress)); the web presenter implements it next, as
described under
[What bterm and the web presenter implement](#what-bterm-and-the-web-presenter-implement).

### Capabilities

`bmux_tui::native_picture::PictureCapabilities` is what a presenter can draw besides cells:

- `native: NativeProjections`: the projections it draws pictures through itself. `None` (cells
  only), `Affine` (uniform scales, sub-cell offsets, rotation, skew, flips, non-uniform scales:
  every class but projective) or `Projective` (every class).
- `pixel_fallback: bool`: for a projection beyond `native`, it rasterizes the picture to pixels
  itself and shows them (see [Pixel fallback](#pixel-fallback)).

`PictureCapabilities::CELLS_ONLY` (no native projections, no pixel fallback) is the default
everywhere, so a terminal keeps the cell resampler and nothing changes for it.
`PictureCapabilities::path(class)` decides each draw: an integer translation is always
`PicturePath::Cells` (the exact replay is already exact); a class within `native` is
`PicturePath::Native`; any other class is `PicturePath::Pixels` with the pixel fallback and
`PicturePath::Cells` without. `intersect` combines a presenter's declaration with an
application's policy (a setting that turns native pictures off is `intersect(CELLS_ONLY)`).

Negotiation is explicit, never sniffed from a terminal, an environment or a renderer type:

- A presenter declares its capabilities: `bmux_tui_runtime::Presenter::picture_capabilities()`,
  which defaults to `CELLS_ONLY`. Every terminal presenter keeps the default (ANSI output cannot
  draw a picture natively); `HeadlessPresenter::with_picture_capabilities` declares any set, for
  tests; wrappers (`PointerContextPresenter`) forward the inner presenter's.
- Whoever prepares the presenter's frames hands the declaration to the frame authority:
  `PresentationState::set_picture_capabilities(capabilities)`, per presentation, before preparing
  frames for that presenter. Each presenter that declares more than `CELLS_ONLY` owns this step
  for its own frame authority (bterm's window, the web host's local surface); the terminal
  authorities (`bmux_tui::Terminal`, the presenter runtime's engine) prepare for terminal
  presenters and keep `CELLS_ONLY`, so they never read the declaration. Changing it makes the
  next frame full and drops the state's picture cache. The capabilities are part of a picture's
  environment (a picture recorded for a cell presenter holds no native draws), so they are part
  of the cache's key: a cache lent to frames with different capabilities never replays one's
  pictures into the other, and dropping it only frees memory.
- Paints read the result through `PaintCx::picture_capabilities()` (a plane may pick a detail
  level by it); a recording (`PaintCx::picture_recording`) carries it as it carries the clock and
  inherited style.
- Remote presentation is cells only unless a transport negotiates native pictures: a native draw
  holds an in-process `Picture` (shared tables, image payloads, link registrations), which a wire
  format must re-encode. A transport that gains native pictures negotiates them as a capability in
  its handshake (absent means `CELLS_ONLY`), keeping older peers on cells, as AGENTS.md requires
  of protocol versions. The web host does (see [The web presenter](#the-web-presenter)), and so
  do plugin presentation streams, the CLI's browser attach and the observer stream (see
  [Pictures across process boundaries](#pictures-across-process-boundaries)).

### The native draw channel

When the frame's capabilities give a draw `Native` or `Pixels`, the draw does everything it did
before (the resampler writes the cells and every metadata channel, so the cell grid holds the
resampled *fallback*) and then stages one `NativePicture` on the frame.
`PreparedPresentation::native_pictures()` lists them in paint order;
`Frame::native_pictures()` lists them while a frame is staged. Each carries:

- `picture()`: the recording, complete and in local coordinates (`Picture::buffer` and
  `Picture::coverage_at` give its cells and how each covers what is under it);
- `mapping()`: the `PictureMapping` of the draw (`terminal_projection()` from the picture's local
  cells to frame cells, `visible()` the frame cells it may cover, the clip included);
- `path()`: `Native` or `Pixels`;
- `image_boundary()`: how many of the frame's image contributions came before it: images before
  it are below it, later ones above;
- `hidden()`: frame cells of `visible()` where the draw must not show, as row runs: cells the
  fallback did not replace outright (where the picture is transparent, draws over or restyles,
  the cells under it show, so their value depends on the frame), cells that no longer hold the
  fallback the draw wrote when the frame is prepared (something painted over them later: a
  label, a selection highlight, a later picture, an overlay), and cells a later occlusion
  covers;
- `shows(cell)`: whether the native draw shows at a frame cell (visible, not hidden);
- `underlays()` and `under_cell(cell)`: shown edge cells and the cells under the picture there
  (see **Edges** below).

**Layering.** A presenter draws the cell grid as it always does, then each native picture in
order: the picture's cells rendered at its own resolution, through `terminal_projection()` scaled
by its cell size, clipped to `visible()` minus `hidden()`: the draw *owns* the cells its fallback
replaced outright and still holds, and everywhere else the cells show. Transparent picture cells
draw nothing either way. Images keep their own `z` relative to the cells; a native picture sits
above the images before its `image_boundary()` and below the later ones.

**Edges.** Along a draw's edges the picture covers cells only in part (a cell whose corners and
centre land partly on the picture's opaque cells and partly off them). The presenter clips the
picture there at pixel precision (it draws nothing off the picture, and may antialias the edge)
and shows what lies under the picture beside it, so no cell-aligned staircase of fallback shows:

- an edge cell the fallback replaced is shown, and `underlays()` lists it with `under_cell(cell)`,
  the frame cell it replaced; the presenter draws that cell (in place of the fallback) under the
  picture;
- an edge cell the fallback left alone is shown when it still holds the cell that was under the
  draw (nothing painted over it since): the frame's cell is already what lies under the picture.

The cells under a draw are captured when it is resampled, before its fallback replaces them, by
a recorded `NativeUnder` operation that a replay issues before the cells it precedes. The cells
path captures every draw's cells before it copies any of the picture's own, so it is taken only
when that is the same capture: a picture whose draw lies over cells it wrote itself before the
draw (a backdrop it filled, or an earlier draw's fallback) replays through its operations
wherever native draws are presented (a cached component of that shape is painted again). Either
way a replay captures what lies under each draw in the replaying frame and stages the same draw
as a paint. A frame for a cell presenter captures nothing. An edge cell whose
fallback or under cell is part of a wide glyph keeps its fallback beside the picture.

**Damage.** Native draws live for one frame, like `ImageLifecycle::Frame` images: every prepared
frame lists every native draw it shows. A frame prepared while the committed frame holds native
draws is prepared full (as with local grid fragments), so a regional frame never leaves a stale
draw. Presenters compare draws with `NativePicture::same_draw` (the same recording, mapping, path
and hidden cells) and redraw `visible()` of the old and new draw where they differ; a texture of a
picture is reusable while `NativePicture::same_picture` holds (`Picture::same_paint` of the two
recordings; a pan changes only the mapping).

**Occlusion.** `hidden()` covers both the cells painted over after the draw and later
occlusions (`PaintCx::occlude`, which overlays use), so a native presenter never draws a picture
over content the frame put on top of it. A cell painted over with exactly the fallback's content
is indistinguishable in the cells, and may show either.

**Interaction.** The cell grid stays the one authority. Hit regions, focus geometry, semantics,
selection scopes and fragments, the cursor and links come from the resampler exactly as for a
cell presenter, so routing, focus and selection are identical whoever presents. A presenter that
knows a pointer's pixel position may refine it inside a draw with
`mapping().local_point([x / cell_width, y / cell_height])`, which is the inverse the cell routing
samples (`PictureMapping::to_local` at the cell centre); events still carry cells. Selection
highlights painted over a native draw hide it at their cells (they are cells painted after it),
so the selection shows at cell resolution over the picture.

**Recording and replay.** Staging is a recorded metadata operation holding the picture, its
projection relative to the painting context and the fallback cells with the ones it owns (in
local coordinates), so a
replayed picture, through either replay path or from the picture cache, stages the same draw
under the replaying frame's capabilities (a cell frame drops it: the cells already hold the
fallback). Its hidden cells are computed from the fallback when the frame is prepared, after
every later paint, so a replay is indistinguishable from the paint. Only cells replaced outright
are owned because only they are the same over any background: a drawn-over or restyled cell
recorded over a blank scratch frame differs from the same cell replayed over a painted one, and
comparing it would hide a replayed draw where the direct paint shows it. A native draw inside a
picture that is itself resampled is flattened: the outer draw (native or not) shows the inner
draw's fallback cells.

**Cost for cell presenters.** Nothing: a cell-only frame tests one capability byte per projected
draw and stages nothing. A frame being painted holds the capabilities and an empty vector, the
presentation state the capabilities and a flag; a prepared presentation keeps its size (its
native draws are one optional pointer, and its occluded regions became a boxed slice to make
room), so the frames an observer is handed allocate exactly the bytes they did. Every frame
snapshot, picture replay check, parity fixture and resampler golden frame is unchanged, and the
pipeline and components benchmarks of `scripts/perf-render.py` pass against the committed
macOS baselines (allocations and bytes identical, instructions within the gate); a first
version holding the draws in a plain vector grew each observed frame by 24 bytes and failed it.

### Pixel fallback

A presenter that cannot draw some class itself (a quad pipeline without perspective, a canvas
without 3D transforms) can still show it at pixel resolution: `PicturePath::Pixels` asks it to
rasterize the picture and warp it. The pieces are public so each presenter can use its own glyph
renderer for the first step:

- `PictureRasterizer::rasterize(picture, metrics) -> PixelImage`: the picture's cells at its
  natural size, `metrics.cell_width` by `metrics.cell_height` pixels per cell, RGBA with
  transparent pixels where the picture is transparent. `ReferenceRasterizer` is a deterministic
  implementation (cell backgrounds, and foreground ink as a centred block for any visible glyph);
  real presenters render glyphs with their font pipeline.
- `warp_picture(texture, draw, metrics) -> PixelImage`: the texture drawn through the draw's
  projection into an image covering `visible()` in frame pixels: each pixel centre maps back
  through `local_point` and takes the nearest texel; pixels behind a projective horizon, outside
  the picture, or in `hidden()` cells are transparent. The presenter shows the result as an image
  over `visible()`, layered as above.

### The reference presenter

`bmux_tui::native_picture::ReferencePresenter` presents a `PreparedPresentation` to pixels with
declared capabilities: the cell grid by the reference rasterizer's rules, then each native draw
(`Native` through the same warp, standing in for a GPU quad; `Pixels` through rasterize and
warp), honouring `hidden()` and the image boundary. It also reports, per frame cell, which source
shows at its centre (`cell`, `native` or `pixels`). `snapshot::native_presentation_snapshot`
serializes the draws (projection class and matrix, the picture's bounds and a digest of its
cells, visible cells, path, image boundary, hidden runs), the provenance map and a digest of the
pixels. The native picture tests (`packages/tui/src/native_picture/tests.rs`, snapshots in
`packages/tui/tests/native_snapshots/`) snapshot new scenes through it: a card drawn scaled,
rotated and in perspective under each capability set (cells only, affine, affine with the pixel
fallback, projective), the card covered by a later label and by an overlay's occlusion, and a
regional frame after a native one. They also check that the cells and every metadata channel
are the cell presenter's under every capability set, that integer translations are never
native, that replays through both paths and components drawn from the picture cache stage the
same draws as a paint, that changing capabilities repaints in full, and that the rasterizer
follows the coverage. `bmux_tui_runtime` tests the declaration and its forwarding end to end.
Every existing snapshot is unchanged.

### F7 API changes

- Added: `bmux_tui::native_picture` (`PictureCapabilities`, `NativeProjections`, `PicturePath`,
  `NativePicture`, `PixelMetrics`, `PixelImage`, `PictureRasterizer`, `ReferenceRasterizer`,
  `warp_picture`, `ReferencePresenter`, `ReferenceFrame`, `Provenance`);
  `PresentationState::{set_picture_capabilities, picture_capabilities}`;
  `PreparedPresentation::native_pictures`; `Frame::{set_picture_capabilities,
  picture_capabilities, native_pictures}`; `PaintCx::picture_capabilities`;
  `PictureRecording::picture_capabilities`; `Picture::coverage_at` and `PictureCellCoverage`;
  `snapshot::native_presentation_snapshot`; `bmux_tui_runtime::Presenter::picture_capabilities`
  (defaulting to cells only) and `HeadlessPresenter::with_picture_capabilities`;
  `NativePicture::{underlays, under_cell}` (edges, added later).
- Changed: `PaintCx::picture_recording` carries the context's picture capabilities; frame
  snapshots gain a `[native-pictures]` section when a frame stages native draws.

### What bterm and the web presenter implement

**bterm (`bterm_native_renderer`).** Declare `NativeProjections::Projective` (wgpu draws
homographies) and pass it to the window's `PresentationState`. For each native picture:

- Render the picture's cell grid into an offscreen texture with the existing glyph and
  background pipelines at the window's cell metrics (one texture per recording that
  `NativePicture::same_picture` matches, kept in an LRU bounded like the raster cache).
- Draw one textured quad whose four corners are the picture bounds' corners through
  `terminal_projection()` times the cell size. For projective draws, emit clip-space positions
  with `w` from the homography so the GPU interpolates texture coordinates perspective-correct.
- Clip with a scissor to `visible()` and a stencil (or discard mask) of the `hidden()` runs;
  order the quad between the image layers by `image_boundary()`.
- Damage: `same_draw` against the previous frame's draws; changed draws damage `visible()`.

**Web (`bmux_web_renderer`, local surfaces).** Landed, remote viewers included; see
[The web presenter](#the-web-presenter) for what was built. The plan was: declare
`NativeProjections::Projective` (CSS `matrix3d` carries a homography) for `LocalSurface`, which
presents in-process frames; remote viewers stay cells only until the wire format negotiates
native draws. For each native picture:

- Paint the picture's cells to an offscreen canvas with the existing cell painter (cached per
  recording that `NativePicture::same_picture` matches).
- Show it as a positioned canvas element with `transform: matrix3d(...)` built from
  `terminal_projection()` (the 3x3 homography embedded in a 4x4, scaled by the cell size) and
  `transform-origin: 0 0`, inside a container clipped to `visible()` with a `clip-path` that
  excludes the `hidden()` runs; stack it with images by `image_boundary()`.
- Browsers without 3D transforms use `pixel_fallback` instead: rasterize, `warp_picture`, and
  draw the result as an image.
- Hit testing stays the compositor's: pointer events are mapped to cells as before.

### bterm progress

bterm's renderer is done. What landed, against the list above:

- **Declaration.** `bterm_native_renderer::PICTURE_CAPABILITIES` (also
  `NativeRenderer::picture_capabilities()`) is `NativeProjections::Projective` without the
  pixel fallback. bterm hands it to its frame authority, the attachment it hosts, with
  `NativeAttachHost::set_picture_capabilities` before starting it; the attachment's observer
  publisher carries it (`AttachObserverPublisher::set_picture_capabilities`) and the attach view
  applies it to its `PresentationState` whenever it installs the observer or replaces the state
  for a new viewport (`AttachViewState::apply_observer_picture_capabilities`). Observers that
  never declare (the browser and broadcast paths, remote viewers) keep `CELLS_ONLY`. bterm does
  not use `bmux_tui_runtime::Presenter`, so it declares through the renderer constant rather
  than `Presenter::picture_capabilities()`; frame authorities built on that runtime still apply
  their presenter's declaration themselves.
- **Texture.** Each picture's cells are rendered into an offscreen texture of the window's
  format with the renderer's own glyph rasters, atlas and quads (an offscreen pass in the same
  submission, before the scene), at the window's cell metrics: replaced cells draw background
  and glyph, drawn-over cells the glyph, the rest stay transparent. Textures live in an LRU keyed
  by `NativePicture::same_picture` and the cell metrics, bounded to 32 textures and 64 MiB
  (32 MiB and 4096 pixels a side each, mip chains counted); a texture a frame draws is never evicted during it, a
  failed frame's new textures are dropped, and a font or DPI change drops them all.
- **Quad.** One homography per draw. Instead of emitting the projected quad with clip-space
  `w`, the geometry is the draw's shown cells (`visible()` minus `hidden()` as row runs, minus
  retained local grids), clipped on the CPU exactly like every other quad, and the fragment
  shader maps each pixel centre back through the inverse projection (frame pixel to texture
  coordinate, `native::uv_map`), so sampling is perspective correct per pixel and the hidden
  cells need neither a stencil nor a scissor (which could not follow fractional cell edges).
  Pixels behind a horizon or outside the picture are discarded and the fallback cell shows.
  Root images are drawn around the quad by `image_boundary()`.
- **Damage.** `NativePicture::same_draw` against the committed frame's draws; a changed, moved,
  removed or added draw damages the visible cells of both, and other damage inside a draw
  redraws it clipped to that damage.
- **Cells-only path.** A frame without native draws records no segment, so it issues the same
  single atlas draw over the same vertices as before; the picture pipeline is created on first
  use.
- **Tests.** `src/native_tests.rs` checks the homography against `PictureMapping::local_point`
  at pixel centres for scale, rotation and perspective (within a hundredth of a texel), the
  horizon side and mirrored projections, the shown runs against `NativePicture::shows`, local
  grid exclusion, image layering, damage and the texture LRU. `src/gpu.rs` validates both shaders
  with naga and draws a perspective homography on a real adapter without a window, per pixel.
  `src/native_render_tests.rs` runs the whole renderer offscreen: the native frame differs from
  the cells-only frame only inside the draw's visible cells, incremental output after native
  draws (and after returning to cells) equals a full rebuild
  (`verify_retained_output`), a pan reuses the texture, images layer by the boundary, and a
  label painted over the draw shows the cell grid. Adapter-backed tests skip with a note where
  no adapter exists. `bmux_cli` tests that the declaration reaches the attach view's frame
  authority and survives a viewport change.
- **Demo.** `cargo run --release -p bterm_native_renderer --example native_picture_showcase`
  presents the resample showcase's scene (a live table, code, chart or text) in a bterm window,
  spinning in perspective, with `n` switching between native drawing and the resampler.

Later additions:

- **Edges.** The root cells under each draw's `underlays()` are drawn before the picture, and the
  picture shader covers the pixels its edge crosses by their distance inside it (from the
  derivatives of the homography), so a rotated or perspective edge is antialiased over what lies
  under the picture. `rotated_edges_show_the_picture_and_what_lies_under_it` renders a rotated
  card offscreen: every pixel more than 0.3 cells outside it equals the frame without the draw,
  and every pixel more than 0.3 cells inside shows the card.
- **Minification.** Picture textures carry a mip chain, box-filtered level by level (2x2 texel
  loads, so odd sizes never degrade to point samples) after the texture is rendered, and are
  sampled trilinearly and anisotropically (16x) with the homography's derivatives. Textures are
  premultiplied and blended so. `minified_pictures_are_filtered_through_their_mips`: one-cell
  stripes shrunk to a sixteenth show greys of 165 to 207 (the box filter's 40% to 60%), where
  sampling without mips showed black or white.
- **Magnification.** A draw that magnifies its picture past 1.25 cells per cell (the largest
  column of the projection's Jacobian over the visible part of the picture) renders its texture
  at the next power of two over the cell size, up to four, with glyphs rasterized at that size,
  and at a lower power while the texture would exceed the existing bounds (4096 pixels a side,
  32 MiB); textures of each scale share the LRU and its 64 MiB.

Open items: a native draw inside a resampled picture is flattened, and a picture painted by
another process (see [Pictures across process boundaries](#pictures-across-process-boundaries))
carries no underlays, so its edge cells show its fallback.

#### bterm measurements

`native_picture_showcase --measure` (release, macOS, Apple silicon, a 78x43-cell window at
scale 2), medians of 60 frames after 10 warmup frames. `paint` is painting, recording and
resampling the live component (the fallback is resampled either way); `render` is the
renderer's CPU work and GPU wait, excluding surface acquisition and the present call (which
wait for the display). In steady state the texture is reused every frame (the component is
re-recorded each frame, but as the same paint).

| Projection | Mode | paint (ms) | render (ms) | frame (ms) |
| --- | --- | ---: | ---: | ---: |
| scale 1.56 | native | 0.165 | 0.848 | 1.014 |
| scale 1.56 | resampled | 0.156 | 0.963 | 1.120 |
| rotate 30 degrees | native | 0.183 | 0.939 | 1.123 |
| rotate 30 degrees | resampled | 0.179 | 0.976 | 1.155 |
| perspective | native | 0.250 | 0.944 | 1.194 |
| perspective | resampled | 0.261 | 0.987 | 1.247 |
| perspective, rotate 30 degrees | native | 0.305 | 1.026 | 1.331 |
| perspective, rotate 30 degrees | resampled | 0.303 | 1.036 | 1.340 |

Drawing natively costs nothing measurable over resampling: the paint is the same (the
fallback is resampled either way), and the renderer adds one textured run per shown row over
the fallback cells, which it draws as before. The differences are run-to-run noise: a second
run measured native frames between 0.05 ms faster and 0.06 ms slower than resampled ones. `texture_renders` (in the CSV) was 0 over every measured native
case: the texture was rendered once, in warmup, and reused while the projection changed.

After the edge, mipmap and magnification work, the same measurement (Apple M5 Pro shared with
other builds, load average 28 to 40), the binaries built before and after it run alternately,
two runs each, native frames in ms (paint, render, frame):

| Projection | Before | After |
| --- | ---: | ---: |
| scale 1.56 (texture now at 2x) | 0.174–0.179, 0.914–0.993, 1.094–1.166 | 0.194–0.197, 0.965–0.972, 1.163–1.165 |
| rotate 30 degrees | 0.191–0.201, 0.981–1.021, 1.172–1.222 | 0.212–0.214, 1.009–1.014, 1.224–1.226 |
| perspective | 0.258–0.268, 0.970–1.020, 1.227–1.288 | 0.278–0.281, 0.994–1.008, 1.272–1.289 |
| perspective, rotate 30 degrees | 0.300–0.308, 1.006–1.013, 1.306–1.321 | 0.334–0.356, 0.990–1.024, 1.324–1.380 |

Rendering is unchanged within noise (the mip chain and the scaled texture are built once, in
warmup, and reused; `texture_renders` stayed 0). Painting costs 0.01 to 0.05 ms more for a
native draw: capturing the cells under it and finding its edge cells when the frame is prepared
(four corner and one centre sample per visible cell). Resampled frames are unchanged.

### The web presenter

Done: the browser draws native pictures, for local surfaces and for remote viewers of the web
host, which negotiate them explicitly per viewer.

**Declaration.** `CanvasRenderer` declares `NativeProjections::Projective` where the browser
supports CSS `matrix3d` and `clip-path: path()` (`CSS.supports`), cells only otherwise, and
reports it as a token (`picture_capabilities()`: `none`, `affine` or `projective`, with
`-pixels` for the pixel fallback; `bmux_web_renderer::native::{capabilities_token,
parse_capabilities_token}`). `LocalSurface::present_canvas` hands the renderer's declaration to
its `PresentationState`; `LocalSurface::set_picture_capabilities` declares another presenter's.

**Negotiation (web host).** `/view` advertises `presentation_versions: [1, 2, 3]`. A viewer
that draws pictures subscribes with `GET /presentation?version=2&pictures=<token>` (or
`version=3`, below); version 1 is unchanged and rejects a declaration. The host keeps the union of the declarations seen in the
last 60 seconds (six slots, no viewer identity) as its demand: `ViewControl::picture_demand`,
`ViewControl::picture_capabilities` and `BrowserPublisher::picture_capabilities`, which the
frame authority feeding the host applies with `PresentationState::set_picture_capabilities`
before each frame (`bmux_web_host::pictures`). The host feeds every viewer from one frame
authority, so frames are prepared for the union; each viewer receives the representation it
subscribed to and draws the draws it declared, leaving the others to their fallback cells.

**Wire.** `BMWP\x06` (`bmux_web_renderer::PICTURE_WIRE_VERSION`) is the `\x05` frame followed by
a native section: picture encodings (the cells as the frame's row spans with their own style and
glyph tables, and the runs of cells that draw, opaque or glyph only), each identified by the
SHA-256 of its encoding; the draws in paint order (picture digest, the 3x3 matrix of
`terminal_projection()`, path, visible cells, hidden row runs); and, per image placement, how many
draws lie below it (from `image_boundary()` and the paint order of the image contributions). A
delta carries only pictures its base's draws do not hold, and omits draws and layers that did not
change, so an unchanged picture is identified, never resent, while it stays drawn; a pan sends a
new matrix only. Bounds: 64 draws, 65,536 cells per picture and 262,144 per frame, 16,384 hidden
runs; a draw over them is left to its fallback cells. `BrowserFrame::native_pictures` and
`image_layers` hold the decoded draws; JSON and the positional metadata never carry them.
`BrowserPublisher` publishes version 2 beside version 1 (full and exact-predecessor delta) only
for frames with draws; version-2 viewers otherwise receive the version-1 bytes, which carry none.

**Compatibility.** An old viewer requests version 1 and receives the `\x05` bytes, which are
byte-for-byte the encoding of the same frame prepared for cells (`native_wire.rs` checks it); the
cells hold every draw's fallback. A new viewer reads `presentation_versions` and stays on version
1 with a host that offers only it. A version-5-only decoder rejects `\x06` as a version, and the
host never sends it to one. Changing version repairs with a full snapshot.

**Drawing.** The Canvas keeps drawing the cells (and the images below every draw) as before.
Each draw the renderer can draw becomes an element in a layer over the Canvas: a texture of the
picture's drawing cells painted by the same cell painter at the current cell metrics (cached by
picture identity within 128 MiB, least recently used first out), placed with
`transform: matrix3d(...)` (the homography from texture pixels to Canvas pixels,
`BrowserNativeDraw::css_matrix3d`) and clipped with `clip-path: path(...)` to the cells it shows
(`visible()` minus `hidden()`, merged into rectangles; `clip_path_data`). Images above a draw
are drawn as their own elements over it, by paint order. The elements are kept across frames:
a pan only updates a draw's `transform` and `clip-path`, its texture is copied again only when
its picture or the metrics change, and the image elements are rebuilt only when the images
above draws change. One frame's draw elements (textures and underlay canvases) hold at most
256 MiB; draws beyond that show their fallback cells, and an underlay beyond it is left out. Textures are prepared before the Canvas commit and the elements updated after
it; `sync_layers()` re-places the layer when the Canvas's (fractional) CSS box changes. A draw
whose corners lie on or behind the projective horizon cannot be a CSS transform and is left to
its fallback cells. `packages/web-renderer/src/layer.rs` decides all of this without a DOM.

**Input.** The layer has `pointer-events: none`: pointer input reaches the Canvas and resolves
through the cell hit regions of the fallback, exactly as for a cells-only viewer.

**Edges, cursor and placement.** The draw's clip-path covers its shown edge cells and its
texture is transparent off the picture, so the Canvas shows beside the picture's edge. Frames
presented in process (local surfaces) carry each draw's underlays
(`BrowserNativeDraw::underlays`, `under`): the draw's element holds a canvas of those cells under
the picture, repainted only when they change. The cursor is drawn above the layer where a shown
draw covers its cell (`LayerPlan::cursor`). The layer is placed with `getBoundingClientRect`
against the Canvas's offset parent, so a Canvas at a fractional position no longer leaves it up
to a pixel off (`offsetLeft`/`offsetTop` round).

**Edges on the wire.** The picture wire `BMWP\x06` is frozen and does not carry underlays
(`BrowserFrame::without_native_underlays` is a frame as it does). `BMWP\x07`
(`EDGE_WIRE_VERSION`, `encode_edge_binary` and its delta and separate-resource variants) is the
version-6 message followed by each draw's edge cells: its underlay row runs and the cells under
the picture there, as row spans over its visible cells with their own style and glyph tables
(retained, blank, off the runs). A delta that omits the draws omits their edges with them, so
the base's edges stay. The host publishes it as presentation version 3 beside versions 1 and 2
(`SnapshotPublisher::publish_edge_representations`); the browser subscribes with version 3 when
`/view` lists it, version 2 when only that is listed. Versions 1 and 2 and their bytes are
unchanged, so an old viewer keeps what it had. `native_wire.rs` checks that a version-7 viewer
decodes exactly the frame a local surface presents, underlays included.

**Not done.** The browser has no pixel fallback (`warp_picture` into an image): it declares
projective or nothing, which covers every browser with CSS 3D transforms. A native draw inside
a resampled picture is flattened. Live relay viewers stay on cells; browser viewers of an attach
negotiate as above (see [Pictures across process boundaries](#pictures-across-process-boundaries)).

**Tests.** `packages/web-renderer/src/native.rs` (tokens, picture runs and identity, draws match
the core's `shows`, clip rectangles cover exactly the shown cells, the `matrix3d` maps texture
corners through the projection for scale, rotation and perspective, horizon and invalid draws),
`packages/web-renderer/tests/native_wire.rs` (version 5 unchanged for cells-only viewers,
version 6 round trips, deltas reuse pictures by identity and omit unchanged draws, a full
snapshot decodes over a committed base that holds the same picture, tampering fails closed),
`packages/web-renderer/src/layer.rs` (draws and images interleave by paint order, a pan updates
only the placement, textures stay within their byte budget, image changes repaint the Canvas
fully), `packages/web-host/src/pictures.rs` (tokens agree with the renderer's, demand is
the union of recent declarations), `presentation_tests.rs` (the publisher hands the demand to
the frame authority, version 1 stays cells only, a pan's version-2 delta reuses the picture, a
viewer that skipped a revision decodes the full snapshot over its committed frame) and
the TCP acceptance test `negotiated_native_pictures_reach_only_version_two_viewers`; the
bootstrap source guard checks the viewer's negotiation.

**Demo.** A card drawn through an animated scale, rotation and perspective over a field of
cells, served by the web host:

```sh
nix develop -c bash scripts/build-web-renderer.sh
nix develop -c cargo run -p bmux_web_host --features presentation --example native-pictures
```

Open the printed URL (port 8080; arguments: the asset directory and the port). The example logs
the capabilities viewers declared; a browser shows the card at pixel resolution, and
`curl 'http://127.0.0.1:8080/presentation?version=1'` still receives the cells-only bytes.

## Pictures across process boundaries

F7 gave every in-process frame authority native pictures, and the web host carries them to
browsers. Content painted anywhere else still reached its presenter as cells: a process plugin
(or any host-side painter) that draws a projected picture in its UI publishes the resampled
fallback as text runs, so even bterm shows the fallback; and the attach observer, the CLI's
browser attach and the private observer stream (`BMAO`) prepared their frames cells only. This
section carries pictures across those boundaries, explicitly negotiated at each, without
changing a byte for a peer that does not ask.

### What crosses: cells stay, the picture rides beside them

A plugin UI's publication is shared: one presentation stream reaches every attach client of the
server, terminals and bterm alike, old and new. So the cells a terminal needs must be in it
whoever else follows it, and they already are: the fallback the producer's resampler wrote,
lowered to text runs exactly as before. What is new is a *picture draw* beside them, a keyed
scene item (`RenderLayerItem::Picture`, `bmux_presentation_scene::picture::PictureDraw`) placed
after the cells it draws over:

- **`id`**: the picture's content identity, the SHA-256 of its canonical cell encoding.
- **`picture`**: the cells, carried once (`ScenePicture`: bounds and, per cell, symbol, style
  and how it covers what is under it: transparent, opaque, drawn over or restyled; a blend is
  sent as opaque, as the resampler treats it). A stream sends them with the first draw of an
  identity and in every snapshot; later draws of the same identity carry only `id`.
- **`matrix`**: the 3x3 projection from the picture's local cells to surface cells (the
  `terminal_projection()` of the producer's draw), as exact `f64` bits.
- **`shown`**: the surface cells where the draw shows in the producer's frame (`visible()` minus
  `hidden()`), as row runs: the cells its fallback replaced outright and nothing painted over
  later.

The item's key and `z` order it among the surface's items, and the surface's clip clips it, as
for every item. Hit regions, focus, selection and semantics stay those of the cells.

The attach client paints the cells as it always has, then, at the draw's place in paint order,
calls `PaintCx::stage_picture_over_cells(picture, projection, shown)`. Under a cells-only frame
that returns at once (one capability test, no decoding): a terminal shows byte for byte what it
showed before, because its cells are exactly the bytes it received before. Under a frame
prepared for a native presenter (bterm), it stages a native draw whose fallback is the cells
already in the frame and which owns the `shown` cells, so the draw's hidden cells are resolved
at prepare time exactly as for an in-process draw: anything the client paints over them later
(another surface, an overlay, a selection) hides it there. The picture itself is rebuilt in the
client by recording a paint of the transported cells (replace for opaque, draw over, restyle),
once per payload, and kept on that payload; it is a decoded transport payload, not a cache of
any paint the client does, and is disposable like every picture.

Why not resample in the client instead of sending the fallback: old peers and terminals need the
cells in the shared stream anyway, and a picture resampled over the client's background is not
the producer's fallback where the picture is transparent, drawn over or restyled (and text runs
paint with terminal semantics, not overlay semantics), so cells would differ. Sending both keeps
terminals exact by construction and costs the picture's cells once per identity.

### Negotiation

Each transport declares the capability in its own handshake; absent means cells only, with
today's bytes.

- **Presentation streams** (`StreamedUi`). An attach client's resync request on
  `<stream>/resync` (its hello: sent on joining and after any gap) now carries a
  `PresentationStreamHello` (version 2 and the picture capabilities its presenter declared). An
  empty request is a version 1 client, which cannot decode picture items. The producer answers
  `StreamedUi::resync(payload)` with a snapshot and emits picture draws only while a hello
  declared native projections and no version 1 hello was ever seen (an old client pins the
  stream to cells until the plugin restarts: the stream is shared, and nothing tells the
  producer when that client leaves). Version 2 clients whose presenters draw only cells receive
  the draws too and skip them (their frames stage nothing). A client sends its hello again,
  with every stream's resync request, whenever what its presenter draws changes
  (`published_streams::StreamHellos`), so a browser viewer joining an attach that began with
  none gets the stream's pictures from the next snapshot. An old client cannot decode a frame with picture items and
  skips it as malformed; its own hello pins the stream to cells, and the snapshot answering it
  holds none. Plugins that answer resyncs with `snapshot()` keep version 1.
- **Retained presentation state** (`PublishedUi`, a JSON state channel) has no handshake and
  keeps only the latest value for every client: it stays cells only. A UI that wants native
  pictures out of process publishes a stream.
- **Described UIs** (other languages) describe elements, not paints: they have no projected
  pictures to carry and stay cells only.
- **In-process UIs** (`MountedUi`) cross no boundary; `UiRuntime::set_picture_capabilities`
  lets their host opt in.
- **The attach observer.** `AttachObserverPublisher::set_picture_capabilities_source` gives a
  publisher a live declaration, read before each prepared frame (a change makes the next frame
  full). The CLI's browser attach (`runtime::web_attach`) sets it to the browser feed's demand
  (`ViewControl::picture_capabilities`, the union of what subscribed viewers declared, as the
  web host applies `BrowserPublisher::picture_capabilities()`), so a browser viewer of an attach
  receives native draws over `BMWP\x06` and every other viewer the version 1 bytes.
- **The private observer stream** (`BMAO`). Version 3 of the request may set flag bit 0
  (projective pictures); the response is `BMAO\x03` and records are `BMWP\x06` when a frame has
  draws, `\x05` otherwise. A version 2 request is answered exactly as before.

### Bounds and reuse

The producer enforces every bound; a receiver checks them and refuses a frame past one, which
a well-behaved producer never sends (a refused frame is refused for every client of the shared
stream, which would loop on resyncs).

- A picture holds at most 65,536 cells and a draw 16,384 shown runs (the web wire's bounds); a
  draw over them is left to its fallback cells (`picture_draw`).
- A surface carries at most 64 picture draws (`MAX_SURFACE_PICTURE_DRAWS`), and one publisher's
  surfaces together at most 128 distinct pictures holding at most 262,144 cells
  (`PictureBudget`). `UiRuntime` admits draws in paint order, the mount's surface first, and
  leaves the rest to their cells, which are painted either way. The surface registry checks
  the same budget per owner and keeps the pictures' cells apart from its byte budget, once per
  picture however many draws name it.
- A stream sends a picture's cells once per identity between snapshots and keeps at most 256
  identities holding 524,288 cells outstanding (`MAX_STREAM_PICTURES`,
  `MAX_STREAM_PICTURE_CELLS`, twice one publication's budget). Before passing either the
  producer sends a snapshot of what is shown, which fits with room to spare, and both ends
  start again from it. A client keeps the payloads of the identities sent since the last
  snapshot, and resyncs on a draw naming an identity it does not hold.
- Keyed diffing does the rest: an unchanged draw is not republished, and a pan republishes the
  draw's matrix and shown runs (and, as before, the fallback cells that moved), never its cells.

### What landed

- **Vocabulary.** `bmux_presentation_scene::picture` (`ScenePicture`, `PictureCell`,
  `PictureCover`, `PictureId`, `PictureDraw` and its bounds) and `RenderLayerItem::Picture`.
  A draw compares and hashes without its cells (its identity determines them), so a draw that
  names its picture equals the one that carried it. A receiver keeps what it decoded from a
  payload in the payload (`ScenePicture::decoded`, never encoded).
- **Core.** `PaintCx::stage_picture_over_cells`, recorded like every native draw.
- **Producers.** `ComponentViewport::paint_with_capabilities` returns the paint's native draws
  as picture draws in surface cells (`bmux_plugin::picture_draw::picture_draw`; a draw over the
  bounds, or showing nowhere in the viewport, is left to its cells). `bmux_plugin_ui` adds
  `Element::picture`, `ViewCx::pictures`, `UiRuntime::set_picture_capabilities` and
  `tui::component_for`, which places a component's draws after its cells (keys `~picture<n>`,
  after `paint` in key order, which is paint order). `tui::component` is unchanged.
- **Streams.** `PresentationStreamHello` (`bmux_plugin::surface`), `StreamedUi::resync` and
  `StreamedUi::picture_capabilities`; the attach client fills the hello in when it sends a
  presentation stream's resync request (`StreamHellos`, which asks every stream again when the
  view's capabilities change), and `StreamPictures` (in the client's `StreamFollower`)
  resolves draws by identity before a frame is applied, resyncing on an unknown identity or
  past the stream's bounds. `UiRuntime` admits draws within `PictureBudget`; `StreamedUi`
  snapshots before passing the stream's bounds.
- **Attach client.** Retained surfaces keep their draws (`RetainedSurface::pictures`, each with
  the number of ops before it); `queue_render_ops_with_pictures` stages them between their ops
  under a native frame. The attach view's terminal frames are prepared cells only, and the frame
  a native presenter (bterm) receives is prepared again from the shown cells
  (`observer::deliver_prepared`): that frame stages every retained draw over them, hidden where
  a later op of its surface or any surface stacked above it paints (a pane over the plugin's
  surface hides it there). Before this, nothing painted through the attach compositor could
  reach bterm as a native draw.
- **Observers.** `AttachObserverPublisher::set_picture_capabilities_source`, applied by
  `runtime::web_attach` with the browser feed's demand; the `BMAO` version 3 request
  (`FLAG_PICTURES`), `PICTURE_STREAM_MAGIC`, and `BMWP\x06` records for frames with draws.

**Tests.** `bmux_presentation_scene` (draw identity without cells, exact matrices and offsets,
validation of every bound, decoded values kept and not encoded); `bmux_tui` native picture
tests (a draw staged over received cells is the painted draw for scale, rotation and
perspective, a cells-only frame stages nothing, cells painted over a staged draw hide it);
`bmux_plugin::picture_draw` (cells and cover round trip, identity, a transported draw staged
over moved cells shows exactly where the painted one did, a cells-only frame does not decode,
oversized pictures stay cells); `bmux_plugin_ui` `picture_tests` (version 1 clients, a hello
declaring cells only and a malformed hello all receive byte-for-byte the bytes of a stream
without pictures; a picture client receives the same cells plus the draw; a pan names the
picture and moves the matrix; a version 1 client pins the stream to cells; snapshots carry
every picture; two components painting 80 pictures on one surface publish 64 beside the cells
a cells-only stream sends, and the registry takes them; changes that bring new pictures every
frame start again from a snapshot before a client would refuse one); `bmux_plugin`'s registry
(64 draws per surface, the owner's budget for snapshots and changes, a picture's cells counted
once); `bmux_cli` `picture_stream_tests` (a process-plugin-style `StreamedUi` painting
a projected card reaches a bterm-capability attach view as one native draw with the placed
projection, hidden under the pane above it, and a terminal attach view as the cells a version 1
stream gives it, before and after a pan; the pan reuses the picture; a frame that repaints
nothing keeps the draw; a live declaration reaches the frame authority; a presentation
stream's resync request carries the view's hello and any other request stays empty; a viewer
negotiating pictures after the attach began makes the view ask the stream again and then
receives the native draw; a follower resyncs on a draw naming an unknown picture and on a
snapshot holding more pictures than it keeps; a surface whose components paint 80 pictures is
applied by native and terminal views alike) and the observer
stream's negotiation and `BMWP\x06` records (full and delta over the written frame).

**Not done.** `PublishedUi` and described UIs stay cells only, as above. A stream's picture
demand is not withdrawn when the drawing client leaves (the stream keeps sending draws, each
picture's cells once). The CLI's browser attach applies a new viewer's demand from the next
frame the attach prepares: its own composition at once, a plugin stream's pictures from the
snapshot the stream answers the new hello with. The broadcast plugin's observer reader still
requests version 2. The producer encodes and hashes each drawn picture on every paint, a pan
included (nothing caches it by identity yet). A draw is hidden under the whole painted rectangle of each op above it, which is coarser than
the cells those ops change.

## F8: projective planes and a 3D world

F8 shows components on planes in perspective and places many of them in a small 3D world,
with pointer input routed back through each plane's inverse projection. Nothing below is new
mechanism in `bmux_tui`'s paint path: a surface is a picture (F3) of its component, recorded
through the picture cache (F4, as a source), drawn through a projective `Projection` (F2) by
the cell resampler (F5), or staged as a native draw where the presenter declared projective
pictures (F7). What F8 adds is the geometry that turns a camera and a placement into that
projection, the ordering and clipping of many surfaces, and input routing through them.

### F8 design

**Where it lives.** The feature `world` of `bmux_tui_components` (module `world`, depending on
`libm` like `plane`) holds the generic scene API; `bmux_tui` gains two small generic pieces
(`EventCx::with_mapping` and a public `PictureMapping` constructor, below). Nothing is named
after an application domain.

**Units and the camera.** World coordinates are right-handed `f64` (`Vec3`), `y` up. A
`Camera` is an eye, a target, an up vector, a vertical field of view (radians), and near and far
distances along the view direction. `Camera::new` and its builders keep values as given;
`Camera::sanitized` (which the lens and every layout use) clamps the field of view to
1°–170°, `near` to at least `1e-3` and `far` above `near`. An eye on its target (or a
non-finite eye or target) has no basis and nothing is drawn (every surface is reported culled);
an up vector parallel to the view, or within `1e-9` of it, falls back to the next world axis
(`y`, then `z`, then `x`). The lens maps
camera space to a viewport's cells: the principal point is the viewport's whole-cell centre
(`floor(width / 2), floor(height / 2)`), a world unit at depth `z` spans `fy / z` rows with
`fy = (height / 2) / tan(fov / 2)` (`libm::tan`), and `fx = fy · cell_aspect` columns, where
`cell_aspect` (default 2.0: a cell is twice as tall as it is wide) makes squares look square.

**Surfaces.** A `Surface` is a component (any `Component`, or a paint closure that is also told
its `SurfaceView`, for view-dependent detail) with a stable caller-owned `SurfaceId` (a `u64`, as
the plane's `ItemId`), a size in cells, and a `Placement`: its centre, its unit right and up
vectors, and the world width of one column (`column`; a row is `column · cell_aspect` tall, so a
surface is never distorted). Optional: a painter's `layer` (lower first; a floor under the
gallery), `two_sided` (default false: a surface seen from behind is culled, not drawn
mirrored), `interactive` (default true), the `fill` it is drawn over (default: blanks), and a
content revision for closures (as `ItemContent::revision`). `Placement` constructors build the
vectors from yaw, pitch and roll (`libm` sine and cosine) or from explicit vectors
(re-orthonormalized). Application state stays the caller's: a `World` is built each frame from
borrowed state, like `PlaneItems`; the only state that persists is the caller's camera and
`WorldInput`.

**One projection per surface.** A surface's local cell `(u, v)` is the world point
`P = corner + u · right · column − v · up · column · cell_aspect`. In camera space
`d = P − eye`, depth `z = forward · d`, and the viewport cell is
`(cx + fx · (right_c · d) / z, cy − fy · (up_c · d) / z)`. All three of `z·x`, `z·y` and `z` are
affine in `(u, v)`, so the map is exactly a homography `M`, built in homogeneous form with fused
multiply-adds. It becomes a `Projection` as follows:

- *Snapping.* Entries within `1e-9` of an exact form are snapped (a perspective row that
  changes `w` by less than `1e-9` across the surface to zero, near-zero shears to zero, equal
  diagonal scales to one value, a scale of one and whole translations to exact values), so a
  surface facing the camera head-on is an affine, uniform-scale or even integer-translate
  projection and takes the exact paths (a surface at scale one on whole cells is F3's exact
  replay: crisp text).
- *Pivot.* A projective `M` is normalised by its `w` at the surface's farthest corner (in whole
  cells, `Projection::child` with that pivot), never at its top-left corner, whose depth may be
  near zero when the surface crosses the camera plane; so the coefficients stay inside
  `ProjectionLimits::DEFAULT` for every surface in front of the near plane
  (`near_views_of_a_gallery_are_never_refused` sweeps a gallery and a floor over 24 yaws, 9
  pitches, 30 distances from 0.05 to about 10^4 and four fields of view: nothing is refused;
  pivoting at the top-left corner instead refuses some near views, and a refused surface is
  not drawn at all).
- *Refusal.* A surface seen exactly side-on (determinant under the budget) is reported as
  `Culled::Sideways`; any other refusal as `Culled::Refused(error)`. Nothing is ever divided by a
  `w` the budget does not bound, and no non-finite value reaches the resampler.

**Clipping.** Depth is affine in `(u, v)`, so each surface's depths are known exactly at its
corners:

- all corners nearer than `near`: `Culled::Behind`; all beyond `far`: `Culled::Beyond`; facing
  away and one-sided: `Culled::BackFace`;
- crossing the near or far plane: the cells drawn are restricted to those whose sample (the
  resampler's own: `PictureMapping::sample` at the cell centre) has a depth within
  `[near, far]`. On each viewport row these cells are one run (a line meets the slab between
  two planes in one interval), found by testing the cells of the row's projected span; runs of
  equal extent on consecutive rows merge into rectangles. The surface is drawn once per
  rectangle, clipped to it, so the near-plane line is cut exactly at cell centres, and samples
  behind the camera are refused by `Projection::unproject` as before.

A surface wholly inside `[near, far]` is drawn once, clipped to the viewport. Its "horizon"
(where `w` reaches zero) is then outside the surface: the resampler only ever evaluates points
in front.

**Painter's order.** Surfaces are drawn by `(layer, depth of the centre descending,
SurfaceId)` with `f64::total_cmp`, so ties break the same way on every run. Overlapping
surfaces resolve as painted: nearer surfaces are drawn later, over the farther ones.

**Semantic detail.** `SurfaceView::scale_at(local)` is the on-screen size of a local cell at a
local point (the square root of the projection's Jacobian determinant there, in cells per cell),
and `scale_range()` its extremes over the surface's corners. Closure content receives its
`SurfaceView` while it paints, so it can choose detail per region. The plane uses it through a
new hook, `Plane::detail_scale(&dyn Fn(&WorldRect) -> f64)`: each item's detail level is chosen
at `zoom · scale(item)` instead of `zoom`, so on a tilted floor near items are live or reflowed
and far ones thumbnails, labels or points. Without the hook the zoom is used unchanged (the
multiplication is skipped, so no parity fixture or snapshot can move).

**Drawing.** `World::layout(camera, viewport)` is pure: it computes each surface's view, cull
verdict, order and clip rectangles, and the `PictureMapping` of each draw (through a new public
`PictureMapping::new(bounds, projection, origin, clip)`, the constructor the paint uses), so
routing never depends on a paint having happened. `World::paint(cx, &layout)` draws, per
surface in order, the picture of a wrapper component keyed `{prefix}.surface.{id}` (the fill,
then the content, at the surface's size) from `PaintCx::record_component_retained`, through each
clip rectangle with `draw_picture_resampled`. With a declared content revision the picture is
recorded once and reused while the camera moves; only the resampling is redone. The whole
world is itself painted through `paint_retained_at` under a revision combining the layout (every
projection and clip, bit for bit) and every surface's revision, so a still camera over unchanged
content replays the frame's world from one picture. Under a presenter that declared projective
pictures (F7) each draw is also staged as a native draw automatically; the cells hold the
resampled fallback and stay the interaction authority.

**Input.** `WorldInput` (caller-owned: the focused surface and the surface holding a pointer
capture) routes like `LiveInput`: a press goes to the front-most interactive surface whose draw
shows the pointer's cell (the last in paint order whose mapping's `to_local` is a cell of the
surface), which takes the focus, and the capture when it consumes the press; drags and releases
go to the capturing surface; moves to the surface under the pointer; the wheel to the surface
under the pointer when it has the focus (otherwise the camera controller gets it); keys and
paste to the focused surface. The component is laid out again at its size and the event is
localized with `EventCx::with_mapping`, so rectangle tests inside the surface are exact. Every
surface is drawn over its `fill`, so each of its cells is opaque and, wherever a surface is
magnified, the cell's centre sample decides who is under the pointer exactly as it decides what
is painted there. A minified cell is painted from the majority coverage of its samples while
routing follows its centre sample, as F5's hit regions do, so at minified edges the two can
differ (random probes found about 0.18% of cells, all minified, including cells routed to a
surface that painted nothing there; none where surfaces are magnified). Routing finds a
surface's component by its `SurfaceId`, never by its position in the world's list
(`World::placed_surface`), so a layout from an earlier frame stays correct when the world is
rebuilt with surfaces added, removed or reordered.

**Closing F2's open item.** `EventCx::with_projection` decides whether a pointer is inside a
non-axis-aligned projection with the rectangle `clip`; under rotation or perspective that
rectangle covers cells outside the projected quad, which then localize to cells outside the child
(harmless for one child, wrong for overlapping projected surfaces). `EventCx::with_mapping`
localizes through the draw's own `PictureMapping::to_local` instead (always, for every class but
an integer translation, which keeps the fast path): a pointer is inside exactly when the cell
shows a cell of the picture, per cell, under any projection.

**Camera controls.** `OrbitCamera` (caller-owned, serializable: target, yaw, pitch, distance,
field of view) gives a `Camera`, and `CameraController` turns input into motion with smart
defaults: dragging orbits (pitch clamped short of the poles), a right or middle drag (or shift
with the left button) pans in the view plane, the wheel dollies toward the target
(multiplicatively, clamped), and methods for the application's keymap orbit, pan, dolly, change
the field of view, `fit` every surface into the viewport, and `face` one surface head-on at the
distance where it is drawn at exactly one cell per cell (so it becomes an exact draw).
`CameraController::key` binds the documented default keys for examples.

### Exit criteria for F8

| Criterion | Evidence required |
| --- | --- |
| Perspective planes | any component (and a `Plane`) drawn on a tilted surface; detail chosen per region from `scale_at`; near and far parts differ in level |
| Clipping | surfaces behind the camera, side-on, crossing the near plane and beyond the far plane draw nothing they must not, never panic and never produce non-finite values (tests) |
| A 3D world | `World` of placed surfaces with deterministic painter's order; pictures reused from the cache while the camera moves |
| Input | clicks reach the right row through perspective; the front-most surface wins; wheel and keys per surface; `EventCx::with_mapping` exact per cell |
| Camera | orbit, pan, dolly, field of view, fit and face, with keys and mouse |
| Example | `world_showcase` with frame snapshots, routing tests and degenerate-camera tests |
| Performance | a release bench of 8 surfaces at 200x60: frame time and allocations, with unchanged surfaces replayed from the cache |
| Parity | every existing frame snapshot, parity fixture and replay test unchanged |

### F8 results

Everything in the design landed as described; no existing frame snapshot, parity fixture,
picture replay check or resampler golden frame changed (the only snapshot files added are the
five `world_showcase_*` scenes).

| Criterion | Evidence |
| --- | --- |
| Perspective planes | `world::Surface` puts any component (or a closure told its `SurfaceView`) on a tilted surface; `the_homography_agrees_with_the_lens` checks the projection against direct point projection at corners and inside for four orientations; `a_surface_faced_head_on_is_drawn_exactly` (an integer translation, cell for cell equal to painting the component there) |
| Detail per region | `SurfaceView::scale_at` and `scale_range` (`scale_is_larger_near_the_camera`); `Plane::detail_scale` (`a_detail_scale_chooses_levels_per_item`: a scale of one changes no cell, hit or live item; a far item becomes a label, a nonsense scale a point); the showcase's floor (`the_floor_details_near_items_and_coarsens_far_ones`: near cards live or reflowed, far ones labels or points) |
| Clipping | `degenerate_cameras_cull_without_panicking` (eye on target, behind, from behind one- and two-sided, side-on one- and two-sided, beyond far, parallel up vector, non-finite field of view and planes, empty viewport); `a_surface_crossing_the_near_plane_is_drawn_only_beyond_it` (the clips are exactly the cells whose samples lie between the planes; painting writes nothing else); `many_degenerate_views_never_produce_non_finite_geometry` (60 orientations by six distances from 0 to 10^7, every sample finite, everything painted); the showcase's `degenerate_cameras_draw_safely` (standing on the floor with part of it behind the camera, under it, level with it, fields of view of 178° and 10^-6 rad) |
| A 3D world | `World`, `WorldLayout` (pure), `PlacedSurface`; `painters_order_is_by_layer_then_depth_then_identity`; `surfaces_are_recorded_once_while_the_camera_moves`; `cached_and_verified_world_frames_write_what_painting_writes`; the showcase replays its faced and orbited frames from pictures and through the picture cache (`check_replay`: 48 draws each and cached frames, snapshot for snapshot) |
| Native draws | resampled surfaces go through `draw_picture_resampled`, which stages F7 native draws when the frame's capabilities cover the projective class; nothing world-specific was needed. `the_world_stages_native_draws_where_the_presenter_takes_them`: a world of a head-on and a turned surface stages one native draw (the turned one) under `PictureCapabilities::native(Projective)`, none under `Affine` or `CELLS_ONLY`, beside the same cells |
| Input | `EventCx::with_mapping` (`event_contexts_route_through_a_draws_mapping_per_cell`, every projection class: inside exactly when the cell shows a picture cell, local position exact, and `with_projection`'s rectangle clip shown to admit cells outside rotated and projected quads); `the_front_most_surface_takes_the_press` (every cell of two overlapping tilted surfaces); `a_click_through_perspective_selects_the_row_it_shows` (every visible cell); `wheel_and_keys_go_to_the_focused_surface`; `a_captured_drag_follows_the_surface_off_its_cells`; `closure_surfaces_are_told_their_view`; `routing_goes_by_identity_when_the_world_was_rebuilt_in_another_order` (a layout routed against the same surfaces added in the other order, and with the surface removed); the showcase's click through an orbited view selects the same row as the same local cell clicked head-on, and every cell of two views routes to the last surface in painter's order that shows it |
| Camera | `OrbitCamera` and `CameraController` (`the_controller_orbits_pans_dollies_and_fits`: keys, drag, wheel, pitch clamp, fit, face at scale one; `face_keeps_a_sane_distance_for_any_field_of_view`: fields of view of 0, negative, π, above π and non-finite face from in front at the distance of the field of view the camera draws with, and an invalid cell aspect keeps the distance) |
| Example | `examples/world_showcase` (README section with the run command) and `tests/world_showcase_frames.rs` (five snapshots, nine tests) |
| Performance | `world_bench` (below); `unchanged_surfaces_replay_from_the_cache`: no recording after warm-up while orbiting, one hit a frame (the world) while still and while facing a panel head-on, cached frames byte-identical to painting in all three scenarios; `a_content_change_under_a_still_camera_is_drawn` (perspective and faced: a surface's content changes under a still camera, and cached frames stay byte-identical to painting, so the world's revision covers its surfaces' content) |

**F2's open item.** `EventCx::with_projection` tested a pointer against the rectangle `clip`,
which under rotation or perspective covers cells outside the projected quad. `with_mapping`
decides per cell with the draw's own `PictureMapping::to_local`, which is what the world routes
through; `with_projection` keeps its behaviour for existing callers (the resample showcase), and
the new test documents the difference. The item is closed for every caller that has the draw's
mapping, which every caller of a resampled draw does.

**Head-on surfaces.** A surface whose projection snaps to a whole-cell translation is painted
where it lands with `paint_retained_at` (exactly what drawing its picture there draws), so the
world's own picture holds no nested picture and stays cacheable; laying it out reads no clock
for the same reason (`PaintCx::layout_cx` notes a clock read, which keeps a picture from being
reused; a first version used it and the faced scenario below never hit).

### F8 measurements

`world_bench` (`cargo test --release -p bmux_tui_components --features all --lib
world_bench::world_metrics -- --ignored --nocapture`): eight bordered 48 x 16 sheets declaring
their revisions on two rows of a gallery arc, all in perspective, 200 x 60 frames through
`Terminal::draw` (layout, paint, encoding) with the cache as release builds have it (no
verification), after eight warm-up frames; 60 timed frames. Apple M5 Pro shared with other
builds (load average 14–35); two runs, medians (fastest) in ms, allocations and bytes per frame
on the painting thread (identical between runs), cache hits and recordings over the 60 frames:

| Scenario | Frame | Allocations | Bytes | Hits / recordings |
| --- | ---: | ---: | ---: | ---: |
| Orbit (camera moves every frame) | 0.76–0.81 (0.73) | 1,758 | 1,145,902 | 480 / 0 |
| Orbit, no cache | 0.94–1.01 (0.87) | 3,411 | 1,389,085 | – |
| Still | 0.015 (0.015) | 75 | 10,044 | 60 / 0 |
| Still, no cache | 0.84–0.86 (0.72) | 3,409 | 1,387,851 | – |
| One panel faced head-on, still | 0.015–0.020 (0.015) | 75 | 10,044 | 60 / 0 |
| Faced, no cache | 0.48–0.51 (0.44) | 2,799 | 1,052,567 | – |

While the camera orbits, each surface's picture is reused every frame (eight hits a frame,
nothing recorded) and only the resampling is redone: about a fifth less time and half the
allocations of recording every surface each frame. While nothing changes, the whole world is one
picture drawn per frame, about 55 times cheaper than painting it. Frames written with and
without the cache are byte-identical (digests `868f11e5ebadeff0` orbiting, and equal for the
still scenarios).

### F8 API changes

- Added to `bmux_tui`: `EventCx::with_mapping`; `PictureMapping::new` is public.
- Added to `bmux_tui_components`: the `world` feature and module (`World`, `WorldLayout`,
  `PlacedSurface`, `Surface`, `SurfaceContent`, `SurfaceFrame`, `SurfacePaint`, `SurfaceId`,
  `Placement`, `SurfaceView`, `Culled`, `Camera`, `Basis`, `Lens`, `Vec3`, `direction`,
  `WorldInput`, `WorldRouting`, `OrbitCamera`, `CameraController`, `CameraControls`, and the
  limits `MIN_FOV`, `MAX_FOV`, `MIN_NEAR`, `MAX_PITCH`); `Plane::detail_scale` and
  `plane::DetailScale`.
- Nothing existing changed signature or behaviour.
