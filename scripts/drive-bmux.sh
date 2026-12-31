#!/usr/bin/env bash
# Drive this checkout's bmux UI with `bmux drive`, isolated from your own bmux:
# its own config, runtime, data, state and log directories, and its own server.
# It has its own clipboard too, never the desktop's: what it copies is in the
# file `start` names (gone after `stop`), and what it pastes comes from there.
#
#   scripts/drive-bmux.sh start [--size 120x40] [--config FILE] [-- BMUX_ARGS...]
#   bmux drive -s bmux-ui press ...      # then drive it like any program
#   scripts/drive-bmux.sh stop           # stops the session and its bmux server
#
# BMUX_BIN selects the binary (default: the debug build); DRIVE_BMUX_NAME the
# session name (default: bmux-ui).
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BMUX="${BMUX_BIN:-${CARGO_TARGET_DIR:-$ROOT_DIR/target}/debug/bmux}"
NAME="${DRIVE_BMUX_NAME:-bmux-ui}"
STATE="${TMPDIR:-/tmp}/drive-bmux-$(id -u)-$NAME"

inner_env=(
  "BMUX_NO_BASE_CONFIG=1"
  "BMUX_CONFIG_DIR=$STATE/config"
  "BMUX_DATA_DIR=$STATE/data"
  "BMUX_RUNTIME_DIR=$STATE/runtime"
  "BMUX_STATE_DIR=$STATE/state"
  "BMUX_LOG_DIR=$STATE/logs"
  # No way to the desktop or its clipboard: no display, no runtime directory to
  # find one in, and clipboard commands (see write_clipboard_commands) that use
  # a file.
  "BMUX_CLIPBOARD_BACKEND=command"
  "WAYLAND_DISPLAY=drive-bmux-none"
  "WAYLAND_SOCKET="
  "DISPLAY="
  "XDG_RUNTIME_DIR=$STATE/xdg-runtime"
  "PATH=$STATE/bin:$PATH"
)

# The clipboard commands bmux runs on Linux and macOS, over $STATE/clipboard.
write_clipboard_commands() {
  local clipboard
  clipboard="$(printf '%q' "$STATE/clipboard")"
  cat >"$STATE/bin/wl-copy" <<EOF
#!/usr/bin/env bash
cat >$clipboard.\$\$ && mv $clipboard.\$\$ $clipboard
EOF
  cat >"$STATE/bin/wl-paste" <<EOF
#!/usr/bin/env bash
[[ -e $clipboard ]] || { echo "Nothing is copied" >&2; exit 1; }
cat $clipboard
EOF
  chmod 700 "$STATE/bin/wl-copy" "$STATE/bin/wl-paste"
  cp "$STATE/bin/wl-copy" "$STATE/bin/pbcopy"
  cp "$STATE/bin/wl-paste" "$STATE/bin/pbpaste"
}

usage() {
  sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
}

start() {
  local size="120x40" config=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --size) size="$2"; shift 2 ;;
      --config) config="$2"; shift 2 ;;
      --) shift; break ;;
      *) usage ;;
    esac
  done
  if [[ -e "$STATE" ]]; then
    echo "error: $STATE exists; run '$0 stop' first" >&2
    exit 1
  fi
  mkdir -p "$STATE"
  chmod 700 "$STATE"
  for dir in config data runtime state logs xdg-runtime bin; do
    mkdir -m 700 "$STATE/$dir"
  done
  write_clipboard_commands
  # Straight into a session; `-- --start-screen` shows the start screen.
  echo '{"on_launch": "continue"}' >"$STATE/state/start.json"
  if [[ -n "$config" ]]; then
    cp "$config" "$STATE/config/bmux.toml"
  fi
  local env_args=()
  for entry in "${inner_env[@]}"; do
    env_args+=(--env "$entry")
  done
  "$BMUX" drive start --name "$NAME" --size "$size" --timeout 120 --no-screen "${env_args[@]}" \
    -- "$BMUX" --runtime default --target local "$@"
  # The client waits while its server starts; report the first real screen.
  "$BMUX" drive -s "$NAME" wait --gone 'server is still starting|started in daemon mode' --timeout 180
  echo "copied text goes to $STATE/clipboard"
}

stop() {
  local status=0
  "$BMUX" drive -s "$NAME" stop --no-screen || status=$?
  env "${inner_env[@]}" "$BMUX" --runtime default --target local server stop >/dev/null 2>&1 || true
  rm -rf "$STATE"
  return "$status"
}

case "${1:-}" in
  start) shift; start "$@" ;;
  stop) stop ;;
  *) usage ;;
esac
