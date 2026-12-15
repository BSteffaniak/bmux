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
#   scripts/android.sh screen-text                the open terminal's exact text (debug app)
#   scripts/android.sh font SIZE                  zoom the open terminal's text (debug app)
#   scripts/android.sh tap --text T | --id ID | X Y
#   scripts/android.sh type TEXT | key KEYCODE    e.g. key BACK, key ENTER
#   scripts/android.sh wait --text T [--timeout SECONDS] [--gone]
#   scripts/android.sh logcat [--all] [--clear]   app's log lines and crashes (all with --all)
#   scripts/android.sh test [GRADLE_ARGS...]      instrumented tests on the emulator
#   scripts/android.sh gradle ARGS...             ./gradlew in apps/android, with the ABI
#   scripts/android.sh share [--release] [ABI] | share stop
#                                                 build a phone APK (default arm64-v8a,
#                                                 optimized core), serve it on this
#                                                 machine's LAN and print a QR code;
#                                                 --release signs it with the keystore
#   scripts/android.sh phone pair IP:PORT CODE | phone connect IP:PORT | phone disconnect
#                                                 your phone over wireless debugging;
#                                                 then ANDROID_DEVICE=phone before any
#                                                 command (install, ui, screen-text, ...)
#                                                 drives it instead of the emulator
#   scripts/android.sh keystore                   make the local release signing key
#                                                 (once; prints where it lives)
#   scripts/android.sh release-apk [--version V] [--version-code N] [--abi ABI] DIR
#                                                 a signed release APK (optimized core)
#                                                 in DIR, its signature checked; the key
#                                                 from BMUX_ANDROID_KEYSTORE* or `keystore`
#   scripts/android.sh host start [--lan]|stop    an isolated bmux host on this machine
#                                                 (sessions: main), reachable from the
#                                                 emulator at 10.0.2.2, relay off; with
#                                                 --lan, from a phone (LAN + relay)
#   scripts/android.sh host pair [--scan | --link | --scheme]
#                                                 pair the installed app (its data cleared)
#                                                 with that host as `dev`, approving on it:
#                                                 pasting its link (default), scanning the
#                                                 QR code on its screen with Scan QR, or
#                                                 opening its https phone link or its
#                                                 bmux-pair: link as another app would
#   scripts/android.sh scan FILE.png              hand Scan QR an image (debug app; the
#                                                 emulator's camera sees no real code)
#   scripts/android.sh host bmux ARGS...          run bmux against that host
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
# ANDROID_DEVICE=phone points every command at the phone `phone connect` reached.
PHONE_FILE="$STATE_DIR/phone"
GRADLE_EXTRA=()
if [[ "${ANDROID_DEVICE:-emulator}" == phone ]]; then
  [[ -s "$PHONE_FILE" ]] || { echo "error: no phone; run '$0 phone connect ADDRESS' first" >&2; exit 1; }
  ANDROID_SERIAL="$(cat "$PHONE_FILE")"
  BMUX_ANDROID_ABI="$(adb -s "$ANDROID_SERIAL" shell getprop ro.product.cpu.abi 2>/dev/null | tr -d '\r')"
  [[ -n "$BMUX_ANDROID_ABI" ]] || { echo "error: phone $ANDROID_SERIAL is not reachable; run '$0 phone connect' again" >&2; exit 1; }
  # A debug core is several times larger and slower; phones get the optimized one.
  GRADLE_EXTRA=(-Pbmux.android.cargoRelease=true)
fi
# The debug app (what `install` builds); the signed release app is io.bmux.android.
PACKAGE="io.bmux.android.debug"
ACTIVITY="$PACKAGE/io.bmux.android.MainActivity"

usage() {
  sed -n '2,52p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
}

die() {
  echo "error: $*" >&2
  exit 1
}

