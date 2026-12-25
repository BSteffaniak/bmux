# bmux_layout

An owned CSS layout engine for BMUX, replacing Taffy in the native web engine. It turns a
styled document (`bmux_css` computed values) into a fragment tree in f32 CSS px, then snaps it
to a terminal cell grid for painting. No third-party runtime dependencies; layout is sans-IO
and deterministic.

The grid, flex, block alignment, float avoidance and absolute positioning steps follow the
specs as Taffy (MIT) implements them, so results match Chrome on Taffy's fixtures; the code
is written for this engine (no Taffy dependency).

## Pipeline

1. **Input** (`input`): hosts implement `LayoutSource` (root, node data, children). Elements
   carry `&ComputedValues`, an `ElementKind` (normal, replaced with natural size / ratio,
   line break) and an optional pseudo-element kind; text nodes carry their string. `simple`
   provides an owned `SimpleTree` and `style_from_css`; `markup` is a tiny HTML-like reader for
   tests. `tests/dom_adapter.rs` shows a `bmux_dom` document styled by a `bmux_css` `Stylist`
   flowing in. Hosts whose root is a document's root element opt into viewport `overflow`
   propagation (`propagates_overflow`, `body`; CSS Overflow 3 §3.3): the root's, or the
   body's when the root's is `visible`, moves to the viewport
   (`BoxTree::viewport_overflow`) and that element lays out as `visible`.
2. **Box tree** (`boxtree`, CSS Display 3 / CSS 2.1 §9.2, §17.2.1): `display: none` /
   `contents`, blockification (floats, abs-pos, flex / grid items, root), inline boxes vs
   atomic inlines, anonymous block wrapping, block-in-inline splitting (split inline boxes keep
   first / last flags), whitespace-only run removal, flex / grid anonymous items, list markers
   (`::marker` from the source or generated from `list-style-type`, inside or outside), and table
   fixup (anonymous tables, row groups, rows and cells).
