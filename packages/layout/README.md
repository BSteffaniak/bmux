# bmux_layout

An owned CSS layout engine for BMUX, replacing Taffy in the native web engine. It turns a
styled document (`bmux_css` computed values) into a fragment tree in f32 CSS px, then snaps it
to a terminal cell grid for painting. No third-party runtime dependencies; layout is sans-IO
and deterministic.

## Pipeline

1. **Input** (`input`): hosts implement `LayoutSource` (root, node data, children). Elements
   carry `&ComputedValues`, an `ElementKind` (normal, replaced with natural size / ratio,
   line break) and an optional pseudo-element kind; text nodes carry their string. `simple`
   provides an owned `SimpleTree` and `style_from_css`; `markup` is a tiny HTML-like reader for
   tests. `tests/dom_adapter.rs` shows a `bmux_dom` document styled by a `bmux_css` `Stylist`
   flowing in.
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
     negative margins, clearance); floats with clear; BFC roots that avoid floats and contain
     them; aspect-ratio.
   - **Inline**: white-space processing (collapse / preserve / pre-line / break-spaces, tabs),
     greedy line breaking on `TextMeasurer` segments with hanging spaces and emergency breaks
     (`overflow-wrap`), floats inside lines, atomic inlines with baselines, `vertical-align`
     (baseline, sub / super, text-top / text-bottom, middle, lengths, top / bottom),
     `line-height` strut and half-leading, phantom lines, `text-align` (incl. justify,
     `text-align-last`), `text-indent`, split inline fragments with start / end decorations, and
     bidi reordering (UAX #9 L2) when the measurer supplies levels.
   - **Positioning**: relative offsets, absolute / fixed with static positions (block, inline,
     flex and grid rules), hoisting to the containing block (positioned, transform / contain, or
     the viewport), the full constraint equations with auto margins, shrink-to-fit and aspect
     ratio; sticky offsets from a `ScrollState`.
   - **Flexbox** (CSS Flexbox 1 §9): base sizes, automatic minimum size, lines, flexible length
     resolution with freezing, cross sizes, baselines, stretch, auto margins, justify / align
     content, self and items, `order`, gaps, reverse / wrap-reverse / rtl, intrinsic sizes.
   - **Grid** (CSS Grid 1): template / auto tracks, `repeat()` with auto-fill / auto-fit
     (collapsed tracks), `minmax`, `fr`, `fit-content`, named lines and areas, sparse / dense
     auto-placement, the track sizing algorithm (§12.3–12.8), content / self alignment, gaps,
     baseline shims, rtl, grid-area containing blocks for absolute children.
   - **Tables** (CSS 2.1 §17): slot grid with colspan / rowspan, header / footer ordering,
     automatic and fixed column widths (column elements, percentages), row heights with
     baseline / middle / bottom alignment, `border-spacing`, collapsed border resolution,
     captions.
   - **Replaced**: CSS 2.1 §10.3.2 / §10.6.2 sizing and the §10.4 min / max ratio table.
   - **Intrinsic sizing**: min-content / max-content / fit-content for every mode.
4. **Output** (`fragment`, `tree`): immutable fragments (children relative to the parent's
   border box, so cached subtrees are reused), flattened into a `FragmentTree` in document
   coordinates with scroll offsets, clips, sticky and fixed handling; stacking contexts and
   CSS 2.1 Appendix E paint order; `bounding_client_rect`, `client_rects`, offset / client /
   scroll metrics, and `hit_test` (with text offsets).
5. **Cell snapping** (`snap`): every edge maps through one monotonic rounding, so containment
   and ordering are preserved; text fragments get a paint row. Default cell 8x16 px.

`LayoutTree` owns the box tree and caches: `update_style` classifies a change (paint only,
layout, or rebuild) and invalidates only the box and its ancestors; `update_text` and
`mark_dirty` do the same. `stats()` reports layouts vs cache hits.

## Text

`TextMeasurer` is the text boundary: metrics, segments between break opportunities (with
hanging white space), cluster widths for emergency breaks, and optional bidi levels.
`MonospaceMeasurer` is the built-in implementation (fixed advance, breaks after spaces, ZWSP,
hyphens and wide characters; `ahem()` for the test font). With the `text` feature,
`text_engine::TextEngineMeasurer` adapts `bmux_text` (UAX #14 with CSS tailorings, shaped
advances, UAX #9 levels).

## Conformance

`tests/taffy/*.xml` vendors the `border_box_ltr` variants of Taffy's Chrome-generated fixtures
(MIT, `tests/taffy/LICENSE`, Taffy commit `c74da34`), concatenated one file per category. The
runner (`tests/taffy_fixtures.rs`) applies the fixture base style, lays out with Ahem metrics,
and compares border boxes after Taffy's pixel rounding. Known failures are listed in
`tests/taffy/expected-failures.txt`; any other failure fails the test.

| Suite | Pass |
| --- | --- |
| block | 242 / 289 |
| blockflex | 10 / 13 |
| blockgrid | 12 / 14 |
| contain | 7 / 8 |
| flex | 623 / 712 |
| float | 37 / 59 |
| grid | 418 / 600 |
| gridflex | 9 / 11 |
| leaf | 13 / 15 |
| **Total** | **1371 / 1721 (79.7%)** |

Known failing categories:

- Grid: items spanning flexible tracks under intrinsic sizing (`grid_flex_track_intrinsic_*`,
  `grid_fr_*proportion*`), column re-run after row sizing, percentage tracks in indefinite
  containers, some baseline and absolute static-position cases, `fit-content` with percentage
  arguments, scrollbar gutters.
- Flex: `flex-wrap: balance` (`balance_*`), aspect-ratio items under min / max constraints,
  wrap-reverse baselines, safe alignment of absolute children.
- Block: CSS Align for blocks (`justify-self` / `align-content` on block containers), scrollbar
  gutters, aspect-ratio absolute boxes, rtl scrollbars.
- Float: negative margins of BFC roots next to floats, floats above the formatting context top,
  clearance interacting with adjoining floats.

Refresh: check out Taffy's repository, copy `tests/xml/<suite>/*__border_box_ltr.xml`,
concatenate each suite into `tests/taffy/<suite>.xml` inside `<suite name="...">`, then run
`TAFFY_WRITE_FAILURES=1 cargo test -p bmux_layout --test taffy_fixtures` to regenerate the
expected failures. `TAFFY_FILTER=<suite/name>` and `TAFFY_VERBOSE=1` help debugging.

## Not yet implemented

- Vertical writing modes; `direction: rtl` is supported for alignment, flex, grid and block
  margins, but bidi reordering stays within inline box boundaries.
- Subgrid (laid out as `none`), masonry, multi-column, `flex-wrap: balance`, CSS Align for
  block containers, `text-wrap: balance`, `text-transform` widths, `shape-outside` (ignored by
  design), containing blocks formed by positioned inline boxes, fragmentation.
- Table captions share the table fragment's border box (painters should not draw the table
  border around captions); column / column-group fragments are not emitted.
- The cache keys only independent formatting contexts; in-flow blocks inside a BFC are
  re-laid out with their formatting context.
