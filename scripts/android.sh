#!/usr/bin/env bash
# Build, run and see the bmux Android app (apps/android) on a local emulator.
# Runs inside `nix develop .#android`, re-entering it when needed.
#
#   scripts/android.sh start [--window] [--cold]  boot the bmux-dev emulator (headless)
#   scripts/android.sh stop | status
#   scripts/android.sh install                    build the debug app and install it
#   scripts/android.sh launch                     (re)start the app, wait for it
#   scripts/android.sh screenshot [FILE.png]      save the screen, print its path
#   scripts/android.sh ui                         list visible elements and their centers
#   scripts/android.sh tap --text T | --id ID | X Y
#   scripts/android.sh type TEXT | key KEYCODE    e.g. key BACK, key ENTER
#   scripts/android.sh wait --text T [--timeout SECONDS] [--gone]
#   scripts/android.sh logcat [--all] [--clear]   app's log lines and crashes (all with --all)
#   scripts/android.sh test [GRADLE_ARGS...]      instrumented tests on the emulator
#   scripts/android.sh gradle ARGS...             ./gradlew in apps/android, with the ABI
#
# The emulator's virtual device lives in target/android/avd, apart from ~/.android
# and Android Studio's. ANDROID_EMULATOR_PORT picks the console port (default 5580),
# so the device serial is emulator-<port>. The host machine is 10.0.2.2 from inside.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# Only the android dev shell sets BMUX_ANDROID_ABI; re-enter through it otherwise.
if [[ -z "${BMUX_ANDROID_ABI:-}" ]]; then
  BMUX_SHELL_QUIET=1 exec nix develop --option warn-dirty false "$ROOT_DIR#android" \
    --command "$0" "$@"
fi

APP_DIR="$ROOT_DIR/apps/android"
STATE_DIR="$ROOT_DIR/target/android"
export ANDROID_AVD_HOME="$STATE_DIR/avd"
AVD_NAME="bmux-dev"
API_LEVEL="36"
SYSTEM_IMAGE="system-images;android-$API_LEVEL;google_apis;$BMUX_ANDROID_ABI"
PORT="${ANDROID_EMULATOR_PORT:-5580}"
export ANDROID_SERIAL="emulator-$PORT"
PACKAGE="io.bmux.android"
ACTIVITY="$PACKAGE/.MainActivity"

usage() {
  sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
}

die() {
  echo "error: $*" >&2
  exit 1
}

booted() {
  [[ "$(adb shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" == "1" ]]
}

require_device() {
  booted || die "emulator $ANDROID_SERIAL is not running; run '$0 start' first"
}

gradle() {
  (cd "$APP_DIR" && ./gradlew --console=plain "-Pbmux.android.abis=$BMUX_ANDROID_ABI" "$@")
}

start() {
  local window=0 cold=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --window) window=1; shift ;;
      --cold) cold=1; shift ;;
      *) usage ;;
    esac
  done
  if booted; then
    echo "emulator $ANDROID_SERIAL already running"
    return
  fi
  mkdir -p "$ANDROID_AVD_HOME"
  if [[ ! -d "$ANDROID_AVD_HOME/$AVD_NAME.avd" ]]; then
    # avdmanager warns about the Nix SDK's layout (NDK location, devices.xml) every
    # time; show its output only when creation fails.
    local created
    if ! created="$(echo no | avdmanager create avd --name "$AVD_NAME" --package "$SYSTEM_IMAGE" \
      --device pixel_6 2>&1)"; then
      echo "$created" >&2
      die "could not create the $AVD_NAME virtual device"
    fi
    # Keyboard input from adb, and room for app installs.
    {
      echo "hw.keyboard=yes"
      echo "disk.dataPartition.size=6G"
    } >>"$ANDROID_AVD_HOME/$AVD_NAME.avd/config.ini"
  fi
  local args=(-avd "$AVD_NAME" -port "$PORT" -no-audio -no-boot-anim)
  if [[ "$window" == 0 ]]; then
    args+=(-no-window -gpu swiftshader_indirect)
  fi
  if [[ "$cold" == 1 ]]; then
    args+=(-no-snapshot-load)
  fi
  [[ -r /dev/kvm && -w /dev/kvm ]] || echo "warning: /dev/kvm is not usable; the emulator will be very slow" >&2
  nohup emulator "${args[@]}" >"$STATE_DIR/emulator.log" 2>&1 &
  echo $! >"$STATE_DIR/emulator.pid"
  echo "starting $ANDROID_SERIAL (log: $STATE_DIR/emulator.log)"
  local deadline=$((SECONDS + 300))
  adb start-server >/dev/null 2>&1
  until booted; do
    if ! kill -0 "$(cat "$STATE_DIR/emulator.pid")" 2>/dev/null; then
      tail -20 "$STATE_DIR/emulator.log" >&2
      die "emulator exited during boot"
    fi
    ((SECONDS < deadline)) || die "emulator did not finish booting within 300s"
    sleep 2
  done
  # Settle the device for driving and tests: awake, unlocked, no animations.
  adb shell input keyevent KEYCODE_WAKEUP
  adb shell wm dismiss-keyguard >/dev/null 2>&1 || true
  adb shell svc power stayon true
  for scale in window_animation_scale transition_animation_scale animator_duration_scale; do
    adb shell settings put global "$scale" 0
  done
  echo "emulator $ANDROID_SERIAL booted"
}

