#!/usr/bin/env bash
# Release build flavours (packages/build-flavour, `bmux-flavour`): `speed` (profile-guided,
# the default), `lean` (hot-code ordering, for a smaller resident executable) or `plain`.
# Run it in the dev shell (`nix develop`), which provides llvm-profdata of rustc's own LLVM
# and valgrind.
#
#   scripts/build-flavour.sh [--flavour speed|lean|plain] [--strict] [--install PATH]
#       [--target TRIPLE] bmux
#   scripts/build-flavour.sh [options] bench
#   scripts/build-flavour.sh [options] custom '<training command>'... -- <cargo args>
#   scripts/build-flavour.sh --profile-only [--strict] [--target TRIPLE] bmux
#
# `bmux` builds the CLI as published (`--features release`), trained on a few headless
# playbooks; `bench` builds bmux_html's page bench (tests/bench_engines.rs), trained on its
# pages. The flavour defaults to $BMUX_FLAVOUR, then `speed`. Anything missing or failed falls
# back to `plain` with a warning (or fails with --strict); the executable's path is printed
# last. Builds go to <target>/flavour/; `plain` uses the regular target directory.
#
# --profile-only trains a `speed` profile for a release step that builds on its own (the
# release workflow's `clippier dist build`, with the same cargo arguments) and prints the
# RUSTFLAGS and BMUX_BUILD_FLAVOUR lines for it, for `>> "$GITHUB_ENV"`; check that build
# with `bmux-flavour check speed EXE`.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

mode=build
options=()
target=()
plain=no
[ "${BMUX_FLAVOUR:-}" != plain ] || plain=yes
while [ $# -gt 0 ]; do
  case "$1" in
    --flavour)
      options+=("$1" "$2")
      if [ "$2" = plain ]; then plain=yes; else plain=no; fi
      shift 2 ;;
    --install | --profile) options+=("$1" "$2"); shift 2 ;;
    --strict | --keep-symbols) options+=("$1"); shift ;;
    --target) target=(--target "$2"); shift 2 ;;
    --profile-only) mode=profile; shift ;;
    *) break ;;
  esac
done
what=${1:?usage: scripts/build-flavour.sh [options] bmux|bench|custom ...}
shift

train=()
case "$what" in
  bmux)
    # Published builds do not contain the playbook plugin, so the training loads it as an
    # installed library. A library works only in a bmux of its own build: both take
    # BMUX_BUILD_ID, or this checkout's.
    if [ "$plain" = no ]; then
      packaged=$(python3 -B scripts/package-plugin.py --build --locked --release "${target[@]}" \
        --implementation-manifest plugins/playbook-plugin/Cargo.toml --component frontend \
        --artifact-id bmux_playbook_plugin-frontend \
        --install-root "${CARGO_TARGET_DIR:-$root/target}/flavour/training-plugins" | tail -n 1)
      # A plugin configured by its manifest needs the library named in it.
      export BMUX_TRAINING_PLUGIN="${CARGO_TARGET_DIR:-$root/target}/flavour/training-plugin.toml"
      for library in "$packaged"/*.dylib "$packaged"/*.so; do
        [ ! -f "$library" ] || { printf 'entry = "%s"\n' "$library"; cat "$packaged/plugin.toml"; }
      done >"$BMUX_TRAINING_PLUGIN"
      test -s "$BMUX_TRAINING_PLUGIN"
    fi
    # Each playbook in a sandbox of its own, as the playbook integration tests run them. The
    # one that counts the help's lines counts those of every plugin; published builds have fewer.
    play='d=$(mktemp -d); for x in config runtime data state logs; do mkdir -m 700 "$d/$x"; done;
      printf "[plugins.sources.\"bmux.playbook\"]\nsource = \"dynamic\"\nmanifest = \"%s\"\n" \
        "$BMUX_TRAINING_PLUGIN" >"$d/config/bmux.toml";
      sed "/help_overlay.scroll. equals=.96/d" "packages/cli/tests/fixtures/playbooks/$playbook.dsl" >"$d/run.dsl";
      export BMUX_CONFIG_DIR="$d/config" BMUX_RUNTIME_DIR="$d/runtime" BMUX_DATA_DIR="$d/data";
      export BMUX_STATE_DIR="$d/state" BMUX_LOG_DIR="$d/logs" BMUX_PLAYBOOK_ENV_MODE=clean;
      "$BIN" playbook run --json "$d/run.dsl"; status=$?; rm -rf "$d"; [ $status = 0 ] || exit $status'
    for playbook in echo_hello attach_sim_scrollback_selection attach_sim_pane_resize \
      attach_sim_help_overlay_scroll structured_reflow_scrollback; do
      train+=(--train "playbook=$playbook; $play")
    done
    # Startup, only together with a playbook: training in which every command fails is an
    # error, which this one must not hide.
    train+=(--train "playbook=echo_hello; $play"'
      "$BIN" --version && "$BIN" --help')
    # The arguments `clippier dist build` uses (clippier.toml [dist], release.yml build-args).
    cargo_args=(build --locked --profile release "${target[@]}" --package bmux_cli --bin bmux
      --no-default-features --features release)
    ;;
  bench)
    for page in react-todomvc preact-todomvc vue-todomvc router virtual-list chart.js d3 \
      mermaid blank-pages fetch-pages stream-pages event-pages socket-pages; do
      train+=(--train "cd packages/html && \"\$BIN\" --child $page 1")
    done
    cargo_args=(test --locked --release "${target[@]}" -p bmux_html --features native,bmux_js
      --test bench_engines)
    ;;
  custom)
    while [ $# -gt 0 ] && [ "$1" != -- ]; do train+=(--train "$1"); shift; done
    [ "${1:-}" = -- ] && shift
    cargo_args=("$@")
    ;;
  *) echo "unknown target $what (bmux, bench or custom)" >&2; exit 2 ;;
esac

# The tool itself is a small debug build for the host.
cargo build --locked -q -p bmux_build_flavour --bin bmux-flavour
exec "${CARGO_TARGET_DIR:-$root/target}/debug/bmux-flavour" "$mode" "${options[@]}" \
  "${train[@]}" -- "${cargo_args[@]}"
