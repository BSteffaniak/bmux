# bmux_build_flavour

Release build flavours of one cargo executable, chosen at build time (`bmux-flavour`):

| Flavour | What it does |
| --- | --- |
| `speed` (default) | Profile-guided optimization: an instrumented build, a training run, `llvm-profdata merge`, then a build that uses the profile |
| `lean` | Hot-code ordering: a build with symbols, a training run under callgrind, a relink of the final target with the executed functions first (`lld --symbol-ordering-file`), then strip |
| `plain` | An ordinary release build, and the fallback |

```sh
bmux-flavour build --flavour speed --train '"$BIN" some workload' -- build --release -p my_cli --bin my
```

The training commands run with `sh -c`, `$BIN` set to the executable under training. Every
missing or failed piece falls back to `plain` with a warning, or fails with `--strict`:

- `llvm-profdata` of rustc's LLVM (major version) is missing: `$LLVM_PROFDATA`, rustup's
  `llvm-tools` component, then `PATH`;
- every training command failed, or training wrote no raw profile (a process killed by a
  signal writes none) or an empty one;
- a profile given with `--profile` cannot be read;
- the profile-use build failed, or did not apply the profile: the check needs the
  executable's `.text.hot` section (`-z keep-text-section-prefix`) to hold a share of its
  code, which a stale or foreign profile does not reach. Only ELF executables have that
  section: on macOS and Windows a stale or foreign profile goes unnoticed, and the build's log
  says that it was not checked;
- for `lean`: not Linux, no valgrind, a linker other than lld, no symbol table, or the hottest
  functions not found at the start of `.text` after the relink.

The flavour's label (`speed`, `lean`, `plain`, `plain (fallback from speed: …)`) reaches every
compilation in an environment variable (`--label-env`, default `BMUX_BUILD_FLAVOUR`) for the
program to report with `option_env!`.

`bmux-flavour profile ... -- CARGO ARGS` only trains, and prints `RUSTFLAGS=...` and the label
as `KEY=VALUE` lines for a release pipeline whose own step builds with the same cargo
arguments (`>> "$GITHUB_ENV"`); `bmux-flavour check speed EXE` checks the result.

Both builds of a flavour must see the same cargo profile settings: a `CARGO_PROFILE_*`
override changes every symbol's hash, and then no function finds its profile (the check
catches it). Builds go to `<target>/flavour/{gen,use,lean}`; plain builds use the regular
target directory. `speed` costs about two release builds plus the training; `lean` one
release build, the callgrind training and a relink of the final target.
