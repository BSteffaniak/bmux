#!/usr/bin/env bash
# Run a native window (bterm, renderer examples) with no display: a private headless
# Wayland compositor (weston) and software Vulkan (Mesa lavapipe).
#
#   scripts/headless-window.sh run [--size 1280x800] [--scale N] -- COMMAND ARGS...
#   scripts/headless-window.sh start [--size 1280x800] [--scale N]   # prints `export` lines
#   scripts/headless-window.sh stop
#   scripts/headless-window.sh env                                   # the same exports again
#
# `run` starts the compositor, runs COMMAND inside it, stops the compositor and returns
# COMMAND's exit status. `start` leaves it running for several commands: evaluate its
# output (`eval "$(scripts/headless-window.sh start)"`), then `stop` when finished.
#
# Everything is private to this script's state directory (HEADLESS_WINDOW_STATE, default
# /tmp/headless-window-$UID-$HEADLESS_WINDOW_NAME): the compositor's XDG_RUNTIME_DIR and
# Wayland socket, its log and its pid. It never touches your desktop's compositor, display
# or session. DISPLAY is unset in the command's environment, so X11 is never selected.
#
# Software Vulkan: VK_ICD_FILENAMES names only the lavapipe ICD, so wgpu cannot pick a real
# GPU. LAVAPIPE_ICD overrides the ICD file; otherwise the system driver directory
# (/run/opengl-driver on NixOS) is searched, then Nix's mesa package. WESTON_BIN overrides
# the compositor; otherwise weston on PATH, then `nix shell nixpkgs#weston`.
#
# Rendering on lavapipe is slow and its timings are CPU timings: compare lavapipe runs only
# with lavapipe runs. No result from it says anything about a real GPU's or display's speed.
set -euo pipefail

NAME="${HEADLESS_WINDOW_NAME:-default}"
# /tmp, not $TMPDIR: the Wayland socket path must fit in 108 bytes.
STATE="${HEADLESS_WINDOW_STATE:-/tmp/headless-window-$(id -u)-$NAME}"
SOCKET="wayland-headless-$NAME"

usage() {
  sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
}

find_icd() {
  if [[ -n "${LAVAPIPE_ICD:-}" ]]; then
    printf '%s\n' "$LAVAPIPE_ICD"
    return
  fi
  local candidate
  for candidate in /run/opengl-driver/share/vulkan/icd.d/lvp_icd.*.json \
    /usr/share/vulkan/icd.d/lvp_icd.*.json; do
    if [[ -f "$candidate" ]]; then
      printf '%s\n' "$candidate"
      return
    fi
  done
  local mesa
  if mesa="$(nix build --no-link --print-out-paths nixpkgs#mesa 2>/dev/null | head -n1)"; then
    for candidate in "$mesa"/share/vulkan/icd.d/lvp_icd.*.json; do
      if [[ -f "$candidate" ]]; then
        printf '%s\n' "$candidate"
        return
      fi
    done
  fi
  echo "error: no lavapipe ICD found; set LAVAPIPE_ICD" >&2
  exit 1
}

weston_command() {
  if [[ -n "${WESTON_BIN:-}" ]]; then
    printf '%s\n' "$WESTON_BIN"
  elif command -v weston >/dev/null 2>&1; then
    command -v weston
  else
    local out
    out="$(nix build --no-link --print-out-paths nixpkgs#weston | head -n1)"
    printf '%s\n' "$out/bin/weston"
  fi
}

exports() {
  local icd
  icd="$(find_icd)"
  cat <<EOF
export XDG_RUNTIME_DIR='$STATE/xdg'
export WAYLAND_DISPLAY='$SOCKET'
unset DISPLAY
export WINIT_UNIX_BACKEND=wayland
export VK_ICD_FILENAMES='$icd'
export VK_DRIVER_FILES='$icd'
export WGPU_BACKEND=vulkan
EOF
}

start() {
  local size="1280x800" scale="1"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --size) size="$2"; shift 2 ;;
      --scale) scale="$2"; shift 2 ;;
      *) usage ;;
    esac
  done
  if [[ -e "$STATE/pid" ]] && kill -0 "$(cat "$STATE/pid")" 2>/dev/null; then
    echo "error: compositor already running ($STATE); run '$0 stop' first" >&2
    exit 1
  fi
  rm -rf "$STATE"
  mkdir -p "$STATE/xdg"
  chmod 700 "$STATE" "$STATE/xdg"
  local width="${size%x*}" height="${size#*x}" weston
  weston="$(weston_command)"
  XDG_RUNTIME_DIR="$STATE/xdg" setsid "$weston" --backend=headless --socket="$SOCKET" \
    --width="$width" --height="$height" --scale="$scale" --idle-time=0 \
    --log="$STATE/weston.log" </dev/null >"$STATE/weston.out" 2>&1 &
  echo $! >"$STATE/pid"
  local waited=0
  until [[ -S "$STATE/xdg/$SOCKET" ]]; do
    if ! kill -0 "$(cat "$STATE/pid")" 2>/dev/null; then
      echo "error: weston exited; see $STATE/weston.log" >&2
      cat "$STATE/weston.out" >&2 || true
      exit 1
    fi
    if ((waited >= 300)); then
      echo "error: weston socket did not appear in 30s" >&2
      stop >/dev/null
      exit 1
    fi
    sleep 0.1
    waited=$((waited + 1))
  done
  exports
}

stop() {
  if [[ -f "$STATE/pid" ]]; then
    local pid
    pid="$(cat "$STATE/pid")"
    kill "$pid" 2>/dev/null || true
    for _ in $(seq 50); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.1
    done
    kill -9 "$pid" 2>/dev/null || true
  fi
  rm -rf "$STATE"
}

run() {
  local start_args=()
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --size | --scale) start_args+=("$1" "$2"); shift 2 ;;
      --) shift; break ;;
      *) usage ;;
    esac
  done
  [[ $# -gt 0 ]] || usage
  local env_lines status=0
  env_lines="$(start "${start_args[@]}")"
  trap stop EXIT
  (eval "$env_lines" && "$@") || status=$?
  return "$status"
}

case "${1:-}" in
  start) shift; start "$@" ;;
  stop) stop ;;
  env) exports ;;
  run) shift; run "$@" ;;
  *) usage ;;
esac