stop() {
  if adb devices | grep -q "^$ANDROID_SERIAL"; then
    adb emu kill >/dev/null 2>&1 || true
  fi
  local pid_file="$STATE_DIR/emulator.pid"
  if [[ -f "$pid_file" ]]; then
    local pid
    pid="$(cat "$pid_file")"
    for _ in $(seq 30); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 1
    done
    kill "$pid" 2>/dev/null || true
    rm -f "$pid_file"
  fi
  echo "emulator $ANDROID_SERIAL stopped"
}

status() {
  if booted; then
    echo "emulator $ANDROID_SERIAL: booted (Android $(adb shell getprop ro.build.version.release | tr -d '\r'), $BMUX_ANDROID_ABI)"
    if adb shell pm path "$PACKAGE" >/dev/null 2>&1; then
      echo "app $PACKAGE: installed"
    else
      echo "app $PACKAGE: not installed"
    fi
  else
    echo "emulator $ANDROID_SERIAL: not running"
    return 1
  fi
}

install() {
  require_device
  gradle generateUniffiKotlinBindings :app:installDebug
}

launch() {
  require_device
  adb shell am force-stop "$PACKAGE"
  adb shell am start -W -n "$ACTIVITY" | grep -E "Status|TotalTime|Error" || true
}

screenshot() {
  require_device
  local file="${1:-$STATE_DIR/screens/$(date +%Y%m%d-%H%M%S).png}"
  mkdir -p "$(dirname "$file")"
  adb exec-out screencap -p >"$file"
  echo "$file"
}

# Dump the UI tree to a local XML file and print its path.
dump_ui() {
  local file="$STATE_DIR/ui.xml"
  mkdir -p "$STATE_DIR"
  adb shell uiautomator dump /sdcard/bmux-ui.xml >/dev/null
  adb exec-out cat /sdcard/bmux-ui.xml >"$file"
  echo "$file"
}

# ui_query FILE MODE [ARG]: MODE list prints every meaningful node; MODE text prints
# "X Y" for the first node whose text or content description is ARG (else the first
# that contains it); MODE id for the first whose resource id is or ends with ARG.
ui_query() {
  python3 -I - "$@" <<'PY'
import re
import sys
import xml.etree.ElementTree as ET

path, mode = sys.argv[1], sys.argv[2]
needle = sys.argv[3] if len(sys.argv) > 3 else ""
root = ET.parse(path).getroot()
exact, partial = [], []


def center(node):
    nums = [int(n) for n in re.findall(r"-?\d+", node.get("bounds", ""))]
    if len(nums) != 4:
        return None
    x1, y1, x2, y2 = nums
    return (x1 + x2) // 2, (y1 + y2) // 2


for node in root.iter("node"):
    text = node.get("text", "")
    desc = node.get("content-desc", "")
    rid = node.get("resource-id", "")
    point = center(node)
    if point is None:
        continue
    if mode == "list":
        flags = [
            name
            for name in ("clickable", "focused", "checked", "selected", "password")
            if node.get(name) == "true"
        ]
        if node.get("enabled") == "false":
            flags.append("disabled")
        if not (text or desc or rid or "clickable" in flags):
            continue
        cls = node.get("class", "").rsplit(".", 1)[-1]
        parts = [f"({point[0]},{point[1]})", cls]
        if text:
            parts.append(repr(text))
        if desc:
            parts.append(f"desc={desc!r}")
        if rid:
            parts.append(f"id={rid.split('/', 1)[-1]}")
        if flags:
            parts.append(" ".join(flags))
        print("  ".join(parts))
    elif mode == "text":
        # An exact label wins over one that merely contains the text.
        if needle in (text, desc):
            exact.append(point)
        elif needle in text or needle in desc:
            partial.append(point)
    elif mode == "id" and rid and (rid == needle or rid.endswith("/" + needle)):
        exact.append(point)

matches = exact or partial
if matches:
    print(*matches[0])
PY
}

