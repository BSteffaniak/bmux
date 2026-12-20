# Unicode 17.0.0 data

`17.0.0/` holds unmodified copies of the Unicode Character Database files the generator reads
(from <https://www.unicode.org/Public/17.0.0/ucd/>, `emoji/` for `emoji-data.txt`), with
`SHA256SUMS` recording their digests. `LICENSE.txt` is the Unicode License v3 covering the data
and the tables derived from it.

`tests/generate_tables.rs` turns them into `src/tables/ucd.rs`:

```sh
cargo test -p bmux_text --test generate_tables                       # check the tables are fresh
cargo test -p bmux_text --test generate_tables -- --ignored regenerate  # rewrite them
```

To move to a new Unicode version, replace the files (and `SHA256SUMS`), regenerate, and refresh
the conformance files in `tests/data` from the same version.