# Your own phone over wireless debugging (Developer options > Wireless debugging, same
# Wi-Fi): `pair` once with the code it shows, then `connect` to the address it shows.
phone() {
  case "${1:-}" in
    pair)
      [[ $# -eq 3 ]] || die "usage: $0 phone pair IP:PAIRING_PORT CODE"
      adb pair "$2" "$3"
      ;;
    connect)
      [[ $# -eq 2 ]] || die "usage: $0 phone connect IP:PORT"
      local out
      out="$(adb connect "$2" 2>&1)"
      echo "$out"
      [[ "$out" == *"connected to"* ]] || die "could not connect to $2"
      mkdir -p "$STATE_DIR"
      echo "$2" >"$PHONE_FILE"
      echo "ANDROID_DEVICE=phone $0 <command> now drives $(adb -s "$2" shell getprop ro.product.model | tr -d '\r')"
      ;;
    disconnect)
      [[ -s "$PHONE_FILE" ]] && adb disconnect "$(cat "$PHONE_FILE")" || true
      rm -f "$PHONE_FILE"
      ;;
    *) die "usage: $0 phone pair IP:PORT CODE | connect IP:PORT | disconnect" ;;
  esac
}

booted() {
  [[ "$(adb shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" == "1" ]]
}

require_device() {
  booted || die "emulator $ANDROID_SERIAL is not running; run '$0 start' first"
}

gradle() {
  (cd "$APP_DIR" && ./gradlew --console=plain "-Pbmux.android.abis=$BMUX_ANDROID_ABI" ${GRADLE_EXTRA[@]+"${GRADLE_EXTRA[@]}"} "$@")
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
# that contains it); MODE id for the first whose resource id is or ends with ARG; MODE
# field prints "text:" and the focused text field's text, or "password:" and how many
# characters it holds when it masks them, or nothing when no text field has focus.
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
    elif (
        mode == "field"
        and node.get("focused") == "true"
        and node.get("class", "").endswith("EditText")
    ):
        # A password field shows one bullet per character.
        if node.get("password") == "true":
            print(f"password:{len(text)}")
        else:
            print("text:" + text)
        sys.exit(0)

matches = exact or partial
if matches:
    print(*matches[0])
PY
}

ui() {
  require_device
  ui_query "$(dump_ui)" list
}

