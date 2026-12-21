# Extended grapheme oracle

This isolated Cargo workspace depends only on an exactly pinned registry crate
(unicode-segmentation 1.14.0, Unicode 18.0.0). The BMUX test suite reads frozen
data and does not depend on this tool. From this directory:

```sh
cargo test --locked
cargo run --quiet --locked | cmp - ../../packages/unicode-segmentation/tests/fixtures/oracle-1.14.0.txt
```

The first command runs the candidate's integration assertions against the pinned
implementation via a two-function adapter. The second reproduces the
deterministic corpus without overwriting the baseline. Its 4,096 rows encode
input scalars and **original UTF-8 byte starts**, not code-point indices.
Baseline SHA-256 (regenerated with 1.14.0 for Unicode 18; the 1.13.3 / Unicode 17
baseline was `c9551002e4146a5fe88bae7d4896e5fb22304b04aee2ead2f2899b3401bc4695`):
`68f37339caea59165f4a1dc8a8a36cdbbef26d019404a97ddf772c965c8c8e90`.

## Fixture provenance

Files live in `packages/unicode-segmentation/tests/fixtures/`:

- [GraphemeBreakTest.txt](https://www.unicode.org/Public/18.0.0/ucd/auxiliary/GraphemeBreakTest.txt), Unicode 18.0.0, SHA-256 `b0cf047ee94485bbdc846de2b902f5f8a815f6b674f9d04223cddadd91c9df31`. This is also the source of upstream `TEST_SAME` and `TEST_DIFF`; only extended mode applies here.
- [emoji-test.txt](https://www.unicode.org/Public/18.0.0/emoji/emoji-test.txt), Emoji 18.0, SHA-256 `8f3735cda1f92a779d78af67cf86066bb1f07143dc22f2ac29394d9bc57ab21a`. All statuses are exercised, including components.
- [Unicode license](https://www.unicode.org/license.txt) in `LICENSE-UNICODE`; original fixture headers retained.
- Additional extended-grapheme cases adapted from `tests/test.rs` in [unicode-segmentation 1.13.3](https://crates.io/crates/unicode-segmentation/1.13.3), Copyright 2012–2015 The Rust Project Developers. `COPYRIGHT`, `LICENSE-MIT` and `LICENSE-APACHE` copied from that distribution. Word, sentence, legacy grapheme and chunked cursor APIs are not part of the replacement surface.
