# bmux

[![Build and Test](https://github.com/BSteffaniak/bmux/actions/workflows/ci.yml/badge.svg)](https://github.com/BSteffaniak/bmux/actions/workflows/ci.yml)

**A Rust terminal multiplexer and reusable terminal UI framework.**

bmux combines server-backed terminal sessions with independent client views,
modal interaction, typed plugin services, and composable themes. The UI
framework can also be used without the multiplexer.

> **Early alpha.** APIs, configuration, and terminal compatibility are evolving. Source installation is the supported path described here. Package-release workflows exist, but npm/package-server availability must not be inferred from those workflows.

## Capabilities

- Persistent server-backed sessions and multi-client views.
- Plugin-owned session, window, workspace, permission, and command behavior.
- A domain-neutral TUI framework with layout, painting, input, selection, damage tracking, and reusable controls.
- Additive theme stacks, mode-aware overlays, and plugin-owned interactive components.
- Kitty, Sixel, and iTerm2 image handling, subject to host-terminal support and implemented protocol operations.
- Remote connections, recording/export, and runtime diagnostics.

## Installation

Install Git, Nix, and a native build toolchain. macOS and Linux are primary
terminal environments; the repository also contains Windows support and
platform-specific release configuration. A release target is not a guarantee of
identical behavior on every terminal/OS combination.

```sh
git clone https://github.com/BSteffaniak/bmux.git
cd bmux
nix develop
cargo xtask build --profile release
TARGET="$(rustc -vV | awk '/^host:/ { print $2 }')"
"$CARGO_TARGET_DIR/$TARGET/release/bmux" --help
"$CARGO_TARGET_DIR/$TARGET/release/bmux"
```

On Windows, install a release from PowerShell with
`irm https://packages.bmux.dev/install.ps1 | iex`. A source build is at
`%CARGO_TARGET_DIR%\x86_64-pc-windows-msvc\release\bmux.exe` after
`cargo xtask build --profile release` (or `target\release\bmux.exe` after a
plain `cargo build --release -p bmux_cli -p bmux_gpu_probe`). Use the built
binary's full path, or add its directory to `PATH` before using the examples
below.

Published builds are the `speed` release flavour: profile-guided, trained on a few
headless playbooks. `scripts/build-flavour.sh [--flavour speed|lean|plain] bmux` builds a
flavour locally (`lean`: hot-code ordering for a smaller resident executable, Linux;
`plain`: an ordinary release build), as do the Nix packages `bmux` (speed), `bmux-lean` and
`bmux-plain` (`nix build .#bmux-lean`; the published `release` feature set; they do not build yet,
as bcode's build scripts read files outside their vendored crates). A flavour that
cannot be made falls back to plain with a warning; `bmux --version` and `bmux doctor` name
what a build became. See [packages/build-flavour](packages/build-flavour/README.md).

## Current CLI Workflow

Running without a subcommand starts or reuses a local server, creates a session
when needed, and attaches.

```sh
bmux new-session dev
bmux list-sessions
bmux attach dev
```

Inside an attached session, `Ctrl-A d` or `bmux detach` disconnects the client without intentionally terminating the session. Read [configuration profiles](docs/config-profiles.md) for modal and tmux-compatible interaction rather than assuming another multiplexer’s keybindings.

## Architecture

| Layer                                            | Responsibility                                                                       |
| ------------------------------------------------ | ------------------------------------------------------------------------------------ |
| [`bmux_tui`](packages/tui)                       | Domain-neutral geometry, layout, paint, scenes, and terminal presentation primitives |
| [`bmux_tui_components`](packages/tui-components) | Reusable controls with caller-owned state                                            |
| [`bmux_tui_runtime`](packages/tui-runtime)       | Scheduling, events, and presentation lifecycle                                       |
| [Plugin APIs and services](docs/plugins.md)      | Typed product behavior and extension contracts                                       |
| [Theme plugin](plugins/theme-plugin)             | Theme selection and composition                                                      |
| [Image handling](docs/images.md)                 | Protocol interception, storage, and presentation                                     |
| [Window shaders](docs/bterm-shaders.md)          | Post-processing of bterm's windows: CRT looks, Ghostty and custom shaders            |

Read the [TUI framework guide](docs/tui-framework.md) for reusable APIs and ownership boundaries. Sessions surviving client disconnects do not imply that arbitrary foreground processes survive a machine restart.

## Terminal benchmarks

BMUX owns a portable Rust benchmark library and executable, with configurable
profiles, raw samples, uncertainty-aware comparisons, and an inline terminal UI.

```sh
cargo run --release -p bmux_bench_cli -- run --profile quick
cargo run --release -p bmux_bench_cli -- run --internal --case plain-logs
cargo run --release -p bmux_cli --features bench -- bench list
```

Run the portable suite inside each terminal you want to compare. Artifacts are
retained by default. Accepted bytes and protocol replies are **not** completed
visible rendering; results keep those measurement boundaries explicit. See the
[benchmark guide](packages/bench-cli/README.md) and
[library API](packages/bench/README.md).

## Record an interactive terminal

```sh
bmux record -- lazygit
bmux record --gif ./demo.gif -- nvim
```

Quit the program normally to restore the terminal and finalize the recording.
See [recorded processes](docs/recording-process.md) for raw/text exports,
headless agent interaction, and explicit recovery.

## Documentation

- [CLI workflows and advanced examples](docs/cli-workflows.md)
- [Concepts](docs/concepts.md) and [configuration profiles](docs/config-profiles.md)
- [Which clipboard a server is given, and turning that off](docs/clipboard-sync.md)
- [Changing the configuration while bmux runs](docs/live-configuration.md)
- [Plugins](docs/plugins.md) and [window presentation](docs/tab-presentations.md)
- [Images and compression](docs/images.md)
- [Shared Rust/WASM browser rendering](docs/browser-rendering.md) (local read-only view)
- [Operations](docs/operations.md) and [testing](TESTING.md)

Remote access and login startup are opt-in operations. Review their network
exposure and supervision behavior before enabling them. Remote access is off
until `bmux remote enable`, and only devices you approve while pairing can
connect; see [Remote access and pairing](docs/remote-pairing.md).
`bmux machine` creates remote machines and attaches to bmux on them; see the
[machines plugin](plugins/machines-plugin/README.md).

## Development

```sh
clippier fmt
cargo check -p bmux_cli
cargo test -p bmux_cli
```

For code changes, follow [AGENTS.md](AGENTS.md): warning-free clippy, the nextest suite, dependency checks, and relevant PTY/compatibility tests. Docs-only changes use link, Markdown, and documentation-snippet checks. Report the platform and terminal alongside non-sensitive reproductions in [GitHub Issues](https://github.com/BSteffaniak/bmux/issues).

Native plugins are trusted code, not sandboxed extensions. Report security-sensitive issues privately to [bradensteffaniak@gmail.com](mailto:bradensteffaniak@gmail.com), without credentials or private recordings. No response-time guarantee is implied.

## License

[Mozilla Public License 2.0](LICENSE). Bundled fonts retain their [upstream licenses](packages/fonts/licenses).
