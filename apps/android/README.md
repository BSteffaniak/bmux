# bmux Android app

Android client for connection-first bmux remote workflows.

Paired-host status: the app is a paired bmux device, like `bmux connect` on a
desktop.

- Pairing: tap Scan QR and scan the code `bmux remote pair` shows (the camera
  is asked for only then), or paste its link (hidden input); compare the
  phrase both devices show, and approve on the host. The host is saved with its
  pinned host key and granted role. Scanning the code with the phone's own
  camera opens its `https://bmux.dev/p#…` link: the release app claims it as a
  verified App Link (`packages/docs-site/static-root/.well-known/assetlinks.json`),
  and the app also takes the `bmux-pair:` form. A link opened that way, by any
  app, only offers the pairing, with the host key it pins to compare with the
  one `bmux remote pair` prints; nothing dials until Pair is tapped, and an
  open terminal stays open.
- Paired host list with connect, terminal, reconnect and forget actions.
- Device key and saved hosts live in the Rust core under
  `noBackupFilesDir/bmux`; encrypted preferences keep only the last host and
  per-host connection health.
- Reconnect foreground service retries `connect` with exponential backoff.
- Old saved targets (`iroh://`, `ssh://`, `host:port`) are not migrated; pair
  again. LAN discovery and SSH host-key pinning were removed with them.

Terminal: the app runs bmux's full attach client (the same one bterm embeds:
panes, sidebar, tab bar, palette, prompts) over the paired host's connection and
draws it with bterm's wgpu renderer into a `SurfaceView`
(`docs/mobile-adr-0002-native-attach.md`). The keyboard, IME, gestures (tap to
click or focus a pane, drag to scroll, long-press and drag to select: lifting
copies to the Android clipboard) and an extra-keys row (Esc, sticky Ctrl and
Alt,
Tab, Paste, arrows) are native. Pinching zooms the text; each host remembers its
size. The ☰ drawer lists the host's tabs (tap one to switch this view to it)
and
runs pane actions (new tab, split, zoom, close) in this view, as keybindings do.
A
lost connection (airplane mode, a network change) reconnects to the same session
by itself; the terminal says so meanwhile.

Links: a program's hyperlinks (OSC 8, as `ls --hyperlink` or `gh` print them)
open
in the browser or mail app when tapped; other schemes are ignored.

Connections: only an open terminal stays connected. "Disconnect" (or Back)
leaves it; with the app in the background for 30 s it disconnects by itself, and
returning reconnects. "Check" on a host card only tests that the host answers.

Agents: "Watch agents" on a host card keeps a foreground service watching that
host's coding agents (`bmux agents`). An agent that needs you (blocked on a
question or an approval) or finished its work becomes a notification; tapping it
opens the host's terminal on that agent's session. It checks once a minute over
a fresh connection and keeps nothing open in between (an open connection's
keep-alives would hold the radio awake), so a notification can lag by up to a
minute. "Stop watching", or Stop on its notification, ends it; otherwise it
survives the app being closed. A selection that starts at
the screen's left
edge is taken by Android's back gesture; start it from the other end. Opening a
session only watches it at the size
another terminal gave it; typing on the phone sizes it to the phone
(`docs/viewport-sizing.md`).

Earlier milestones: M6 added the `alpha` build type (`io.bmux.android.alpha`),
`packageInternalAlpha`, alpha telemetry in logcat (`BmuxAlpha`) and the internal
test checklist.

## Develop

The SDK, NDK, emulator and `cargo-ndk` come from `nix develop .#android` (see
`docs/development-toolchain.md`). `scripts/android.sh` enters that shell itself:

```sh
scripts/android.sh start        # headless emulator (target/android/avd)
scripts/android.sh install      # FFI library, Kotlin bindings, debug APK
scripts/android.sh launch
scripts/android.sh screenshot   # prints the PNG path
scripts/android.sh ui           # visible elements and their tap coordinates
scripts/android.sh screen-text  # the open terminal's exact text (it draws its own pixels)
scripts/android.sh tap --text "Pair"
scripts/android.sh logcat
scripts/android.sh test         # instrumented tests (connectedDebugAndroidTest)
scripts/android.sh stop
```

`scripts/android.sh gradle TASK...` runs any other Gradle task with the
emulator's ABI. A bmux on this machine is `10.0.2.2` from inside the emulator.

A host to attach to, isolated from your own bmux (it needs this checkout's
`bmux`: `cargo build --bin bmux`):