ui() {
  require_device
  ui_query "$(dump_ui)" list
}

tap() {
  require_device
  local x y point
  case "${1:-}" in
    --text | --id)
      [[ $# -eq 2 ]] || usage
      point="$(ui_query "$(dump_ui)" "${1#--}" "$2")"
      [[ -n "$point" ]] || die "no element matching $1 '$2' (see '$0 ui')"
      read -r x y <<<"$point"
      ;;
    *)
      [[ $# -eq 2 ]] || usage
      x="$1"
      y="$2"
      ;;
  esac
  adb shell input tap "$x" "$y"
  echo "tapped ($x,$y)"
}

type_text() {
  require_device
  [[ $# -ge 1 ]] || usage
  # `input text` takes %s for a space and needs shell metacharacters escaped.
  local text="$*"
  text="${text// /%s}"
  text="$(printf '%q' "$text")"
  adb shell input text "$text"
}

key() {
  require_device
  [[ $# -eq 1 ]] || usage
  local code="$1"
  [[ "$code" == KEYCODE_* || "$code" =~ ^[0-9]+$ ]] || code="KEYCODE_$code"
  adb shell input keyevent "$code"
}

wait_for() {
  require_device
  local text="" timeout=30 gone=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --text) text="$2"; shift 2 ;;
      --timeout) timeout="$2"; shift 2 ;;
      --gone) gone=1; shift ;;
      *) usage ;;
    esac
  done
  [[ -n "$text" ]] || usage
  local deadline=$((SECONDS + timeout)) point
  while ((SECONDS < deadline)); do
    point="$(ui_query "$(dump_ui)" text "$text")"
    if [[ "$gone" == 0 && -n "$point" ]]; then
      echo "found '$text' at ($point)"
      return
    fi
    if [[ "$gone" == 1 && -z "$point" ]]; then
      echo "'$text' is gone"
      return
    fi
    sleep 1
  done
  die "timed out after ${timeout}s waiting for '$text'$([[ "$gone" == 1 ]] && echo ' to disappear')"
}

logcat() {
  require_device
  local all=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --all) all=1; shift ;;
      --clear) adb logcat -c; echo "logcat cleared"; return ;;
      *) usage ;;
    esac
  done
  if [[ "$all" == 1 ]]; then
    adb logcat -d
    return
  fi
  local pid
  pid="$(adb shell pidof "$PACKAGE" 2>/dev/null | tr -d '\r' || true)"
  if [[ -n "$pid" ]]; then
    adb logcat -d --pid="$pid"
  else
    echo "($PACKAGE is not running; showing its crashes and BmuxAlpha lines)" >&2
    adb logcat -d -s BmuxAlpha
  fi
  # Crashes (any process) live in their own buffer.
  local crashes
  crashes="$(adb logcat -d -b crash)"
  if [[ -n "$crashes" ]]; then
    echo "--- crash buffer ---"
    echo "$crashes"
  fi
}

run_tests() {
  require_device
  local results="$APP_DIR/app/build/outputs/androidTest-results/connected"
  rm -rf "$results"
  local status=0
  gradle generateUniffiKotlinBindings :app:connectedDebugAndroidTest "$@" || status=$?
  # Gradle prints no per-test results; summarize its JUnit reports.
  python3 -I - "$results" <<'PY'
import pathlib
import sys
import xml.etree.ElementTree as ET

for report in sorted(pathlib.Path(sys.argv[1]).rglob("TEST-*.xml")):
    for case in ET.parse(report).getroot().iter("testcase"):
        problem = case.find("failure")
        if problem is None:
            problem = case.find("error")
        outcome = "skipped" if case.find("skipped") is not None else "FAILED" if problem is not None else "passed"
        print(f"{outcome:7}  {case.get('classname')}.{case.get('name')}")
        if problem is not None:
            print("         " + (problem.get("message") or "").splitlines()[0][:200])
PY
  return "$status"
}

case "${1:-}" in
  start) shift; start "$@" ;;
  stop) stop ;;
  status) status ;;
  install) install ;;
  launch) launch ;;
  screenshot) shift; screenshot "$@" ;;
  ui) ui ;;
  tap) shift; tap "$@" ;;
  type) shift; type_text "$@" ;;
  key) shift; key "$@" ;;
  wait) shift; wait_for "$@" ;;
  logcat) shift; logcat "$@" ;;
  test) shift; run_tests "$@" ;;
  gradle) shift; gradle "$@" ;;
  *) usage ;;
esac
