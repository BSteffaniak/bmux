# Terminal conformance corpora

Each directory here is one corpus, run by `tests/conformance.rs`. Its
`SOURCE.toml` names
the adapter that reads it, its licence (SPDX) and, for vendored corpora, the
upstream URL,
revision and path plus the licence file kept beside it. `expectations.toml`
lists the checks
bmux is known to fail, each naming its reason.

Run `cargo nextest run -p bmux_terminal_grid --test conformance`; `BMUX_BLESS=1`
rewrites
the expectations (keeping reasons) and the parser-trace goldens from the current
results.
