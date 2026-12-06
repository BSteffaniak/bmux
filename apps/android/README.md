# bmux Android app

Android client for connection-first bmux remote workflows.

Paired-host status: the app is a paired bmux device, like `bmux connect` on a
desktop.

- Pairing: paste the `bmux-pair:` link from `bmux remote pair` on the host
  (hidden input), compare the phrase both devices show, and approve on the
  host. The host is saved with its pinned host key and granted role.
- Paired host list with connect, terminal, reconnect and forget actions.
- Device key and saved hosts live in the Rust core under
  `noBackupFilesDir/bmux`; encrypted preferences keep only the last host and
  per-host connection health.
- Reconnect foreground service retries `connect` with exponential backoff.
- Old saved targets (`iroh://`, `ssh://`, `host:port`) are not migrated; pair
  again. LAN discovery and SSH host-key pinning were removed with them.

Earlier milestones: M6 added the `alpha` build type (`io.bmux.android.alpha`),
`packageInternalAlpha`, alpha telemetry in logcat (`BmuxAlpha`) and the internal
test checklist; M7 started the terminal renderer (`org.connectbot:termlib`).

## Develop

The SDK, NDK, emulator and `cargo-ndk` come from `nix develop .#android` (see
`docs/development-toolchain.md`). `scripts/android.sh` enters that shell itself:

```sh
scripts/android.sh start        # headless emulator (target/android/avd)
scripts/android.sh install      # FFI library, Kotlin bindings, debug APK
scripts/android.sh launch
scripts/android.sh screenshot   # prints the PNG path
scripts/android.sh ui           # visible elements and their tap coordinates
scripts/android.sh tap --text "Pair"
scripts/android.sh logcat
scripts/android.sh test         # instrumented tests (connectedDebugAndroidTest)
scripts/android.sh stop
```

`scripts/android.sh gradle TASK...` runs any other Gradle task with the
emulator's ABI. A bmux on this machine is `10.0.2.2` from inside the emulator.

## Gradle tasks

Run these inside `nix develop .#android`, from `apps/android`:

- `./gradlew generateUniffiKotlinBindings` builds `bmux_mobile_ffi` and its
  `uniffi-bindgen` binary for the host (same UniFFI version as the library),
  then writes the Kotlin bindings to `app/src/main/java/uniffi` (gitignored).
- Every app build first runs `buildAndroidFfiLibs`: `cargo ndk` builds
  `libbmux_mobile_ffi.so` into `generated/jniLibs` for the ABIs in
  `-Pbmux.android.abis=...` (default `arm64-v8a`; the script passes the
  emulator's).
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