3. **Layout** (`engine`), Taffy-style `layout_box(box, Input) -> Output` for independent
   formatting contexts with a per-box cache:
   - **Block** (CSS 2.1 §9.4.1, §10.3.3, §10.6.3, §8.3.1): width / margin resolution with auto
     margins, min / max, `box-sizing`, percentages, `stretch` / intrinsic keywords; margin
     collapsing through one BFC state (parent / first child, last child / parent, empty blocks,
     negative margins, clearance); floats with clear (including floats above the context top
     and adjoining-float clearance); BFC roots that find slots beside floats (CSS 2.1 §9.5)
     and contain them; aspect-ratio; CSS Box Alignment 3 `justify-self` / `justify-items` and
     `align-content` on block containers, legacy `-webkit-` text-align for blocks.
   - **Multi-column** (CSS Multi-column 1): column count / width, balanced or sequential
     filling, `column-span: all`, column rule geometry (`Fragment::column_rules`). Column
     content is fragmented (see below): boxes taller than a column break between their
     lines and children. Columns are no taller than `max-height` (the rest overflows into
     more columns). Spanners split the content into column sets: a spanner, a child of the
     container or deeper in its formatting context (`multicol::spans_columns`: block
     containers of that context all the way up), ends the column content where it sits (its
     flow commits the margins and floats before it and hoists it to the container), so the
     content is cut there into the sets before and after it and the boxes around it are
     sliced. Static positions of absolutely positioned boxes in columns move into the set
     they come in (one right before a spanner stays before it) and the column holding them;
     sets and spanners give the container's baselines in the content's order.
   - **Inline**: white-space processing (collapse / preserve / pre-line / break-spaces, tabs),
     greedy line breaking on `TextMeasurer` segments with hanging spaces and emergency breaks
     (`overflow-wrap`), floats inside lines, atomic inlines with baselines, `vertical-align`
     (baseline, sub / super, text-top / text-bottom, middle, lengths, top / bottom),
     `line-height` strut and half-leading, phantom lines, `text-align` (incl. justify,
     `text-align-last`), `text-indent`, split inline fragments with start / end decorations, and
     bidi reordering (UAX #9 L2) over the whole line when the measurer supplies levels, with
     inline boxes split around reordered runs (CSS Writing Modes 4 §2.4).
   - **Positioning**: relative offsets, absolute / fixed (CSS Position 3: inset-modified
     containing blocks, `justify-self` / `align-self`, safe alignment, static-position areas
     from block, inline, flex and grid rules), hoisting to the containing block (positioned,
     transform / contain, or the viewport, less scrollbars), shrink-to-fit and aspect ratio;
     sticky offsets from a `ScrollState`.
   - **Flexbox** (CSS Flexbox 1 §9): definite / indefinite flex bases, automatic minimum size,
     lines (and `flex-wrap: balance` / `flex-line-count` from Level 2), the intrinsic main size
     from content flex fractions, flexible length resolution with freezing, cross sizes,
     baselines (incl. wrap-reverse), stretch, auto margins, justify / align content, self and
     items with safe alignment, `order`, gaps, reverse / wrap-reverse / rtl.
   - **Grid** (CSS Grid 1 and 2): template / auto tracks, `repeat()` with auto-fill / auto-fit
     (collapsed tracks), `minmax`, `fr`, `fit-content`, named lines and areas, sparse / dense
     auto-placement, the overlarge-grid limit, the full track sizing algorithm (§12.3–12.8,
     gutters as tracks, estimated grid areas, Grid 2 flexible-span distribution, re-resolving
     percentages and re-running columns / rows), content / self alignment, baseline shims, rtl,
     grid-area containing blocks and static positions for absolute children, and subgrid.
   - **Writing modes**: vertical documents (`vertical-rl` / `-lr`, `sideways-*`) are laid out
     in their logical frame and mapped back to physical fragments. A box whose writing mode
     is orthogonal to its parent's (CSS Writing Modes 4 §7.3) is split by the box tree into
     the box (its style in the parent's frame) and an anonymous child holding its contents
     in their own frame; it lays out as an independent formatting context
     (`engine::orthogonal`): a definite height is the contents' inline size, otherwise they
     fit against the containing block's height or, when that is indefinite, the fallback
     of §7.3.1 (the smaller of the initial containing block's extent and the nearest
     ancestor scrollport of a fixed size, no larger than the containing block's maximum
     size floored by its minimum); a definite width is their block size, and its intrinsic
     contribution is their block size at that fallback inline size. A box whose writing mode
     is parallel to its parent's but flows the other way (`vertical-lr` in `vertical-rl`)
     is split the same way and sizes as a block container does, its contents laid out in
     their own frame. An inline box whose writing mode differs from its parent's is an
     inline-block (§3.1). Table cells can be orthogonal roots (the cell stays a cell, its
     contents a block container), and static positions of absolutely positioned boxes in
     such a flow whose containing block lies outside it are mapped into the parent's frame
     (the static-position area and its alignment fractions); such a box lays out in its
     containing block's frame (`boxtree::Frames`: its style mapped there, and split as an
     orthogonal root of its own when its writing mode differs from that frame's), and a
     positioned orthogonal box places the positioned boxes it holds in its parent's frame.
   - **Tables** (CSS 2.1 §17): slot grid with colspan / rowspan, header / footer ordering,
     automatic and fixed column widths (column elements, percentages), row heights with
     baseline / middle / bottom alignment, `border-spacing`, collapsed border resolution,
     captions.
   - **Replaced**: CSS 2.1 §10.3.2 / §10.6.2 sizing and the §10.4 min / max ratio table.
     Natural sizes are physical: in a vertical frame (a vertical document or an orthogonal
     flow; a replaced element's own writing mode has no flow to change) they are mapped
     with the style (width and height swapped, the ratio inverted), so the box lays out in
     the frame it sits in and paints unrotated at its physical size.
   - **Intrinsic sizing**: min-content / max-content / fit-content for every mode.
4. **Output** (`fragment`, `tree`): immutable fragments (children relative to the parent's
   border box, so cached subtrees are reused), flattened into a `FragmentTree` of paint
   layers (the document, each scroll container's content, each fixed and sticky box) with
   clip chains; stacking contexts and
   CSS 2.1 Appendix E paint order; `bounding_client_rect`, `client_rects`, offset / client /
   scroll metrics, `scroll_containers` / `scroll_range`, and `hit_test` (with text offsets).
   Fragments sit in their layer's coordinates and queries apply the layers' offsets, so
   `FragmentTree::set_scroll` moves a layout to other scroll offsets in time linear in the
   number of layers and clips, without flattening or laying anything out.
   `hit_test` reads each layer's `index::RowIndex` of fragments (fixed bands of layer px),
   applying the layers' offsets at query time, so a hit test costs what lies under the
   point.
5. **Fragmentation** (`fragmentation`, CSS Fragmentation 3, CSS Paged Media 3), shared by
   multi-column layout and pagination: content laid out once at the fragmentainers' inline
   size is cut along the block axis.
   - `break_points` gives the break opportunities with what the boxes' styles say
     (`BreakInfo`, implemented by `BoxTree`): class A between in-flow siblings taken row by
     row (a flex line's items or a grid row's cells are one row), class B between lines,
     class C before a box's block-end edge; floats bring their own (they are flows beside
     the siblings). Scroll containers, replaced elements, orthogonal flows, lines and
     text are monolithic; other boxes, even empty ones, may break. Points are forced by
     `break-before` / `-after` (`page` / `left` / `right` / `recto` / `verso` between pages,
     `column` between columns, `always` both, the `page-break-*` aliases) and by a change
     of named page (`page`), and otherwise carry a penalty: class C, then orphans / widows,
     then `avoid` (`break-*: avoid*` between siblings or `break-inside` on an ancestor),
     relaxed in that order (§4.4). `break-before` / `-after` values on a first / last child
     propagate to its parent's edge (§3.1). A point is the gap between the content before
     it (`end`) and after it (`y`, the next box's border edge): margins at an unforced break
     are truncated, so a fragmentainer needs room for the content above `end` only.
   - `FlowIndex` indexes content once (the boxes straddling each offset as ranges with
     prefix sums, the next forced break and the earliest content end after each point), so
     every query of a fragmentainer's planning costs `O(log n)`: a plan of content with `p`
     break points costs `O(p log n)`, so column balancing (a bisection over plans) stays
     near linear.
   - `next_break` ends a fragmentainer at its first forced break, else at the latest
     lowest-penalty break before it that fits; with none, it slices the content at its end
     unless a monolithic box is there (which then overflows whole). Forced breaks keep the
     next box's margin; unforced ones truncate it (`Slice::origin` is where the next
     fragmentainer's content starts). A forced break between siblings at the very start
     leaves the first fragmentainer empty.
   - `cut` gives a fragmentainer's content: fragments inside it whole, boxes straddling its
     edges sliced (`box-decoration-break: slice` drops the border and padding on cut
     edges; `clone` keeps them, and they take space), and sliced tables repeat their
     header and footer row groups. What a piece grows by moves only the content below it
     (not its neighbours in a flex line or grid row), along the deepest chain of grown
     pieces.
   - Parallel flows (`Carry`): any box straddling a break is a flow of its own. Monolithic
     content of it straddling the break after other content of its flow (a table cell's
     line beside a taller cell, a float's line beside the flow, a flex item's) goes to the
     next fragmentainer instead, and the box goes on from there, lagging behind the break
     (its ancestors go on to hold it). `fit` plans each fragmentainer with the room the
     lag takes, cutting it and planning again when lagging content would overflow it.
   - Nested fragmentation (CSS Multi-column 1 §8): a multi-column container inside a
     fragmented flow (pages, or another one's columns) keeps its column sets' unbroken
     content and its spanners (`ColumnFlow` of `ColumnPart`s, in its `BoxCache` entry, only
     while laid out for a fragmentation: pagination uses caches of its own when the document
     has multi-column containers). Each set may break anywhere in its range (a span point,
     `BreakPoint::span`) as long as its first row of columns holds their first piece;
     spanners break between and inside as boxes do. Each outer fragmentainer then holds the
     container's parts one after another from where the previous one left them
     (`ColumnsResume`, carried in `Carry`; a spanner going on keeps what lags in it there):
     a set holds the rest of its content balanced when it fits a row of its columns, and
     otherwise a row as tall as the room left; a set or spanner whose first piece overflows
     the room after other parts goes to the next fragmentainer. Columns may hold less than
     they laid out (rows end at break points), so a container may go on past its laid-out
     end: it takes the room down to the fragmentainer's own end (`Slice::limit`), planning
     reserves the room it grows by for what follows, and when nothing can break earlier it
     takes the fragmentainer alone. Content going on past the content's end ends the
     fragmentainer there so another follows.
   - Balancing nested containers multiplies the work with every level, so it has a budget,
     counted in steps and never in time (`PlanMemo`): a few levels stay far below it. Past
     it, nested containers that go on from an earlier column or page lose something.
     Once it has run out, their last columns fill one after another instead of evenly.
     Only once it has run out a second time, their columns are cut where they stand and
     what is left of each goes on beside the others, which changes the reading order
     across the break. No content is lost or repeated, forced column breaks and spanners
     stay, and the outermost container still balances. The containers of a page share one
     budget evenly, so the layout does not depend on what was laid out before.
   - Multi-column layout fragments its column content (percentage block sizes in columns
     resolve against the container's height); `LayoutTree::paginate_with(measurer, spec)`
     lays a document out for paged media: `spec` gives each page's box and margins for its
     index, named page and side (from `bmux_css`'s `@page` resolution, `Stylist::page_box`),
     a forced `left` / `right` break onto the wrong side inserts a blank page, a page of
     another inline size lays the content out again at it (see below), and each page comes
     back with its fragment (physical for vertical documents). Boxes fixed to the viewport
     are not content to fragment: they repeat on every page, placed against its page area
     (CSS 2.1 §9.6.1). `paginate(page)` is the margin-less shorthand.
6. **Cell snapping** (`snap`): every edge maps through one monotonic rounding, so containment
   and ordering are preserved; text fragments get a paint row. Default cell 8x16 px.

`LayoutTree` owns the box tree and caches: `update_style` classifies a change (paint only,
layout, or rebuild) and invalidates only the box and its ancestors; `update_text` and
`mark_dirty` do the same. `stats()` reports layouts vs cache hits.

## Containment, progressive layout and skipped contents

- `StyleExt::containment` gives `contain`'s flags with layout, style and paint
  containment for `content-visibility: auto` / `hidden` (CSS Contain 2 §4): such boxes
  are independent formatting contexts, start stacking contexts, hold positioned
  descendants, and clip their contents to the padding box (as `contain: paint` does).
  Skipped contents (`LayoutTree::set_skipped_contents`, `hidden` always) add size
  containment at `contain-intrinsic-size`, preferring the remembered size for `auto`.
- `set_progressive_stop` stops the root's flow (`set_progressive_panes` a pane's) and
  marks absolutely positioned boxes placed against a containing block cut short there
  `FragmentFlags::provisional`; `FragmentTree` walks (paint order, hit tests) skip
  them. Vertical documents ignore both stops (a window of rows bounds their inline
  axis), and panes in vertical frames never stop.
- Parallel line breaking forks the measurer per worker; forked `TextEngineMeasurer`s
  read a shared snapshot of the origin's shaped words and hand back what they shaped
  (`TextMeasurer::learned` / `adopt`). `tests/line_cache.rs` fuzzes cached-line reuse
  (plain, float-heavy and grouped wide containers) against fresh layouts.

## Incremental layout

A relayout costs what changed, not the size of the document. Each stage keeps what the
change does not reach:

- **Boxes.** `rebuild_subtrees` rebuilds the boxes of the nearest rebuild roots of the
  changed nodes, reusing unchanged descendants' boxes (ids and caches) whole.
  `splice_children` goes further for the common structural change: elements inserted into
  or removed from a block container whose children are block-level get or lose their own
  boxes, and nothing else is built (`LayoutSource::previous_sibling` places a new child
  without visiting its siblings). Anything else (list items, whose markers count their
  siblings; inline-level children, which anonymous blocks wrap; table internals;
  `display: contents`) falls back to the subtree rebuild, as do changes a box list cannot
  tell apart from ones a build makes differently: a change leaving the container no
  block-level child (it then holds its inline-level and out-of-flow children itself), and
  one right before a run of inline content (out-of-flow boxes looked past) when text lies
  between it and the in-flow box before it (a run takes in the white space before it and
  the out-of-flow boxes after that). Text that turns into white space a build drops, or
  out of it, rebuilds as well. Every structural path is checked against a build from
  scratch, box tree and layout (`tests/groups.rs`, `tests/incremental.rs`,
  `tests/multicol_relayout.rs`).
- **Mapped frames.** Documents with a vertical root or orthogonal flows store styles mapped
  to the frame each box lays out in (`BoxTree::frame_of`). `update_style` maps the new style
  into the box's frame (and an orthogonal box's formatting into its contents' box), and the
  subtree paths (`rebuild_subtrees`, `splice_children`) split and map the boxes they build
  (`BoxTree::prepare_subtree`), leaving kept subtrees as they are; only a change of an
  orthogonal box itself, of a `writing-mode`, or of whether a box holds positioned boxes
  (`position`, a transform, containment: their frame may change) falls back to a rebuild.
- **Invalidation.** Dropping a box's cached layout (`BoxCache::clear`) bumps its epoch and
  clears its ancestors' caches; each ancestor also notes which child the change came
  through (`engine::groups::ChildLog`), so a container can tell which of its children
  changed without looking at each.
- **Lines.** An inline formatting context keeps its prepared content (collected text,
  segments and break opportunities, which do not depend on the width) and its lines at the
  last two widths, reused wherever the context starts when no float is around. A context
  laid out as one start-aligned, left-to-right line (no atomic inlines, floats,
  out-of-flow boxes, or edges and indent that depend on the width) is reused at any width
  its content fits, with a line box of the new width: at a new width only the contexts
  that wrap break lines again (`tests/line_cache.rs` compares random widths with fresh
  layouts). Line breaking's working lists are reused from one context to the next, and a
  line's text pieces merge into the fragment being built in place.
- **Block flow.** A block container's children are flowed against the records of the last
  flow in the same containing block (`engine::block::Flow`): a child whose cache epoch is
  unchanged and that neither saw nor placed floats, starting and ending outside a
  provisional position with the same pending margins, is replayed (its fragments moved to
  where it starts now) instead of laid out. A record notes the lowest position its float
  queries asked about (a query for the lowest float bottom, as a nested spanner's position
  makes, and lines reused from the line cache count too) and the highest float ceiling its
  lines asked for, which a replay raises the ceiling to wherever it starts.
- **Multi-column.** A container's children are one flow, its spanners hoisted from it,
  laid out with `layout_flow_children` (records, groups, line cache, in its own cache), so a change lays
  out what changed; groups are looked through before fragmentation
  (`fragmentation::ungrouped`). Its column content's break points and flow index are
  collected per top-level box relative to its top (`fragmentation::analyze`) and kept
  (`fragmentation::BreakMemo`): a box the relayout kept (the same fragment) brings its
  points again, moved. A kept multi-column output brings back the column content kept
  with it (`BoxCache` keeps one per cached output; fragmentation finds a fragment's own by
  its size). `tests/multicol_relayout.rs` compares relayouts after random changes with
  fresh layouts (`BMUX_LAYOUT_RANDOM_DOCUMENTS` to stress it).
- **Wide containers.** A block container with at least `FlowGroups::min_children` children
  (256 by default) flows them in runs of about `FlowGroups::size` (16) whose boundaries
  depend only on the children's box ids, so inserting or removing a child changes one run;
  the runs are grouped in runs the same way (a run of runs ends after a run whose last
  child hashes to a rarer boundary), over up to four levels. A run that holds the same
  children (its first and last child in place and no removal noted inside, or the same ids
  for a run of children), none noted in the container's child log since its record,
  replays as one unit; its fragments (children, or its runs' groups) are the children of
  one `FragmentKind::Group` fragment, reused whole. Intrinsic contributions are summarized
  per run the same way. A change inside a container of `n` children costs about
  `levels * size` replays however large `n` is; the child log notes removed children, and
  a subtree rebuild of the container forgets its records' guarantees (they are checked id
  by id then).
- **Fragment tree.** `FragmentTree::update` syncs a new layout into the kept tree by `Arc`
  identity (see below), touching new and replaced fragments and their parents' child
  lists; `take_changes` tells the display list which slots changed or were freed.

### Fragments and groups

`Fragment` is immutable and shared (`Arc`); children are positioned relative to their
parent's border box, so an unchanged subtree is reused at any position.

A `FragmentKind::Group` fragment holds a run of a block container's children. It is
transparent: no box (`box_id` and `node` are `None`), zero size at its origin, `overflow`
equal to its children's, never painted or hit, and its children belong to the container for
every purpose but their offsets, which are relative to the group. Code that walks fragments:

- When reading `fragment.children`, treat a group's children as the container's
  (`Fragment::is_group`; `Fragment::ungrouped_children` looks through them). Groups appear
  only among the in-flow children of block containers flowed by
  `engine::block::layout_flow_children`, nested in each other (one level per level of
  runs), and never in the output of multi-column, flex, grid, table or inline content
  (a multi-column container flows its children with groups but fragments them looked
  through).
- In the `FragmentTree`, `FlatFragment::parent` skips groups (the container), while
  `FlatFragment::children` lists the groups themselves (walk through them);
  `FragmentTree::holder` gives the fragment whose child list holds an index (the innermost
  group, for a grouped child) and `FlatFragment::offset` is relative to it. `origin`, `rect`, bounds and
  paint order account for groups.
- Engine code that post-processes a block container's children (fragmentation, writing
  mode mapping) must look through groups or keep the container below
  `FlowGroups::min_children`; set `LayoutConfig::flow_groups` to `FlowGroups::NEVER` to
  disable grouping.

### Garbage

A layout keeps the cached outputs, line sets and flow and group records it replaces in a
trash instead of freeing their fragment subtrees in the layout (freeing a subtree costs
about what building it did); hosts drop it when idle with `LayoutTree::collect_garbage`,
and a layout drops it itself when no host did for three layouts.

### FragmentTree

Fragments live in a slab: an index stays the same while layout keeps producing the same
`Arc` in the same place. Each slot stores its offset from its holder, layer, clip, style
flags, subtree bounds (sticky ranges included) and, past 32 children, an index of the
children's extents (`children_reaching`, `children_right`). The main entry points:

- `LayoutTree::layout_into(viewport, measurer, scroll, &mut tree)`: lay out again into a
  kept tree; `FragmentTree::take_changes()` returns `TreeChanges { changed, freed }`.
- `set_scroll`: move every layer to new scroll offsets without a relayout.
- Geometry: `origin`, `local`, `rect`, `padding_rect`, `content_rect`, `bounds`,
  `layer_offset`, `clip_rect`; nodes: `fragments_of`, `get`, `fragments()`, `capacity()`.
- Paint order: `visit_paint` / `visit_paint_filtered` (a `PaintFilter` prunes subtrees by
  bounds and asks for the children reaching a band), `paint_order()`, `hit_test`.

## Text

`TextMeasurer` is the text boundary: metrics, segments between break opportunities (with
hanging white space), cluster widths for emergency breaks, and optional bidi levels.
`MonospaceMeasurer` is the built-in implementation (fixed advance, breaks after spaces, ZWSP,
hyphens and wide characters; `ahem()` for the test font). With the `text` feature,
`text_engine::TextEngineMeasurer` adapts `bmux_text` (UAX #14 with CSS tailorings, shaped
advances, UAX #9 levels).

Vertical text (CSS Writing Modes 4 §5.1): in `vertical-rl` / `-lr` lines whose
`text-orientation` is `mixed` or `upright` (`text::upright_orientation`), clusters set
upright (UAX #50 `U` / `Tu` in mixed lines, all in upright ones; `bmux_text::vertical`)
advance down the line by their vertical advance (`bmux_text::shape::shape_upright`: `vert`
alternates and `vmtx` with a real font, the em box's height otherwise) and the others by
their horizontal advance, turned with the line; such lines measure about the central
baseline (`FontMetrics::central`), and `upright` text runs left to right (no bidi
levels, `is_rtl` false). Sideways lines (`text-orientation: sideways`, `sideways-*`)
measure everything as horizontal text on the alphabetic baseline.
`TextEngineMeasurer::all_upright` sets every glyph of a vertical line upright, for media
that cannot turn glyphs (terminal cells stack one per row). `MonospaceMeasurer` follows
the same rules, taking wide characters as the ones set upright in mixed lines.

## Conformance

`tests/taffy/*.xml` vendors the `border_box_ltr` variants of Taffy's Chrome-generated fixtures
(MIT, `tests/taffy/LICENSE`, Taffy commit `c74da34`), concatenated one file per category. The
runner (`tests/taffy_fixtures.rs`) applies the fixture base style, lays out with Ahem metrics,
and compares border boxes after Taffy's pixel rounding (or unrounded, within 0.1px, for
`use-rounding="false"` fixtures). The other three variants (`border_box_rtl`,
`content_box_ltr`, `content_box_rtl`) reuse the vendored inputs (`box-sizing: content-box`
prepended, and each node's `direction` taken from the variant) with expected geometry stored
compactly in `tests/taffy/variants/<variant>/<suite>.txt`. Known failures are listed per
variant in `expected-failures.txt`; any other failure fails the test.

| Suite | border-box ltr | border-box rtl | content-box ltr | content-box rtl |
| --- | --- | --- | --- | --- |
| block | 273 / 289 | 271 / 289 | 272 / 289 | 270 / 289 |
| blockflex | 12 / 13 | 12 / 13 | 12 / 13 | 12 / 13 |
| blockgrid | 14 / 14 | 14 / 14 | 14 / 14 | 14 / 14 |
| contain | 7 / 8 | 7 / 8 | 7 / 8 | 7 / 8 |
| flex | 710 / 712 | 708 / 712 | 708 / 712 | 706 / 712 |
| float | 57 / 59 | 57 / 59 | 57 / 59 | 57 / 59 |
| grid | 593 / 600 | 588 / 600 | 582 / 600 | 577 / 600 |
| gridflex | 11 / 11 | 11 / 11 | 11 / 11 | 11 / 11 |
| leaf | 15 / 15 | 15 / 15 | 15 / 15 | 15 / 15 |
| **Total** | **1692 (98.3%)** | **1683 (97.8%)** | **1678 (97.5%)** | **1669 (97.0%)** |

Known failing categories:

- Block: `height: stretch` with margins that collapse through the parent, margin collapsing
  through boxes clamped by min / max heights, the root's relative inset, aspect-ratio blocks
  stretched under max sizes, scroll-container baselines.
- Grid: absolute children with collapsed auto-fit gutters, empty grids and hoisted
  descendants, content-box percentage edge cases, an item whose percentage height and aspect
  ratio feed its intrinsic width.
- Flex: safe static positions under an outer containing block.
- Float: clearance past self-collapsing blocks with margins, shrink-to-fit widths of cleared
  floats.

Refresh: check out Taffy's repository, copy `tests/xml/<suite>/*__border_box_ltr.xml`,
concatenate each suite into `tests/taffy/<suite>.xml` inside `<suite name="...">`, run
`TAFFY_SRC=<taffy checkout> cargo test -p bmux_layout --test taffy_fixtures -- --ignored` to
regenerate the variant expectations, then `TAFFY_WRITE_FAILURES=1 cargo test -p bmux_layout
--test taffy_fixtures` to regenerate the expected failures. `TAFFY_FILTER=<suite/name>` and
`TAFFY_VERBOSE=1` help debugging.

## Nesting limit

Scripts can nest elements deeper than any stack, and box construction, layout, fragmentation
and painting recurse once or more per box. Elements get boxes down to `boxtree::MAX_DEPTH`
(600) levels, counted in elements that generate boxes. The box at that depth holds the text,
replaced elements and line breaks of everything below it itself, as if the elements between
were `display: contents`: deeper content still shows, in the style of that box, but deeper
elements have no backgrounds, borders, sizes or positions of their own (geometry queries find
no box for them). The HTML parser stops nesting at 512 levels, so only trees built by scripts,
and nested shadow trees, reach the limit. `tests/deep_trees.rs` lays out every formatting
context nested past it, and bounds the stack that takes: at most about 5 MiB in release builds
and 13 MiB in debug ones.

## Not yet implemented

- Writing modes: `text-orientation` is not applied to glyphs; replaced elements are never
  orthogonal roots; absolutely positioned descendants of an orthogonal flow laid out by a
  containing block outside it keep the styles of the flow's frame.
- Fragmentation cuts laid-out content rather than laying it out again per fragmentainer: a
  box's inline size cannot change between columns. A page of another inline size lays the
  document out again at it and goes on from the same content: text already shown is left
  out (`Engine::resume`: a paragraph broken mid-way is laid out from the exact text offset,
  the inline content before it goes, inline boxes still open around it stay), and boxes
  beside each other (cells, flex and grid items, floats) each go on from their own place
  (`FlowPlace`); a box sliced mid-way goes on from the same offset into it. When the new
  layout would skip text still to come, the pages keep the layout there is. Page-margin
  boxes (`@top-center` and the like) are not boxes of this tree:
  `bmux_css` resolves them per page (`PageBox::margin_boxes`, `MarginBoxKind::rect`) and
  hosts paint them (`bmux_html`'s print path draws their text).
- Masonry, `text-wrap: balance`, `text-transform` widths, `shape-outside` (ignored by design),
  containing blocks formed by positioned inline boxes.
- Table captions share the table fragment's border box (painters should not draw the table
  border around captions); column / column-group fragments are not emitted.
- The cache keys only independent formatting contexts; in-flow blocks inside a BFC are
  re-laid out with their formatting context.
