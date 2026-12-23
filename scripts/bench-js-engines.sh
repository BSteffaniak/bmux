#!/usr/bin/env bash
# Runs a command (normally a bmux_js bench) with the comparison engines and profilers of the
# engine performance plan pinned through this flake's nixpkgs:
#
#   scripts/bench-js-engines.sh cargo test --release -j 6 -p bmux_web_api \
#     --features quickjs,bmux_js --test bench_engines -- --compare
#
# It exports BMUX_BENCH_NODE (node, run with --jitless), BMUX_BENCH_QJS (QuickJS-ng),
# BMUX_BENCH_BOA (Boa), BMUX_BENCH_PERF (perf, for page profiles) and BMUX_BENCH_VALGRIND
# (valgrind, for `--hot-code`'s callgrind runs), then runs the command in
# the flake's dev shell. Hermes and JavaScriptCore are not packaged in nixpkgs: build them
# locally and set BMUX_BENCH_HERMES / BMUX_BENCH_JSC to their command-line hosts (`hermes`, and
# `jsc`, which the harness runs with --useJIT=false); the harness skips engines it cannot find.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

store_path() {
  nix build --no-link --print-out-paths --inputs-from "$root" "nixpkgs#$1" | head -n 1
}

export BMUX_BENCH_NODE="${BMUX_BENCH_NODE:-$(store_path nodejs_22)/bin/node}"
export BMUX_BENCH_QJS="${BMUX_BENCH_QJS:-$(store_path 'quickjs-ng^bin')/bin/qjs}"
export BMUX_BENCH_BOA="${BMUX_BENCH_BOA:-$(store_path boa)/bin/boa}"
export BMUX_BENCH_PERF="${BMUX_BENCH_PERF:-$(store_path perf)/bin/perf}"
export BMUX_BENCH_VALGRIND="${BMUX_BENCH_VALGRIND:-$(store_path 'valgrind^out')/bin/valgrind}"

exec nix develop "$root" -c "$@"
