# Vendored resvg test suite subset

A curated subset of the [resvg](https://github.com/linebender/resvg) test suite
(`crates/resvg/tests`, commit `d08bae066591076d8a77abf5b834ad19b91ea9c2`), dual licensed
MIT / Apache-2.0 (see `LICENSE-MIT` and `LICENSE-APACHE`). The reference PNGs are resvg's
own renderings at 300 px wide, checked by its authors against browsers; where resvg lags
the specification (for example CSS Color 4 syntax) the reference shows resvg's behaviour.

Included: every `shapes`, `structure` (except `image`), `painting`, `paint-servers` and
`masking` test; the `filters` tests except the lighting, turbulence, convolution,
displacement and `feImage` primitives; and the `text` tests for `text`, `tspan`,
`textPath`, `tref`, `text-anchor`, `letter-spacing`, `word-spacing`, `font-size`,
`font-weight`, `dominant-baseline`, `baseline-shift` and `text-decoration`.

`fonts/` holds Noto Sans Regular and Bold (OFL, `Noto-LICENSE-OFL.txt`); `resources/`
holds the images and style sheets some tests reference.

`passing.txt` lists the tests `bmux_svg` currently passes (see `tests/resvg_suite.rs`
for the comparison rules).

## Refreshing

1. Check out resvg and note the commit.
2. Copy `crates/resvg/tests/tests/<category>/<feature>/*.{svg,png}` for the directories
   listed above into `tests/`, plus `crates/resvg/tests/resources/*` and the two fonts.
3. Update the commit above, then run
   `BMUX_SVG_UPDATE_PASSING=1 cargo test -p bmux_svg --release --test resvg_suite` and
   review the change to `passing.txt`.

To run the whole upstream suite instead, point `BMUX_SVG_RESVG_DIR` at
`<resvg>/crates/resvg/tests`.
