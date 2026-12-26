#!/usr/bin/env bash
# A plugin works with every bmux that has the plugin interface it was built
# with. Build one with the oldest source that has today's interface, SDK and
# compiler flags included, and run it in today's bmux.
#
# When this fails, a change broke plugins people already have: mend it, or raise
# PLUGIN_INTERFACE in packages/plugin-sdk/src/lib.rs. Needs the full history.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

if [[ $# -ne 1 || "$1" != /* || ! -x "$1" ]]; then
  echo "usage: $0 /absolute/path/of/bmux" >&2
  exit 2
fi
bmux=$1

sdk=packages/plugin-sdk/src/lib.rs
interface=$(sed -nE 's/^pub const PLUGIN_INTERFACE: u32 = ([0-9]+);$/\1/p' "$sdk")
if [[ -z "$interface" ]]; then
  echo "error: no PLUGIN_INTERFACE in $sdk" >&2
  exit 1
fi
history=$(git log --format=%H -S"PLUGIN_INTERFACE: u32 = $interface;" -- "$sdk")
oldest=${history##*$'\n'}
if [[ -z "$oldest" ]]; then
  echo "error: no commit introduced plugin interface $interface; is the history complete?" >&2
  exit 1
fi
echo "Plugin interface $interface is as old as $oldest"

work=$(mktemp -d)
old="$work/old"
home="$work/home"

run() {
  env HOME="$home" BMUX_NO_BASE_CONFIG=1 BMUX_CONFIG_DIR="$home/config" \
    BMUX_DATA_DIR="$home/data" BMUX_STATE_DIR="$home/state" BMUX_LOG_DIR="$home/logs" \
    BMUX_RUNTIME_DIR="$home/runtime" "$bmux" "$@"
}

cleanup() {
  git worktree remove --force "$old" > /dev/null 2>&1 || true
  rm -rf -- "$work"
}
trap cleanup EXIT

git worktree add --quiet --detach "$old" "$oldest" > /dev/null
library=$(cd "$old" && python3 -B scripts/package-plugin.py \
  --implementation-manifest examples/hello-plugin/Cargo.toml --build \
  --cargo-target-dir "${BMUX_COMPATIBILITY_TARGET_DIR:-$work/target}" | tail -n 1)

mkdir -m 700 "$home"
for directory in config data state logs runtime; do
  mkdir -m 700 "$home/$directory"
done
run plugin install "$library" --yes
said=$(run hello --name "old plugin")
if [[ "$said" != "Hello, old plugin!" ]]; then
  echo "error: the plugin built from $oldest said: $said" >&2
  exit 1
fi
echo "A plugin built from $oldest works in this bmux"
