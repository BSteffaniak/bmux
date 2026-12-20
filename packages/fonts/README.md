# bmux_fonts

Owned, pure-Rust font handling for BMUX: bundled font presets, OpenType parsing,
shaping, glyph rendering, WOFF / WOFF2 decoding and system font discovery. It
replaces `ab_glyph`, `fontdb` and `skrifa` in the workspace.

## Features

| Feature | Adds |
| --- | --- |
| (always) | Parsing, outlines, variations, colour glyphs, shaping, rasterization |
| `bundled-nerd-fonts` | Embedded JetBrainsMono Nerd Font faces for `FontPreset::GhosttyNerd` |
| `woff` | WOFF 1.0 decoding (zlib through `switchy_deflate`) |
| `woff2` | WOFF 2.0 decoding (Brotli through `switchy_brotli`) |
| `system` | Platform font discovery and CSS font matching (`system::FontDatabase`) |
| `text` | `bmux_text::font::ShapingFont` for `text::TextFace` |

## Parsing (`Face`)

`Face::parse(data, index)` opens SFNT data or a TrueType collection face and
exposes metrics, `cmap` lookup (formats 0, 4, 6, 10, 12, 13 and 14 variation
sequences), names, `OS/2` / `post` style data, advances (with `HVAR` or `gvar`
phantom points), outlines and rasterization.

Tables: the table directory, `head`, `hhea`, `vhea`, `hmtx`, `vmtx`, `maxp`,
`name`, `OS/2`, `post`, `cmap`, `loca` / `glyf` (simple and composite),
`CFF ` and `CFF2` (Type 2 charstrings, `blend` / `vsindex`, CID fonts),
`kern`, `GDEF`, `GSUB`, `GPOS` (with feature variations), `fvar`, `avar`,
`gvar` (with IUP), `HVAR`, `MVAR`, `COLR` v0 / v1, `CPAL`, `sbix`,
`CBLC` / `CBDT`. Not implemented: the deprecated CFF `seac` accent form.

`decode_font(data, limit)` turns any supported container into SFNT bytes.

## Shaping (`shape`)

`shape(text, script, language, features, face) -> Vec<GlyphPosition>` returns
glyph ids, UTF-8 cluster offsets and advances / offsets in font units, in
visual order. `shape_directed` takes an explicit direction; `text::TextFace`
adapts both to `bmux_text`'s `ShapingFont` (scaled to px, logical order).

Implemented: all GSUB lookup types (1-8) and GPOS lookup types (1-9), lookup
flags and mark filtering sets, script / language system / feature selection,
user features with values and cluster ranges, feature variations, device-table
variation deltas, Arabic-style joining (Unicode 17 joining types, staged
`isol` / `fina` / `medi` / `init` / `rlig` / `calt`), the `kern` table fallback,
variation selectors, RTL mirroring, default-ignorable hiding and
HarfBuzz-compatible cluster formation.

Follow-ups (documented gaps): the Indic, Khmer, Myanmar, Thai / Lao,
Hangul-jamo and Universal Shaping Engine reordering models (those scripts use
the default model); Unicode normalization (decomposing characters the font
lacks, canonical mark reordering); Syriac `fin2` / `fin3` / `med2`; vertical
layout features; fallback mark positioning without `GPOS`.

### Conformance

`tests/shaping.tsv` is a corpus compared against HarfBuzz 12.1
(`hb-shape --no-glyph-names --utf8-clusters`) on the vendored fonts: Latin
ligatures and contextual alternates, Cyrillic, Greek, combining marks,
Turkish `locl`, and Arabic (joining, `rlig` lam-alef, marks, ZWNJ, tatweel,
Persian and Urdu). All 20 cases match exactly. Spot checks outside the corpus
also matched HarfBuzz on DejaVu Sans, Liberation Serif, FreeSerif and TeX Gyre
Heros (CFF), except Hebrew with marks and precomposed letters the font lacks,
which need normalization. To extend the corpus, append a
`font<TAB>script<TAB>lang<TAB>text<TAB>expected` line with `expected` from
`hb-shape` (the `shape` example prints the same format).

## Rendering

Outlines are drawn into any `OutlineSink`; `Face::rasterize` renders a glyph
with `bmux_raster::path`, the shared anti-aliased rasterizer (non-zero /
even-odd, exact horizontal coverage with 16 sub-scanlines, sub-pixel
positioning). Hinting is not applied (outlines render unhinted).

`color::render_color_glyph` renders `COLR` v0 and v1 glyphs (every paint
format, variable paints, clip boxes, all Porter-Duff and blend composite
modes) to RGBA. `Face::bitmap_glyph` returns `sbix` / `CBDT` images (PNG
bytes plus placement) for the caller to decode.

## WOFF and WOFF2

`woff::decode` inflates WOFF 1.0 tables with `switchy_deflate`. `woff2::decode`
(the first face) and `woff2::decode_face` (any face of a collection) decompress
the WOFF 2.0 table stream with `switchy_brotli`, parse the table and collection
directories, and rebuild the transformed `glyf` / `loca` and `hmtx` tables;
`woff2::decode_with` does the same with a caller's Brotli decompressor.
`decode_font` handles both containers.

## System fonts (`system`)

`FontDatabase::load_system_fonts` scans the platform directories: XDG data
dirs and every `<dir>` / `<include>` from `/etc/fonts/fonts.conf` and the
user's `fontconfig/fonts.conf` (parsed directly, no libfontconfig) on Linux;
`/System/Library/Fonts`, `/Library/Fonts` and `~/Library/Fonts` on macOS;
`%WINDIR%\Fonts` and the per-user fonts folder on Windows. Listings are
sorted (deterministic). Face metadata is parsed on the first query and Unicode
coverage per face only when fallback needs it. `query` implements the CSS
Fonts 4 matching algorithm (stretch, then style, then weight, with variable
axis ranges); `fallback` finds a face covering a code point.

## Presets

`FontPreset`, `EmbeddedFont`, `bundled_fonts_for_preset`,
`default_families_for_preset` and `register_preset_fonts` (into a
`FontDatabase`) keep the renderer presets; `DIAGRAM_FONT` is the bundled
diagram face shared by Mermaid measurement and SVG painting.

## Test data

`tests/fonts/` holds small OFL / Apache test fonts with their licenses:
Fira Code VF and Fira Code Symbol (OFL; variable `glyf` / `gvar` / `HVAR` /
`MVAR` / `avar`, and CFF), Noto Sans Arabic (OFL), Source Code Pro as WOFF and
as WOFF2 (OFL; the same release, the WOFF2 with transformed `glyf` / `loca`),
and `colr_1.ttf` from the COLR v1 test fonts (Apache-2.0). `tests/golden/`
pins a rasterized coverage mask and a COLR render checksum (regenerate with
`UPDATE_GOLDEN=1`). Unicode joining data lives in `data/17.0.0/` with a Rust
generator in `tests/generate_tables.rs`.
