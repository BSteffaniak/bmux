# Width engine compatibility data

`width_data.rs` is checked in. Building, testing, and packaging BMUX never run
the generator or need the reference crate. The generator is a
migration/verification tool for the Unicode 18 narrow-width policy from
unicode-width 0.2.3 (upstream commit
`f8c8b20d0ef0102dc4c136bcd5a1b39d2aef8a69`). BMUX uses neither the CJK
ambiguous-wide API nor the Rust trait extension surface.

To reproduce or audit the data, copy the pinned crate's `src/` directory
(`unicode-width-0.2.3.crate` from crates.io; `src/gen/tables.rs` SHA-256
`c1bf9694c5547a979b820505f0ffd637b71f2e0c3f2b341419c06e575dae9744`,
`src/lookup.rs` SHA-256
`ddd04e3fe8cd9860b3f5033892a87bc0a09016d8007a6d0f58e9a17068dcdb08`) into a
temporary directory and add this directory's `generate.rs` to it as
`bmux_generate.rs`. Run `rustc --edition 2021 -O bmux_generate.rs -o generate`
there (the reference crate uses edition 2021), then
`./generate > candidate.rs`. Compare the candidate byte for byte with
`src/width_data.rs`. Use a temporary file: generation must succeed before replacing data.

The generator discovers reachable right-to-left suffix states, partitions
scalars by their signed width adjustment and next state in *all* those states,
and deduplicates pages of scalar classes. It verifies the resulting two-level
lookup for every Unicode scalar in every reachable state against the reference.
Equality of the start state and every transition implies the same raw width for
every scalar sequence, not just the emoji fixtures. Raw width is not always cell
occupancy: Khmer U+17D8 has raw width three; BMUX caps a single cell leader at
two. The BMUX control, segmentation and clipping policy is applied separately,
as before.

`src/compatibility.rs` adapts all 35 narrow-width behavioral tests from the
pinned crate, including exhaustive scalar consistency and variation-selector
loops. `tests/emoji-test.txt` is its complete Unicode 18 (Emoji 18.0) fixture.
Reference-derived material and tests retain upstream licensing notices in
`licenses/`; the emoji fixture retains its Unicode notice. When updating the
baseline, review Unicode version, licenses, behavior and fixture changes
together rather than blindly refreshing expected widths.