# The terminal draws its own pixels, so `ui` cannot read it; the debug app logs its
# text on request instead.
screen_text() {
  require_device
  local since
  since="$(adb shell "date +'%m-%d %H:%M:%S.000'" | tr -d '\r')"
  adb shell am broadcast -a io.bmux.android.DUMP_SCREEN -p "$PACKAGE" >/dev/null
  local deadline=$((SECONDS + 5)) dump=""
  while ((SECONDS < deadline)); do
    dump="$(adb logcat -d -T "$since" -s BmuxScreen:I -v raw 2>/dev/null | sed -n '/^begin /,/^end$/p')"
    [[ "$dump" == *$'\n'end* ]] && break
    sleep 0.3
  done
  [[ -n "$dump" ]] || die "no terminal is open (open one in the app first)"
  printf '%s\n' "$dump" | sed '1d;$d'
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

# What the focused text field holds ("text:TEXT" or "password:COUNT", as `ui_query
# field` prints it); status 1 when no text field has focus.
focused_field() {
  local out
  out="$(ui_query "$(dump_ui)" field)"
  [[ "$out" == text:* || "$out" == password:* ]] || return 1
  printf '%s' "$out"
}

# focused_field once the field stops changing: injected text lands after `input text`
# returns.
settled_field() {
  local last now _
  last="$(focused_field)" || return 1
  for _ in 1 2 3 4 5; do
    now="$(focused_field)" || return 1
    [[ "$now" == "$last" ]] && break
    last="$now"
  done
  printf '%s' "$now"
}

# Inject TEXT in small pieces: one long `input text` outruns a slow device's input
# connection, which drops characters (a Compose field on an emulator loses some of a
# pairing link's 146).
send_text() {
  local text="$1" chunk i
  for ((i = 0; i < ${#text}; i += 16)); do
    chunk="${text:i:16}"
    # `input text` takes %s for a space and needs shell metacharacters escaped.
    chunk="${chunk// /%s}"
    adb shell input text "$(printf '%q' "$chunk")"
  done
}

# Type TEXT into the focused view. Into a text field, check the field then holds all of
# it (by its text, or a password field's by its length); when it does not, clear the
# field and type all it should hold again.
type_text() {
  require_device
  [[ $# -ge 1 ]] || usage
  local text="$*" field before after full got attempt
  if ! field="$(focused_field)"; then
    # Not a field whose content can be read (the terminal, say): nothing to check.
    send_text "$text"
    return
  fi
  before="${field#*:}"
  send_text "$text"
  for attempt in 1 2 3; do
    field="$(settled_field)" || die "the text field lost focus while typing"
    after="${field#*:}"
    if [[ "$field" == text:* ]]; then
      [[ "$after" == "$before$text" ]] && return
      full="$before$text"
      got="${#after}"
    else
      ((after == before + ${#text})) && return
      # Masked: what it held before is unknown, so only an empty field is retyped.
      ((before == 0)) || die "the password field took $((after - before)) of ${#text} characters"
      full="$text"
      got="$after"
    fi
    echo "the field took $got of ${#full} characters; typing them again (attempt $attempt)" >&2
    if ((got)); then
      adb shell input keyevent KEYCODE_MOVE_END
      # shellcheck disable=SC2046 # one key event per character
      adb shell input keyevent $(printf 'KEYCODE_DEL %.0s' $(seq "$got"))
    fi
    send_text "$full"
  done
  die "the text field did not take all of '$text'"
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

# --- installing on a phone ------------------------------------------------------

SHARE_DIR="$STATE_DIR/share"
SHARE_PORT="${ANDROID_SHARE_PORT:-8000}"

# The release signing key: outside the repository, readable only by you.
KEYSTORE_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/bmux/android"
KEYSTORE="$KEYSTORE_DIR/release.jks"
KEYSTORE_PASSWORD="$KEYSTORE_DIR/release.password"

keystore() {
  if [[ -f "$KEYSTORE" ]]; then
    echo "release keystore: $KEYSTORE (password in $KEYSTORE_PASSWORD)"
    return
  fi
  mkdir -p "$KEYSTORE_DIR"
  chmod 700 "$KEYSTORE_DIR"
  (umask 077 && head -c 24 /dev/urandom | base64 | tr -d '/+=' >"$KEYSTORE_PASSWORD")
  local password
  password="$(cat "$KEYSTORE_PASSWORD")"
  keytool -genkeypair -keystore "$KEYSTORE" -storetype PKCS12 -alias bmux \
    -keyalg EC -groupname secp256r1 -validity 10000 -dname "CN=bmux" \
    -storepass "$password" -keypass "$password" >/dev/null
  chmod 600 "$KEYSTORE"
  echo "release keystore: $KEYSTORE (password in $KEYSTORE_PASSWORD)"
  echo "Back both up: apps signed with this key can only be updated by builds signed with it."
}

# A signed release APK. The key comes from BMUX_ANDROID_KEYSTORE (and its password
# variables, as CI sets them) or else this machine's `keystore`. A release build without
# a key comes out unsigned, which no phone installs, so the signature is checked here.
# Prints the APK's path last.
release_apk() {
  local version="" version_code="" abi="arm64-v8a"
  while [[ $# -gt 1 ]]; do
    case "$1" in
      --version) version="$2"; shift 2 ;;
      --version-code) version_code="$2"; shift 2 ;;
      --abi) abi="$2"; shift 2 ;;
      *) die "usage: $0 release-apk [--version V] [--version-code N] [--abi ABI] DIR" ;;
    esac
  done
  [[ $# -eq 1 ]] || die "usage: $0 release-apk [--version V] [--version-code N] [--abi ABI] DIR"
  local out="$1"
  if [[ -z "${BMUX_ANDROID_KEYSTORE:-}" ]]; then
    [[ -f "$KEYSTORE" ]] || die "no release key: set BMUX_ANDROID_KEYSTORE or run '$0 keystore'"
    export BMUX_ANDROID_KEYSTORE="$KEYSTORE"
    BMUX_ANDROID_KEYSTORE_PASSWORD="$(cat "$KEYSTORE_PASSWORD")"
    export BMUX_ANDROID_KEYSTORE_PASSWORD
  fi
  [[ -n "$version" ]] || version="$(python3 -I -c 'import sys,tomllib; print(tomllib.load(open(sys.argv[1],"rb"))["workspace"]["package"]["version"])' "$ROOT_DIR/Cargo.toml")-dev.$(git -C "$ROOT_DIR" rev-parse --short HEAD)"
  # Commits on the built history only grow, so later builds always update earlier ones.
  [[ -n "$version_code" ]] || version_code="$(git -C "$ROOT_DIR" rev-list --count HEAD)"
  local built="$APP_DIR/app/build/outputs/apk/release/app-release.apk"
  rm -f "$built" "$APP_DIR/app/build/outputs/apk/release/app-release-unsigned.apk"
  (cd "$APP_DIR" && ./gradlew --console=plain "-Pbmux.android.abis=$abi" \
    "-Pbmux.android.versionName=$version" "-Pbmux.android.versionCode=$version_code" \
    generateUniffiKotlinBindings :app:assembleRelease) >&2
  [[ -f "$built" ]] || die "the release build came out unsigned"
  local apksigner
  apksigner="$(ls "$ANDROID_HOME"/build-tools/*/apksigner | tail -1)"
  "$apksigner" verify --print-certs "$built" | grep -m1 'SHA-256' >&2 ||
    die "the release APK's signature does not verify"
  mkdir -p "$out"
  local apk="$out/bmux-android-$version-$abi.apk"
  cp "$built" "$apk"
  echo "signed APK (version $version, code $version_code, $(du -h "$apk" | cut -f1)):" >&2
  echo "$apk"
}

# This machine's address on the network a phone shares with it.
lan_ip() {
  ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p'
}

share() {
  if [[ "${1:-}" == stop ]]; then
    [[ -f "$SHARE_DIR/server.pid" ]] && kill "$(cat "$SHARE_DIR/server.pid")" 2>/dev/null || true
    rm -f "$SHARE_DIR/server.pid"
    echo "stopped serving the APK"
    return
  fi
  local release=0
  if [[ "${1:-}" == --release ]]; then
    release=1
    shift
  fi
  local abi="${1:-arm64-v8a}"
  mkdir -p "$SHARE_DIR"
  if [[ "$release" == 1 ]]; then
    local built
    built="$(release_apk --abi "$abi" "$SHARE_DIR/release" | tail -1)"
    cp "$built" "$SHARE_DIR/bmux.apk"
  else
    (cd "$APP_DIR" && ./gradlew --console=plain "-Pbmux.android.abis=$abi" \
      -Pbmux.android.cargoRelease=true generateUniffiKotlinBindings :app:assembleDebug)
    cp "$APP_DIR/app/build/outputs/apk/debug/app-debug.apk" "$SHARE_DIR/bmux.apk"
  fi
  if [[ ! -f "$SHARE_DIR/server.pid" ]] || ! kill -0 "$(cat "$SHARE_DIR/server.pid")" 2>/dev/null; then
    nohup python3 -m http.server "$SHARE_PORT" --bind 0.0.0.0 --directory "$SHARE_DIR" \
      >"$SHARE_DIR/server.log" 2>&1 &
    echo $! >"$SHARE_DIR/server.pid"
    sleep 1
    kill -0 "$(cat "$SHARE_DIR/server.pid")" 2>/dev/null || {
      tail -1 "$SHARE_DIR/server.log" >&2
      die "could not serve on port $SHARE_PORT (set ANDROID_SHARE_PORT to a free port the firewall allows)"
    }
  fi
  local url
  url="http://$(lan_ip):$SHARE_PORT/bmux.apk"
  echo "APK ($abi, $(du -h "$SHARE_DIR/bmux.apk" | cut -f1)): $url"
  echo "Scan with the phone's camera (same Wi-Fi), open it in the browser, then allow"
  echo "installs from the browser when Android asks. '$0 share stop' stops serving."
  qrencode -t ansiutf8 -m 2 "$url"
}

# --- the isolated host --------------------------------------------------------

HOST_DIR="$STATE_DIR/host"
HOST_PORT="${ANDROID_HOST_PORT:-47380}"
HOST_ALIAS="dev"
BMUX="${BMUX_BIN:-${CARGO_TARGET_DIR:-$ROOT_DIR/target}/debug/bmux}"

# Every directory, HOME and the config pinned under HOST_DIR, nothing inherited, so the
# host never reads or writes your own bmux.
host_env() {
  local unset=()
  while IFS= read -r name; do
    [[ "$name" == BMUX_EXECUTABLE_DIGEST_CACHE ]] || unset+=(-u "$name")
  done < <(env | sed -n 's/^\(BMUX_[A-Za-z0-9_]*\)=.*/\1/p')
  env "${unset[@]}" \
    HOME="$HOST_DIR/home" XDG_CONFIG_HOME="$HOST_DIR/home/.config" \
    BMUX_CONFIG_DIR="$HOST_DIR/config" BMUX_RUNTIME_DIR="$HOST_DIR/runtime" \
    BMUX_DATA_DIR="$HOST_DIR/data" BMUX_STATE_DIR="$HOST_DIR/state" \
    BMUX_LOG_DIR="$HOST_DIR/logs" BMUX_NO_BASE_CONFIG=1 BMUX_RUNTIME_NAME=default \
    TERM=xterm-256color "$@"
}

host_bmux() {
  host_env "$BMUX" "$@"
}

host_running() {
  [[ -f "$HOST_DIR/server.pid" ]] && kill -0 "$(cat "$HOST_DIR/server.pid")" 2>/dev/null
}

host_start() {
  local lan=0
  [[ "${1:-}" == --lan ]] && lan=1
  [[ -x "$BMUX" ]] || die "no bmux at $BMUX; build it first (cargo build --bin bmux)"
  if host_running; then
    echo "host already running (port $HOST_PORT)"
    return
  fi
  rm -rf "$HOST_DIR"
  for dir in home/.config config runtime data state logs; do
    mkdir -p "$HOST_DIR/$dir"
  done
  chmod -R go-rwx "$HOST_DIR"
  # Panes run bash without your startup files, under a plain prompt.
  cat >"$HOST_DIR/shell" <<SHELL
#!$(command -v bash)
export PS1='host\$ '
exec $(command -v bash) --norc --noprofile -i
SHELL
  chmod 700 "$HOST_DIR/shell"
  # For the emulator: QUIC on the host's loopback, advertised as 10.0.2.2 (the
  # emulator's name for it), no relay. For a phone (--lan): every interface,
  # advertised at the LAN address, with the default relay, which also gets through
  # a firewall that admits no inbound UDP (it brokers a direct path when it can).
  local remote
  if ((lan)); then
    remote="bind_addr = \"0.0.0.0:$HOST_PORT\"
external_addrs = [\"$(lan_ip):$HOST_PORT\"]"
  else
    remote="bind_addr = \"127.0.0.1:$HOST_PORT\"
external_addrs = [\"10.0.2.2:$HOST_PORT\"]

[plugins.settings.\"bmux.connections\".remote.relay]
mode = \"disabled\""
  fi
  cat >"$HOST_DIR/config/bmux.toml" <<TOML
[general]
default_shell = "$HOST_DIR/shell"

[behavior]
restore_last_layout = false

[plugins.settings."bmux.connections".remote]
$remote
TOML
  host_env nohup "$BMUX" server start --foreground-internal >"$HOST_DIR/server.log" 2>&1 &
  echo $! >"$HOST_DIR/server.pid"
  local deadline=$((SECONDS + 60))
  until host_bmux remote enable --yes >/dev/null 2>&1; do
    host_running || { tail -20 "$HOST_DIR/server.log" >&2; die "the host server exited"; }
    ((SECONDS < deadline)) || die "the host server did not start within 60s"
    sleep 1
  done
  host_bmux new-session --name main >/dev/null 2>>"$HOST_DIR/server.log"
  echo "host running: port $HOST_PORT, session main (log: $HOST_DIR/server.log)"
}

host_stop() {
  if host_running; then
    local pid
    pid="$(cat "$HOST_DIR/server.pid")"
    host_bmux server stop >/dev/null 2>&1 || kill "$pid" 2>/dev/null || true
    # Wait for it to exit (and release its port) before its directory goes.
    for _ in $(seq 50); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.2
    done
    kill -9 "$pid" 2>/dev/null || true
  fi
  stop_pair_drive
  rm -rf "$HOST_DIR"
  echo "host stopped"
}

# End the private terminal `host pair` runs `bmux remote pair` in, with its drive sandbox.
stop_pair_drive() {
  "$BMUX" drive -s android-pair stop --no-screen >/dev/null 2>&1 || true
}

# Pair the app with the host: the owner side runs `bmux remote pair` in a private
# terminal; the app gets its link typed in, and the owner approves.
# The QR code on a `bmux drive look` screen (unicode half blocks, as `bmux remote pair`
# draws it) as a PNG at $2: what a camera pointed at the terminal would see.
qr_png_from_screen() {
  python3 -I - "$1" "$2" <<'PY'
import struct, sys, zlib
import re
# `look` numbers its rows ("  5|..."); a full block is two dark modules, a half block one.
lines = [re.sub(r"^\s*\d+\|", "", line) for line in open(sys.argv[1], encoding="utf-8").read().splitlines()]
blocks = {"\u2588": (1, 1), "\u2580": (1, 0), "\u2584": (0, 1), " ": (0, 0)}
rows = [line for line in lines if line.strip() and set(line.rstrip()) <= set(blocks)]
if not rows:
    sys.exit("no QR code on the host's screen")
width = max(len(row.rstrip()) for row in rows)
margin = 4
bits = [[0] * (width + 2 * margin) for _ in range(margin)]
for row in rows:
    cells = [blocks[c] for c in row.ljust(width)[:width]]
    for half in (0, 1):
        bits.append([0] * margin + [cell[half] for cell in cells] + [0] * margin)
bits += [[0] * (width + 2 * margin) for _ in range(margin)]
width += 2 * margin
scale, height = 8, len(bits)
raw = b""
for bit_row in bits:
    line = b"\x00" + bytes(0 if bit else 255 for bit in bit_row for _ in range(scale))
    raw += line * scale
def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width * scale, height * scale, 8, 0, 0, 0, 0))
png += chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")
open(sys.argv[2], "wb").write(png)
PY
}

# Hand the debug app's open scanner the image $1, through the decoder camera frames use.
scan_image() {
  require_device
  [[ -f "${1:-}" ]] || die "usage: $0 scan FILE.png"
  local dir="/sdcard/Android/data/$PACKAGE/files"
  adb shell mkdir -p "$dir"
  adb push "$1" "$dir/scan.png" >/dev/null 2>&1 || die "could not copy $1 to the device"
  adb shell am broadcast -a io.bmux.android.SCAN_IMAGE -p "$PACKAGE" --es path scan.png >/dev/null
}

host_pair() {
  local via=paste
  case "${1:-}" in
    "") ;;
    --scan) via=scan ;;
    --link) via=link ;;
    --scheme) via=scheme ;;
    *) usage ;;
  esac
  require_device
  host_running || die "the host is not running; run '$0 host start' first"
  stop_pair_drive
  # Start clean on both sides: the host will not pair a device it already has, and the
  # app keeps one host per alias. Clearing the app's data gives it a new device key.
  # Revoked devices keep their name, so revoke by key.
  local key
  for key in $(host_bmux remote status --json 2>/dev/null | python3 -I -c '
import json, sys
for device in json.load(sys.stdin)["host"].get("devices") or []:
    if device["name"] == "emulator" and device["state"] != "revoked":
        print(device["device_key"])
'); do
    host_bmux remote revoke "$key" >/dev/null 2>&1 || true
  done
  adb shell pm clear "$PACKAGE" >/dev/null
  # The drive session itself runs under your environment (that is where `bmux drive`
  # finds it again); only the program it runs gets the host's.
  local env_args=() name value
  while IFS='=' read -r name value; do
    env_args+=(--env "$name=$value")
  done < <(host_env env | grep -E '^(BMUX_[A-Z_]*|HOME|XDG_CONFIG_HOME|TERM)=')
  # However this ends (a failed step, an interrupt), the drive session goes with it.
  trap stop_pair_drive EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  "$BMUX" drive start --name android-pair --size 400x60 --no-screen "${env_args[@]}" \
    -- "$BMUX" remote pair --role full --name emulator >/dev/null
  "$BMUX" drive -s android-pair wait --text 'Pairing link:' --timeout 60 >/dev/null
  local link screen
  screen="$("$BMUX" drive -s android-pair look)"
  link="$(grep -o 'bmux-pair:[^[:space:]]*' <<<"$screen" | head -1)"
  [[ -n "$link" ]] || die "no pairing link on the host's screen"
  launch >/dev/null
  wait_for --text "Pairing link" --timeout 30 >/dev/null
  case "$via" in
    paste)
      tap --text "Pairing link" >/dev/null
      type_text "$link"
      tap --text "Save host as (optional)" >/dev/null
      type_text "$HOST_ALIAS"
      key BACK >/dev/null
      tap --text "Pair" >/dev/null
      ;;
    scan)
      # The QR code drawn on the host's terminal, as the camera would see it.
      local png="$STATE_DIR/pair-qr.png"
      printf '%s\n' "$screen" >"$STATE_DIR/pair-screen.txt"
      qr_png_from_screen "$STATE_DIR/pair-screen.txt" "$png"
      tap --text "Save host as (optional)" >/dev/null
      type_text "$HOST_ALIAS"
      key BACK >/dev/null
      adb shell pm grant "$PACKAGE" android.permission.CAMERA
      tap --text "Scan QR" >/dev/null
      wait_for --text "Point the camera" --timeout 30 >/dev/null
      scan_image "$png"
      ;;
    link | scheme)
      # As a verified App Link (or another app) delivers it: straight to this app.
      local opened="$link"
      if [[ "$via" == link ]]; then
        opened="$(grep -o 'https://[^[:space:]]*/p#[^[:space:]]*' <<<"$screen" | head -1)"
        [[ -n "$opened" ]] || die "no phone link on the host's screen"
      fi
      adb shell "am start -a android.intent.action.VIEW -p $PACKAGE -d '$opened'" >/dev/null 2>&1
      wait_for --text "Host key" --timeout 30 >/dev/null
      tap --text "Save host as (optional)" >/dev/null
      type_text "$HOST_ALIAS"
      key BACK >/dev/null
      tap --text "Pair" >/dev/null
      ;;
  esac
  "$BMUX" drive -s android-pair wait --text '\[y/N\]' --timeout 60 >/dev/null ||
    die "the host never asked to approve (see '$BMUX drive -s android-pair look')"
  "$BMUX" drive -s android-pair type y --enter >/dev/null
  # The app says "Paired." once it has the approval. Only then end `remote pair`:
  # ending it sooner can close the pairing connection before the approval arrives.
  local saved=0
  wait_for --text "Paired." --timeout 30 >/dev/null && saved=1
  stop_pair_drive
  ((saved)) || die "the app did not save the host: $(ui | grep -i 'fail' | head -1)"
  echo "paired the app with the host as '$HOST_ALIAS'"
}

host() {
  case "${1:-}" in
    start) shift; host_start "$@" ;;
    stop) host_stop ;;
    pair) shift; host_pair "$@" ;;
    bmux) shift; host_bmux "$@" ;;
    *) usage ;;
  esac
}

