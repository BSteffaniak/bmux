# Style index experiment — retain foldhash

`candidate.patch` is the tested private replacement, **not applied**. It compacts each color into 24 payload bits and two tag bits; bits 52–58 hold the seven flags. The key is lossless, not the hash. The standard library's independently seeded `HashMap` hashes that key; predictable SGR values are not used as bucket hashes. Map iteration is not used. `Style::hash` still writes the same two packed words and the serialized style vector still determines IDs. This does not bound the number of distinct styles a process can emit.

## Measurements

Local Apple M5 Pro, Darwin 27.2.0 arm64, direnv Nix cargo/rustc 1.99.1, workspace release profile, base a6adfab08a10. Each batch creates and drops a palette and makes 4096 intern calls. `tiny` cycles four RGB colors; `indexed` cycles 64 RGB colors (not ANSI indexed colors); `churn` inserts 4096 distinct RGB colors. Fixtures are unchanged across legs. Rows show medians across three independent process runs except allocations, measured once per workload and leg.

| Workload | Instructions, millions/ref → candidate | Allocation calls / requested bytes per batch | p99 µs/batch, ref → candidate |
|---|---:|---:|---:|
| tiny | 409.4 → 436.3 | 8 / 568 → 7 / 527 | 76.3 → 97.8 |
| indexed | 420.9 → 447.7 | 16 / 9240 → 15 / 8239 | 97.8 → 178.4 |
| churn | 1044.1 → 1160.7 | 28 / 589896 → 27 / 524383 | 273.8 → 289.8 |

`reference.txt` and `candidate.txt` contain every sample. Instructions are whole-process retired instructions for 512 batches, not CPU time. Allocation deltas exclude fixture construction; the allocation executable alone installs the workspace counting allocator. The latency executable times 512 individual batches after 32 warmups. The shared machine was not isolated; tails are noisy, not proof of a precise slowdown. The instruction ranges do not overlap and the candidate costs more in all three workloads. Lower allocation traffic does not justify switching. Real terminal replay tails and other architectures remain unverified; no claim of a runtime win.

## Commands and order

From the repository root in the configured Nix shell:

```sh
cargo test --offline --locked -p bmux_terminal_grid --lib style::tests::
# Original: 2 passed. After adding the packed-word fixture: 3 passed.
cargo build --release --locked --offline -p bmux_terminal_grid --example style_palette_benchmark --example style_palette_allocations
mkdir -p /tmp/grid65-ref
cp "$CARGO_TARGET_DIR"/release/examples/style_palette_{benchmark,allocations} /tmp/grid65-ref/
bash packages/terminal-grid/docs/style-index/measure.sh /tmp/grid65-ref
```

Reference behavior, release executables and measurements were frozen before editing the index. Existing tests exercise duplicate first IDs, deserialization, clone-on-write and wire shape. The new fixture checks individual attribute bits, color tags and payloads, and default words. The release build and measurement commands above were repeated on the candidate, with `grid65-cand` instead of `grid65-ref`. Both builds and all measurement lanes passed. The candidate was saved as a unified diff and the reference restored. The recorded measurement script was copied unchanged from `/tmp/grid65-measure.sh`.

```sh
cargo clippy --locked --offline -p bmux_terminal_grid --all-targets -- -D warnings
cargo nextest run --locked --offline -p bmux_terminal_grid --no-fail-fast
# Both legs: clippy passed, 255 passed / 0 skipped.
cargo fmt -p bmux_terminal_grid -- --check
CARGO_NET_OFFLINE=true cargo machete --with-metadata packages/terminal-grid
git diff --check -- packages/terminal-grid
patch --dry-run -p1 < packages/terminal-grid/docs/style-index/candidate.patch
# Restored tree: all passed; no unused package dependencies.
```

No dependency edits are appropriate now. If a future candidate clears the gates, remove the package's direct `foldhash` declaration, remove the root workspace declaration only if unused, and regenerate the affected lockfiles (retain any transitive use). No workspace build, global nextest, remote run or deployment was performed.
