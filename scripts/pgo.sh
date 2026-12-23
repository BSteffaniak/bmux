#!/usr/bin/env bash
# Profile-guided build of a cargo binary (opt-in, not the default): an instrumented build, a
# training run, `llvm-profdata merge`, then a build optimized with the profile whose hot code
# the linker groups (`-z keep-text-section-prefix` keeps `.text.hot` / `.text.unlikely` apart;
# lld orders functions by the profile's call graph). Run it in the dev shell (`nix develop`),
# which provides llvm-profdata of rustc's own LLVM.
#
#   scripts/pgo.sh <name> '<training command, $BIN is the instrumented binary>' -- <cargo args>
#
# The cargo args must build exactly one executable (a `--bin`, `--example` or `--test`
# target); `--no-run` is added for tests. Builds go to target/pgo/<name>-gen and
# target/pgo/<name>-use, so the regular target directory is left alone; the profile is
# target/pgo/<name>.profdata and the optimized binary's path is printed last. Both builds must
# see the same cargo profile and environment apart from RUSTFLAGS (a `CARGO_PROFILE_*` override
# changes every symbol's hash, and then no function finds its profile); set such overrides
# before running the script. PGO_USE_FLAGS replaces the optimized build's extra flags
# (default: the text section prefixes above; empty: one `.text`). Example, the page
# bench trained on its own pages:
#
#   scripts/pgo.sh html 'for p in react-todomvc preact-todomvc vue-todomvc router virtual-list \
#       chart.js d3 mermaid blank-pages; do (cd packages/html && "$BIN" --child "$p" 1); done' \
#       -- test --release -p bmux_html --features native,bmux_js --test bench_engines
set -euo pipefail

name=$1
train=$2
shift 2
[ "$1" = "--" ] && shift
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
base="${CARGO_TARGET_DIR:-$root/target}/pgo"
raw="$base/$name-raw"
profile="$base/$name.profdata"
mkdir -p "$base"

no_run=()
if [ "$1" = test ]; then
  no_run=(--no-run)
fi

# The executable a cargo build produced (its last compiler-artifact with one).
build() {
  local target=$1 flags=$2
  shift 2
  CARGO_TARGET_DIR="$target" RUSTFLAGS="${RUSTFLAGS:-} $flags" \
    cargo "$@" "${no_run[@]}" --message-format=json-render-diagnostics |
    grep '"executable":"' | tail -n 1 | sed 's/.*"executable":"\([^"]*\)".*/\1/'
}

rm -rf "$raw"
start=$SECONDS
gen=$(build "$base/$name-gen" "-Cprofile-generate=$raw" "$@")
echo "instrumented build: $((SECONDS - start)) s, $gen" >&2
start=$SECONDS
BIN="$gen" bash -c "$train" >/dev/null
llvm-profdata merge -o "$profile" "$raw"
echo "training and merge: $((SECONDS - start)) s, $profile" >&2
start=$SECONDS
use=$(build "$base/$name-use" \
  "-Cprofile-use=$profile ${PGO_USE_FLAGS--Clink-arg=-Wl,-z,keep-text-section-prefix}" \
  "$@")
echo "optimized build: $((SECONDS - start)) s" >&2
echo "$use"