run_tests() {
  require_device
  local results="$APP_DIR/app/build/outputs/androidTest-results/connected"
  rm -rf "$results"
  local status=0
  # Gradle uninstalls the app after instrumented tests unless told not to; keep it, so
  # `launch` still works afterwards.
  gradle generateUniffiKotlinBindings :app:connectedDebugAndroidTest \
    -Pandroid.injected.androidTest.leaveApksInstalledAfterRun=true "$@" || status=$?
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
            text = problem.get("message") or problem.text or ""
            print("         " + (text.splitlines() or [""])[0][:200])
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
  screen-text) screen_text ;;
  font)
    shift
    [[ $# -eq 1 ]] || usage
    require_device
    adb shell am broadcast -a io.bmux.android.SET_FONT -p "$PACKAGE" --ef size "$1" >/dev/null
    ;;
  tap) shift; tap "$@" ;;
  type) shift; type_text "$@" ;;
  key) shift; key "$@" ;;
  wait) shift; wait_for "$@" ;;
  logcat) shift; logcat "$@" ;;
  test) shift; run_tests "$@" ;;
  gradle) shift; gradle "$@" ;;
  host) shift; host "$@" ;;
  share) shift; share "$@" ;;
  keystore) keystore ;;
  release-apk) shift; release_apk "$@" ;;
  phone) shift; phone "$@" ;;
  scan) shift; scan_image "$@" ;;
  *) usage ;;
esac