```sh
scripts/android.sh host start   # a bmux server with session `main`, QUIC on 10.0.2.2
scripts/android.sh host pair    # pair the installed app as `dev`, approving on the host
scripts/android.sh host bmux list-sessions
scripts/android.sh host stop
```

Then open `dev`'s terminal in the app.

On a phone, on the same Wi-Fi as this machine:

```sh
scripts/android.sh share             # build an arm64 APK, serve it, print a QR code
scripts/android.sh host start --lan  # a host the phone reaches (LAN, plus the relay)
scripts/android.sh host bmux remote pair
```

Scan the first QR code with the phone's camera and install the APK (allow
installs
from the browser when Android asks). Then scan the pairing QR code that
`remote pair` prints: the app opens with the link filled in. Tap Pair, compare
the
phrases and approve on the host. The download port (8000 by default,
`ANDROID_SHARE_PORT`) must be open in the machine's firewall.

That APK is the debug app, "bmux debug" (`io.bmux.android.debug`), signed with
this machine's debug key, so later `share` builds install over it.

The release app, "bmux" (`io.bmux.android`), is signed with the project's
release
key. It installs beside the debug app, and only builds signed with that same key
can update it, so the key must never be lost. GitHub keeps a copy as the
`BMUX_ANDROID_KEYSTORE_BASE64` and `BMUX_ANDROID_KEYSTORE_PASSWORD` secrets, but
secrets can't be read back out, so keep a backup elsewhere too. On a machine
that has the key at `~/.config/bmux/android/release.jks` (with its password in
`release.password`; `scripts/android.sh keystore` makes a new one only when none
exists):

```sh
scripts/android.sh share --release              # serve a signed APK to the phone
scripts/android.sh release-apk DIR               # just build it into DIR
```

`release-apk` stamps the version name (the workspace version plus the commit,
or `--version`) and a version code that counts commits, so a later build always
updates an earlier one. It fails rather than produce an unsigned APK. Gradle
itself reads the key from `bmux.android.keystore` and
`bmux.android.keystorePassword` (or `BMUX_ANDROID_KEYSTORE` and
`BMUX_ANDROID_KEYSTORE_PASSWORD`).

CI builds the same signed APK. Every push to master uploads it as the
`bmux-android-master` artifact of the Android workflow, and every release
(stable `v*` tags, and nightly prereleases) attaches
`bmux-android-<version>-arm64-v8a.apk` to the GitHub release.
`scripts/android-release-qr.sh` then puts an "Install on Android" QR code at the
top of the release notes: scanning it on a phone downloads that APK.

To drive the phone from this machine as the emulator is driven, turn on
Developer options > Wireless debugging on it and:

```sh
scripts/android.sh phone pair 192.168.1.20:37000 123456   # "Pair device with pairing code"
scripts/android.sh phone connect 192.168.1.20:41000       # the address on that screen
ANDROID_DEVICE=phone scripts/android.sh install           # optimized core for the phone
ANDROID_DEVICE=phone scripts/android.sh screen-text
```

## Gradle tasks

Run these inside `nix develop .#android`, from `apps/android`:

- `./gradlew generateUniffiKotlinBindings` builds `bmux_mobile_ffi` and its
  `uniffi-bindgen` binary for the host (same UniFFI version as the library),
  then writes the Kotlin bindings to `app/src/main/java/uniffi` (gitignored).
- Every app build first runs `buildAndroidFfiLibs`: `cargo ndk` builds
  `libbmux_mobile_ffi.so` into `generated/jniLibs` for the ABIs in
  `-Pbmux.android.abis=...` (default `arm64-v8a`; the script passes the
  emulator's), next to the NDK's `libc++_shared.so`, which C++ in the
  dependency tree needs. Release app builds, and debug builds with
  `-Pbmux.android.cargoRelease=true`, use Cargo's `mobile` profile (fat LTO,
  optimized for size).
- `./gradlew packageInternalAlpha` builds the alpha APK.
- `./gradlew collectAlphaLogs` writes the `BmuxAlpha` logcat lines to
  `logs/alpha/bmux-alpha-<timestamp>.log`.

Main UI file:

- `app/src/main/java/io/bmux/android/MainActivity.kt`

Product direction for v1:

- pair once, then connect to saved hosts from anywhere (direct or relay)
- session selection and reconnect workflows
- background reconnect via Android foreground service

See:

- `docs/mobile-m0-architecture.md`
- `docs/mobile-ffi-contract.md`
- `apps/android/docs/internal-alpha-checklist.md`
