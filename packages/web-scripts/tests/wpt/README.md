# Vendored web platform tests

Copied unmodified from [web-platform-tests](https://github.com/web-platform-tests/wpt) at
revision `3a047195e4f0495c684b970a61523c9f66ccafad` (BSD 3-Clause, see
`LICENSE.md`): the
`*.any.js` files and the scripts they name, from `streams/`,
`encoding/streams/`,
`compression/`, `fetch/api/`, `FileAPI/` and `xhr/formdata/`, and all of
`dom/traversal/` with the files it names, under the same
paths. `harness.js` and `mod.rs` are ours: the
part of
`testharness.js` that these need, and what the tests of `bmux_js_host` and
`bmux_html` use
to run them.

Not copied:

- `streams/transferable/` and `streams/readable-streams/owning-type*.any.js`: streams cannot
  be transferred, and the type `"owning"` is only a proposal.
- `idlharness` files, which need the interface definitions and their parser.
- Those of `compression/` that use the library `pako` (`compression-including-empty-chunk`,
  `compression-large-flush-output`, `compression-multiple-chunks`, `compression-stream`) or
  a media file (`compression-output-length`).

- Those of `fetch/`, `FileAPI/` and `xhr/` that need the tests' server or a document. (The
  harness itself answers the forms' `echo-content.py`.)

- Of `dom/traversal/`: `NodeIterator.html`, `NodeIterator-removal.html` and `TreeWalker.html`,
  which need documents of `document.implementation`, and
  `TreeWalker-acceptNode-filter-cross-realm-null-browsing-context.html`, which loads a frame.

To refresh, download each path from
`https://raw.githubusercontent.com/web-platform-tests/wpt/<revision>/<path>`
over the file here,
update the revision above, and run `cargo test -p bmux_js_host --test
web_streams --test fetch` and
`cargo test -p bmux_html --features native,bmux_js,simulator --test
web_streams --test web_dom`.
