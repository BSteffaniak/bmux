# bmux_js

An owned ECMAScript engine for BMUX, written from the ECMA-262 specification with no
third-party engine crates. It is being built to replace QuickJS behind `bmux_html`'s
`ScriptEngine` seam (Track C of the owned-engine plan).

## Unicode data

`src/unicode/tables.rs` is generated from Unicode Character Database 17.0.0 by
`tools/generate_unicode.rs`. The raw files are not vendored; `tools/ucd-SHA256SUMS` pins
their digests. To regenerate:

```sh
mkdir ucd && cd ucd
for f in extracted/DerivedGeneralCategory.txt Scripts.txt ScriptExtensions.txt \
         PropertyValueAliases.txt PropertyAliases.txt PropList.txt CaseFolding.txt \
         UnicodeData.txt SpecialCasing.txt DerivedCoreProperties.txt emoji/emoji-data.txt; do
  curl -sfO "https://www.unicode.org/Public/17.0.0/ucd/$f"
done
sha256sum -c ../packages/js/tools/ucd-SHA256SUMS
cd .. && BMUX_JS_UCD_DIR=$PWD/ucd cargo test -p bmux_js --test generate_unicode -- --ignored
```
