# Release tasks

## Product build feature selection

```sh
cargo xtask build --profile release --features bmux_cli/bench
cargo xtask build --features 'bmux_cli/bench,bmux_cli/fail-on-warnings'
cargo xtask build --features bmux_cli/bench --features bmux_cli/fail-on-warnings
```

`build` forwards repeatable `--features FEATURES` (also `--features=FEATURES`),
`--all-features`, and `--no-default-features` to the product Cargo build.
Feature lists retain Cargo's comma/space-separated and package-qualified syntax.
Prefer `package/feature` because the product build selects the CLI and
installer packages together. Cargo validates feature names;
xtask does not add packages or silently map features to the CLI.
`--all-features` and `--no-default-features` apply to the selected packages,
using Cargo's normal semantics. Without these options, existing defaults are
unchanged. These options are scoped to `xtask build`, not the staging or Bterm
packaging commands.

These are explicit repository tasks, not Cargo build-script hooks. They do not
initialize a plugin runtime or contact a daemon.

```
cargo xtask stage --target TARGET --artifact-dir DIR --destination DIR
cargo xtask install SOURCE DESTINATION [--binary-name bmux-SLOT]
cargo xtask install SOURCE --prefix PREFIX --version VERSION
```

A locally staged payload is `bmux`, the Rust installer `bmux-install`, and
`artifacts.json`. Releases are packaged by `clippier dist` instead (see
docs/distribution.md).
`--activate-version VERSION` is an alias for `--version`. Version activation and
slot renaming are mutually exclusive. Install destinations must be absent or
empty dedicated directories. Unix activation retains immutable version
directories
and atomically replaces only `PREFIX/bin/bmux`, under an exclusive publication
lock. A failed activation may retain a fully published but inactive version;
retrying that immutable version is explicitly refused, never overwritten.

`cargo xtask build` selects the `bmux` and `xtask` binaries explicitly, using
`--locked --target --profile`. Stage renames the target `xtask` binary to
`bmux-install` (`.exe` on Windows); invocation under that basename defaults to
the
install task, without an `install` subcommand. The host task can install
cross-target
inventories without executing their binaries. Windows inventories include
`bmux.exe` and `bmux-install.exe`; symlink activation is Unix-only. Supported
targets are x86_64/aarch64 Darwin and
Linux GNU/musl, and x86_64 Windows MSVC.

The inventory is schema 1 and records the target plus each member's SHA-256 and
length. Inventories written by older releases may also carry plugin helper
members, their `declaration`s and `unavailable_auxiliary_executables`; these
are still read, verified and preserved, but never produced.
Install verifies every member, rejects unlisted payload members,
unsafe/duplicate
names and symlinked files or path ancestors, then copies into a private staging
directory and verifies the copied bytes before atomic publication. Existing
files
are never overwritten. On Unix files and directories are synchronized before
success. Windows uses atomic directory publication but does not claim POSIX
symlink activation or directory-fsync semantics. Installation prefixes must be
locally owned/trusted; pathname checks do not confer protection against an actor
with concurrent write authority over an ancestor directory.

Public download consumers must verify the archive checksum and reject unsafe
archive entries **before** extraction and execution of `bmux-install`. Inventory
hashes alone are not an authenticity signature. No Python installer is shipped.

## Bterm bundles

Inside the development shell, build and package without launching:

```sh
cargo xtask bterm build
```

Or build, package and launch:

```sh
cargo xtask bterm run
```

Both commands detect the compiler host and Cargo target directory, incrementally
build both binaries, and stage and verify a fresh bundle. `build` prints its
location and stops: it neither resolves runtime state nor executes either
binary.
`run` then launches it directly so errors remain visible. Bundles are immutable:
identical inputs reuse a verified generation; changed inputs publish a new one
at
`bterm-run/<host>/bundles/<manifest-sha256>/Bterm.app` on macOS (`Bterm` on
Linux).
`bterm-run/<host>/latest.json` is an atomically updated informational reference.
Older generations (including pre-generation legacy bundles) are retained so live
daemons never lose their artifact paths. Corrupt generations
are rejected, never overwritten. Concurrent builds/runs serialize publication;
publication locks are released before launching a window. Persistent
state lives separately under `${XDG_STATE_HOME:-$HOME/.local/state}/bterm-dev/`,
keyed by the canonical checkout path; rebuilding or cleaning Cargo artifacts
never replaces it. Socket paths are length-checked before launch. Closing the
window detaches without stopping that runtime. An
incompatible existing runtime is reported, not silently replaced or redirected.
Windows native execution is not currently supported by this command.

Low-level packaging operations (staging requires a new destination):

```sh
cargo xtask bterm stage --target TARGET --artifact-dir DIR --destination ABSENT_DIR
cargo xtask bterm verify --target TARGET --root EXECUTABLE_DIRECTORY
```

Staging copies the actual `bterm` frontend plus the BMUX product payload:
companion, installer and `artifacts.json`. That inventory and the installer
bytes are covered by the Bterm bundle manifest. It also includes four
bundled JetBrains Mono Nerd Font faces and font/project notices. Static plugins
remain part of
the BMUX companion. Both processes retain independent lifetimes; packaging never
starts a runtime. The schema-2 `bterm-bundle.json` beside the executables
records
`bterm-bmux-v1`, the exact target, and relative paths with SHA-256 checksums.
Files over 8 MiB, except the companion, also list the checksums of their 8 MiB
pieces with piece count and exact length. Bterm verifies those on every start,
several at a time, instead of the whole file's checksum; staging takes both from
one read and `verify` checks both. Schema-1 bundles, without pieces, still load.
This is corruption detection, not signing or publisher authentication. Runtime
compatibility is separately negotiated over IPC.

Linux includes `share/applications/bterm.desktop`; a distributor must expose the
bundle's `bterm` on its launcher PATH. macOS produces `Contents/MacOS` plus an
Info.plist; use a `.app` destination. Windows uses explicit `.exe` paths. No
installer, signing, registration, or live user-directory mutation is performed.
Verification rejects traversal, symlinks, duplicate paths/required roles,
missing
companions, wrong targets and corrupt bytes without executing either binary.

The Bterm bundle CI builds real binaries and checks staged executable `--help`
on Linux/macOS/Windows with the flake-selected compiler. Windows backend
availability remains an application-level explicit error, not a claimed working
GUI. Fixture tests cover all layouts on every host; native window/device testing
still requires each platform and is not implied by bundle verification.
