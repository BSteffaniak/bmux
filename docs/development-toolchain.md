# Nix-owned development toolchain

`flake.lock` is the Rust toolchain authority. The flake selects stable Rust from
its locked rust-overlay revision, not the current rustup stable channel. Update
that input deliberately with `nix flake update rust-overlay`, then validate the
new compiler. There is no independently maintained rust-toolchain.toml.
`msrv` in each `clippy.toml` names the same version, so that a newer Clippy does not
suggest what the locked compiler lacks; raise it with the input.

## Terminals, scripts, and agents

Use direnv (`direnv allow`) or enter `nix develop`. Noninteractive entry points:

```sh
nix develop --command cargo clippy --all-targets -- -D warnings
nix develop --command cargo nextest run --no-fail-fast
nix develop --command ./scripts/smoke-pty-runtime.sh
```

Launch editors from the shell (`nix develop --command code .`, for example) so
rust-analyzer and its Cargo subprocesses inherit the compiler selection. Restart
existing editor processes after a toolchain update; opening a new terminal does
not update an already-running language server. The shell includes rust-analyzer,
clippy, rustfmt, cargo-nextest, and cargo-machete.

The shell explicitly selects rustc/rustdoc, verifies Rust executable provenance,
and rejects inherited compiler wrappers. Build artifacts live in
`target/nix/<toolchain-store-identity>` for this checkout. Different Nix
compilers
and ordinary non-Nix builds do not share that directory. Scripts must honor
`CARGO_TARGET_DIR`; use `$CARGO_TARGET_DIR/debug/bmux` inside the shell rather
than the legacy `target/debug/bmux` path. Old artifacts need not be deleted.

Debug builds keep their debug information beside the build rather than inside
each executable: the shell sets `CARGO_PROFILE_DEV_SPLIT_DEBUGINFO=unpacked`, so
on Linux the DWARF lives in `.dwo` files in the target directory, which
debuggers and backtraces read in place. A debug `bmux` with its debug
information inside weighs gigabytes, and every link, Cargo uplift copy and
executable identity check paid for it. It is set in the shell, not in
`Cargo.toml`, because Windows accepts only packed debug information.

The shell does not intercept arbitrary commands launched outside it. Such builds
are not the supported development entry point. A conflicting compiler wrapper
must be explicitly unset before entering the shell.

## Android shell

The Android SDK is not in the default shell. `nix develop .#android` is the
default shell plus a pinned, read-only Android SDK: platform 36, build-tools,
the NDK, the emulator and one Google APIs system image for the host's ABI
(x86_64, or arm64-v8a on ARM hosts), with `cargo-ndk`. Nix fetches the SDK only
when something enters this shell, and only `flake.nix` and Gradle name its
versions: `compileSdk`, `buildToolsVersion` and `ndkVersion` in
`apps/android/app/build.gradle.kts` must match the flake, because Gradle cannot
download into the Nix store.

The shell sets `ANDROID_HOME`, `ANDROID_SDK_ROOT`, `ANDROID_NDK_HOME` and
`BMUX_ANDROID_ABI`, puts `adb` and `emulator` on `PATH`, and points Gradle at
the SDK's `aapt2` (`android.aapt2FromMavenOverride`). The `aapt2` Gradle
downloads is dynamically linked and does not run on NixOS.

`scripts/android.sh` enters the shell by itself. It boots a headless emulator
(`start`), builds and installs the app (`install`), and lets a person or agent
see and drive it: `screenshot`, `ui` (visible elements with their tap
coordinates), `tap`, `type`, `key`, `wait`, `logcat` and `test`
(instrumented tests). Its virtual device lives in `target/android/avd`, apart
from `~/.android` and Android Studio's. The emulator needs a usable `/dev/kvm`.
Inside the emulator, the host machine is `10.0.2.2`.

To use Android Studio, launch it from the shell
(`nix develop .#android --command android-studio apps/android`) or set
`sdk.dir` in the gitignored `apps/android/local.properties` to the shell's
`$ANDROID_HOME`.

## Test temporary directories

On Unix, `cargo nextest` runs a setup script
(`scripts/nextest-test-tmpdir.sh`, configured in `.config/nextest.toml`) that
points every test's `TMPDIR` at a private per-user directory under `/tmp`,
resolved to its real path (`/private/tmp/bmux-test-<uid>` on macOS). Host
temporary directories are symlinked on macOS and long under `nix develop`;
tests then saw symlinked ancestors that private caches and retained executables
deliberately reject, `/private/tmp` where they built `/tmp`, and Unix socket
paths past the platform limit. Tests still create unique directories inside it,
so concurrent runs are safe. Tests that need a path independent of nextest (for
example under plain `cargo test`) should canonicalize their temporary root.

The same script points `BMUX_EXECUTABLE_DIGEST_CACHE` at a directory inside it.
BMUX remembers each executable's SHA-256 by its file identity (and where
verified
retained images of it were published), so a build is hashed once per run, and
later servers hard-link its retained image instead of copying it. Hard links do not cross
mounts, so the directory has to be on the mount of the tests' state. Without nextest,
`bmux_test_tmp::share_executable_digests` selects the same directory. Outside tests
the cache lives in the user's cache directory, found from the account database,
so processes with an isolated `HOME` share it too.

It also lets tests load no GPU driver but Mesa's software Vulkan (lavapipe), where
that is installed: `VK_DRIVER_FILES` and `VK_ICD_FILENAMES` name it, and
`__EGL_VENDOR_LIBRARY_FILENAMES=/dev/null` keeps OpenGL's drivers away. A run then
behaves the same whatever GPU the machine has, and never waits for one. To test on
real hardware, set `VK_DRIVER_FILES` to its driver, or `BMUX_GPU_TESTS=hardware` to
load every driver. `cargo test` runs no setup script and loads them all.

The same script stops every Unix nextest run if the process umask allows group
or other write bits (such as Ubuntu's default `0002`), because build output and
test directories created under that umask are rejected by bmux's protected-path
checks. Nextest runs setup scripts after Cargo finishes building and before any
tests execute; the message tells the caller to use `umask 022` and remove
group/other write bits from `${CARGO_TARGET_DIR:-target}`.

A Mac has no software adapter, and its tests draw with Metal, whose driver is part
of the system. Anywhere else tests that draw fail without lavapipe or WARP, so that
missing coverage shows. On a machine that can have neither,
`cargo nextest run --profile no-gpu` leaves out the tests that need an adapter and
counts them as skipped.

## CI and native platforms

The reusable `rust-version.yml` workflow evaluates the exact Rust version from
this checkout's locked flake. Existing native CI and release jobs install that
version through rustup, including Windows, where Nix cannot provide a native
shell. This is a transport of the Nix decision, not an independently floating
version. Cross-compilation target installation remains job-specific.

A source pin is not updated automatically by development environment entry.
No runtime, user configuration, or build cache is deleted by this setup.
