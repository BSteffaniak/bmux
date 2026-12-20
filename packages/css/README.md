# bmux_css

An owned, backend-neutral CSS engine for BMUX: CSS Syntax Level 3, Selectors
Level 4, the cascade, and typed computed values. It knows nothing about
terminals or any document model; hosts expose their tree through the
`selectors::Element` / `stylist::StyledElement` traits and read
`properties::ComputedValues`. No third-party runtime dependencies.

## Modules

- `syntax`: tokenizer (all token types, escapes, preprocessing, spans and
  line/column), component values, stylesheets, rule lists, declaration lists,
  block contents (nesting), `style` attributes, `An+B`, byte-stream decoding
  (BOM / protocol / `@charset` / environment), and serialization.
- `selectors`: Selectors Level 4 parsing, specificity, right-to-left matching
  with backtracking, `:is` / `:where` / `:not` / `:has`, `nth-*` with `of S`,
  state, form, link, `:lang`, `:dir`, `:scope`, pseudo-elements, and a
  counting bloom filter for descendant matching.
- `media`, `supports`: Media Queries Level 4 (range syntax, three-valued
  logic) against a `Device`; container conditions with size features and
  `style()`; `@supports` with declarations, `selector()`, `font-format()`,
  `font-tech()`.
- `stylesheet`: rules for style (with nesting), `@media`, `@supports`,
  `@layer`, `@container`, `@import` (resolved by a host `ImportResolver`),
  `@namespace`, `@font-face`, `@keyframes`, `@property`, `@page`,
  `@starting-style`.
- `values`, `properties`: math functions with unit algebra, all length units,
  CSS Color 4/5 colours, custom properties with `var()` fallback and cycle
  detection, a macro-generated longhand table (~170 longhands including
  logical ones), shorthands, and `ComputedValues` split into shared inherited
  and reset structs.
- `cascade`, `stylist`: origins, importance, layers (`revert`,
  `revert-layer`), style attribute and presentational hints; rule indexing by
  id / class / tag; whole-tree restyle with invalidation hints for class, id,
  attribute, state and child-list changes; style sharing for identical inputs.
- `ua`: a default HTML user-agent stylesheet from the HTML Standard's
  rendering section.
- `math`: deterministic elementary functions (no platform libm).

## Conformance

The `tests/css-parsing-tests/` directory vendors
[css-parsing-tests](https://github.com/SimonSapin/css-parsing-tests)
(commit `203ce36`, CC0), also used by WPT. `cargo test -p bmux_css --test
css_parsing_tests` runs every suite:

| Suite | Result |
| --- | --- |
| component_value_list, one_component_value | 60/60 |
| declaration_list, blocks_contents, one_declaration | 44/44 |
| one_rule, rule_list, stylesheet, stylesheet_bytes | 73/73 |
| An+B | 128/128 |
| colour suites (hex, keywords, rgb/hsl/hwb, lab/lch/oklab/oklch, color(), color 5) | 8061/8061 |
| **Total** | **8366/8366 (100%)** |

Notes on the suites:

- They expect `<unicode-range-token>` from the 2014 tokenizer. That is a
  tokenizer option (`TokenizerOptions::unicode_range_tokens`), off by default
  as in the current specification (it would break selectors like `u+a`);
  `@font-face` re-tokenizes its `unicode-range` descriptor with it on.
- Declarations keep surrounding whitespace in the syntax layer, as the suites
  expect; property grammars skip it.
- Colour serialization rounds to six decimals (half up), matching the
  reference serializations.

To refresh: replace the JSON files with those of a newer upstream commit and
update the commit above.

## Shadow DOM

`Stylist::set_scoped_stylesheets` gives each shadow tree its own author sheets
(by the shadow root's opaque id). Elements report their tree through
`StyledElement::shadow_scope` / `own_shadow_scope`, `style_children` (flat-tree
order, so slotted elements inherit from their slot) and the `Element` hooks
`is_featureless`, `assigned_slot`, `containing_shadow_host` and `has_part`.
A shadow tree's rules style only that tree; user-agent rules reach every tree.
`:host`, `:host()` and `:host-context()` match the featureless host (from its
own tree's sheets), `::slotted()` slotted elements (from the slot's tree) and
`::part()` parts of nested trees (from the outer tree), with the CSS Cascade 4
tree contexts deciding between trees (outer wins for normal declarations,
inner for `!important`).

## Known gaps

- Stylesheet decoding supports UTF-8, UTF-16LE/BE, windows-1252 (and its
  latin1 / ascii labels), ISO-8859-2 and ISO-8859-5; other WHATWG labels are
  treated as unknown.
- Not modelled: `@scope`, `@counter-style`, `@font-feature-values`,
  `exportparts`, pseudo-elements of `::slotted()` / `::part()` subjects, animations and transitions (keyframes are parsed but not applied),
  relative colour syntax, typed `@property` values (only `inherits` and
  `initial-value` are honoured), `filter`, `clip-path`, masks, multi-column
  rules, and the individual `translate` / `rotate` / `scale` properties.
- Invalidation is conservative: dependencies inside `:has()` restyle the
  whole document, and child-list changes restyle the parent's subtree when
  structural selectors exist.
- Font metrics for `ex`, `ch`, `cap` and `ic` are approximations unless the
  host installs a `FontMetricsProvider`.
