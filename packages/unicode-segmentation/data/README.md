# Unicode 18.0.0 grapheme properties

`18.0.0/` contains unmodified copies from the Unicode Consortium:

- [GraphemeBreakProperty.txt](https://www.unicode.org/Public/18.0.0/ucd/auxiliary/GraphemeBreakProperty.txt) — Grapheme_Cluster_Break.
- [emoji-data.txt](https://www.unicode.org/Public/18.0.0/ucd/emoji/emoji-data.txt) — Extended_Pictographic, including reserved code points explicitly marked in the file.
- [DerivedCoreProperties.txt](https://www.unicode.org/Public/18.0.0/ucd/DerivedCoreProperties.txt) — Indic_Conjunct_Break (InCB).
- [LICENSE.txt](https://www.unicode.org/license.txt) — Unicode License v3, applicable to the data and derived tables. The license URL is unversioned; the local copy is pinned by digest.

`18.0.0/SHA256SUMS` records SHA-256 hashes of the downloaded bytes, not an
upstream signature (check with `sha256sum -c SHA256SUMS` from `18.0.0/`).
`tests/generate_properties.rs` regenerates `src/properties.rs` (including the
`UNICODE_VERSION` constant) from these local files only:

```sh
cargo test -p bmux_unicode_segmentation --test generate_properties                       # check the table is fresh
cargo test -p bmux_unicode_segmentation --test generate_properties -- --ignored regenerate  # rewrite it
```

The Rust build reads the generated source; no generator or network access is
needed. To move to a new Unicode version, add a `<version>/` directory with the
same files and `SHA256SUMS`, bump `VERSION` in the generator, regenerate, and
refresh `tests/fixtures/` (GraphemeBreakTest.txt, emoji-test.txt and the oracle
corpus from `tools/grapheme-oracle`) from the same version.

The table shares identical 256-code-point pages. Page IDs follow first
occurrence in ascending code point order. Unlisted properties default to Other,
No and None, respectively. The Rust test in `tools/verify_properties.rs`
independently parses the raw inputs into a flat reference and checks the
production lookup on every Unicode scalar; it runs as part of
`cargo test -p bmux_unicode_segmentation`.
