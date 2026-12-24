# bmux_html_parser

An owned, dependency-free WHATWG HTML parser: encoding sniffing and decoding, the tokenizer,
the tree builder, fragment parsing and the HTML serialization algorithm, written against the
HTML Living Standard (December 2026 edition, including processing instructions in HTML and the
`select` parser changes that removed the "in select" insertion modes).

It is the parser for the owned web engine (`docs/engine-plan.md` in trowser): it builds
through a [`TreeSink`] so it can target `bmux_dom` and the `bmux_html` simulator. It is not
yet wired into `bmux_html`.

## Pipeline

| Stage | Module | Notes |
| --- | --- | --- |
| Encoding | `encoding` | BOM sniffing, transport hint, the `<meta>` prescan and *get an XML encoding*; every label of the Encoding Standard; exact decoders for UTF-8, UTF-16LE/BE, all 28 single-byte encodings (windows-1252, ISO-8859-x, KOI8, IBM866, macintosh, ...), x-user-defined and replacement, all with replacement error handling and streaming state. |
| Tokenizer | `tokenizer` | All 84 states, the full named character reference table (2231 entries, generated), numeric reference fix-ups, CDATA in foreign content, processing instructions, parse errors with standard codes and line/column positions. Resumable at every character. |
| Tree builder | `tree_builder` | All 21 insertion modes, the adoption agency algorithm, foster parenting, the list of active formatting elements (Noah's Ark), templates, foreign content with SVG / MathML name adjustments and integration points, quirks / limited-quirks detection, form element pointer, `<script>` pauses, fragment parsing with a context element. Elements nest at most `MAX_DEPTH` (512) deep: what opens below that is inserted beside its parent, as other browsers do, and the end tags still match as written. |
| Sink | `TreeSink`, `Dom` | `TreeSink` is the build interface; `Dom` is an owned arena tree (also running the `option` / `select` children-parsed steps that keep `selectedcontent` in sync). |
| Serializer | `serialize` | The HTML fragment serialization algorithm (`innerHTML` / `outerHTML`) over any `SerializeTree`. |

## Usage

```rust
use bmux_html_parser::{Dom, ParseOpts, ParseStatus, Parser, QualName, parse_fragment};
use bmux_html_parser::serialize::{SerializeOpts, serialize_children};

// Stream bytes in any pieces.
let mut parser = Parser::new(Dom::new(), ParseOpts::default());
let _ = parser.feed(b"<!DOCTYPE html><title>Hi</title><p>One");
let _ = parser.feed(b"<p>Two");
while let ParseStatus::Script(_) = parser.finish() {}
let dom = parser.into_sink();

// innerHTML-style fragment parsing.
let (frag, root) = parse_fragment(Dom::new(), &QualName::html("tr"), &[], "<td>a<td>b", ParseOpts::default());
assert_eq!(serialize_children(&frag, root, SerializeOpts::default()), "<td>a</td><td>b</td>");
```

### Scripts

With `TreeBuilderOpts::scripting_enabled`, the parser returns `ParseStatus::Script(handle)`
after each `</script>` (HTML and SVG). The caller runs the script, may call
`Parser::document_write` to insert markup at the insertion point, then `Parser::resume`.
Without scripting, `<noscript>` parses as markup.

### Encodings

`Parser::feed` sniffs the encoding (BOM, `ParseOpts::transport_encoding`, a prescan of the first
`prescan_bytes`, default `default_encoding` = windows-1252). While the confidence is tentative
the parser tokenizes the ASCII prefix before decoding anything else, so a later
`<meta charset>` can switch decoders in place; if non-ASCII bytes were already decoded,
`Parser::reparse_required` names the encoding to reparse with. `Parser::feed_str` takes
already-decoded text. The multi-byte CJK encodings (GBK, gb18030, Big5, EUC-JP, ISO-2022-JP,
Shift_JIS, EUC-KR) are recognised by label but decode as windows-1252.

## Conformance

The suites live under `tests/data`:

* `html5lib-tests/tokenizer` (html5lib-tests, MIT): **14084 / 14084** runs pass, checking tokens
  *and* parse error codes with line / column. Each test runs once per initial state, whole and
  fed one character at a time. 8 tests are not applicable: 4 contain lone surrogates, which
  Rust strings cannot hold (the parser's input is Unicode scalar values; decoders never produce
  them), and 4 `xmlViolation` tests expect the infoset coercion of §13.2.9 rather than parser
  output.
* `html5lib-tests/tree-construction` (maintained in web-platform-tests
  `html/syntax/parsing/resources`, BSD-3-Clause): **3898 / 3898** runs pass, covering document
  and fragment tests, scripting off and on (tests without `#script-on` / `#script-off` run in
  both), each parsed whole and fed one character at a time. The 6 tests in `scripted_*.dat`
  expect scripts to execute and need a script engine; they are reported, not run.
* `html5lib-tests/encoding`: **82 / 82** encoding-detection tests pass.

Plus API tests (`tests/api.rs`) for byte streaming, UTF-16, prescan / late `<meta>` switching
and reparse, script pauses with `document.write`, fragments, serialization escaping, round trips
and error positions, and unit tests in each module.

Run them with `cargo test -p bmux_html_parser`.

## Performance

The tokenizer scans runs of ordinary characters bytewise and copies them as slices; token
buffers are reused, and characters never allocate (tags allocate their name and attribute
list). `tests/bench.rs` asserts that with a counting allocator. Known element names are static
(`LocalName`), so element creation allocates no name.

Throughput on a generated 32 MiB article-style document (text, links, entities, tables, SVG,
comments, scripts), release build, one core of a shared developer machine:

| Stage | Throughput |
| --- | --- |
| Tokenizer alone | ~135–185 MiB/s |
| Tree builder with a links-only sink | ~65–95 MiB/s |
| Full parse to `Dom` from bytes (sniff, decode, tokenize, build) | ~27–35 MiB/s |

Reproduce with `cargo test --release -p bmux_html_parser --test bench -- --ignored --nocapture`.

## Fuzzing

`fuzz_parse` is a never-panic entry point; the `html_parser` target in the repository's
`fuzz/` workspace runs it and checks that streaming bytes in two pieces builds the same tree as
parsing them at once: `cargo +nightly fuzz run --fuzz-dir fuzz html_parser`.

## Not implemented

* The Sanitizer API's parser sanitizer configuration, declarative shadow roots, template
  `for` patching (insertion markers), custom element construction during parsing and
  speculative parsing: they belong to the DOM / script layers and are accepted by the
  standard's hooks but not acted on here (templates always parse into their contents).
* Exact decoding of the multi-byte CJK encodings.

## Refreshing vendored data

* `tests/data/html5lib-tests/tokenizer`, `encoding`, `LICENSE`: copy from
  <https://github.com/html5lib/html5lib-tests>.
* `tests/data/html5lib-tests/tree-construction/*.dat` and `LICENSE.md`: copy from
  web-platform-tests `html/syntax/parsing/resources/` and `LICENSE.md`.
* `tests/data/entities.json`: <https://html.spec.whatwg.org/entities.json>.
* `tests/data/encoding/encodings.json` and `indexes/index-*.txt`:
  <https://encoding.spec.whatwg.org/> (`encodings.json`, single-byte indexes).

Then regenerate the committed tables:

```text
cargo test -p bmux_html_parser --test generate -- --ignored
```

which rewrites `src/tokenizer/entities.rs` and `src/encoding/tables.rs`.
