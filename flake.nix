{
  description = "bmux development environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    cargoMacheteSrc = {
      url = "github:BSteffaniak/cargo-machete/ignored-dirs";
      flake = false;
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      rust-overlay,
      cargoMacheteSrc,
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
          config = {
            allowUnfreePredicate =
              pkg:
              builtins.elem (nixpkgs.lib.getName pkg) [ "codeql" ]
              # The Android SDK and its components (platform, tools, NDK, emulator, system
              # image). nixpkgs names them after their archive files, so match androidenv's
              # shared meta; this predicate runs before meta.position is filled in.
              || (pkg.meta.homepage or null) == "https://developer.android.com/tools";
            # Only `nix develop .#android` evaluates the Android SDK, so the default
            # shell never downloads it.
            android_sdk.accept_license = true;
          };
        };
        cargoMachete = pkgs.rustPlatform.buildRustPackage {
          pname = "cargo-machete";
          version = "ignored-dirs";
          src = cargoMacheteSrc;
          cargoLock = {
            lockFile = "${cargoMacheteSrc}/Cargo.lock";
          };
          doCheck = false;
        };
        # Match the bootstrap/install scripts and CI without updating locked nixpkgs.
        liveOpenTofuRelease =
          {
            x86_64-linux = {
              platform = "linux_amd64";
              sha256 = "300afb3fc69a1fb9308503478f77b2c3f70f41b49938afdf1cc18f5cc99a96ed";
            };
            aarch64-linux = {
              platform = "linux_arm64";
              sha256 = "28138e507c4988d9df8a92dd7f38b049b28aa301aae3c8120e068c276f28f279";
            };
            x86_64-darwin = {
              platform = "darwin_amd64";
              sha256 = "950d347dfaddacb876231cf96acd8d762774211dc881011747f546b0eea8b524";
            };
            aarch64-darwin = {
              platform = "darwin_arm64";
              sha256 = "42bbe0932dd3482a0f605cc205d9dccfa11f45794f0755aa41b0e6e3a78af803";
            };
          }
          .${system};
        liveOpenTofu = pkgs.stdenvNoCC.mkDerivation {
          pname = "opentofu";
          version = "1.10.9";
          src = pkgs.fetchurl {
            url = "https://github.com/opentofu/opentofu/releases/download/v1.10.9/tofu_1.10.9_${liveOpenTofuRelease.platform}.zip";
            inherit (liveOpenTofuRelease) sha256;
          };
          nativeBuildInputs = [ pkgs.unzip ];
          sourceRoot = ".";
          dontConfigure = true;
          dontBuild = true;
          installPhase = ''
            runHook preInstall
            install -Dm755 tofu "$out/bin/tofu"
            runHook postInstall
          '';
          meta = {
            description = "Pinned OpenTofu for BMUX live deployment";
            license = pkgs.lib.licenses.mpl20;
            mainProgram = "tofu";
          };
        };
        # The locked nextest release includes the macOS capture-pipe spawn fix.
        cargoNextest = pkgs.cargo-nextest;
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [
            "rustfmt"
            "clippy"
            "rust-src"
          ];
          targets = [
            "aarch64-linux-android"
            "x86_64-linux-android"
            "armv7-linux-androideabi"
            "wasm32-unknown-unknown"
          ];
        };
        # LLVM's profiling tools (llvm-profdata, llvm-cov) of the same Rust release, for reading the
        # execution counts of coverage-instrumented builds (scripts/perf-render.py work). Kept out of
        # the dev shell's toolchain so its store path, and the cargo target directory named after
        # it, do not change.
        llvmTools = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "llvm-tools-preview" ];
        };
        # Just llvm-profdata and llvm-cov of `llvmTools` (rustc's own LLVM), on the dev shell's
        # PATH without its cargo and rustc: `speed` release builds (scripts/build-flavour.sh)
        # merge their training profiles with it; llvm-strip strips `lean` builds.
        llvmProfileTools = pkgs.runCommand "llvm-profile-tools" { } ''
          mkdir -p $out/bin
          for tool in llvm-profdata llvm-cov llvm-strip; do
            ln -s ${llvmTools}/lib/rustlib/*/bin/$tool $out/bin/$tool
          done
        '';
        # The same Rust release with an aarch64 Linux target, for `nix develop .#aarch64` on
        # x86-64 Linux: tests of aarch64 SIMD kernels run under QEMU's user-mode emulation. A
        # toolchain of its own, for the reason above; static musl binaries, linked with Rust's
        # own linker, so no cross C toolchain is needed (crates that compile C do not build).
        aarch64Shell =
          let
            toolchain = pkgs.rust-bin.stable.latest.default.override {
              targets = [ "aarch64-unknown-linux-musl" ];
            };
          in
          pkgs.mkShell {
            packages = [
              toolchain
              pkgs.qemu-user
            ];
            CARGO_BUILD_TARGET = "aarch64-unknown-linux-musl";
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER = "rust-lld";
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUNNER = "qemu-aarch64 -cpu max";
            # Entering from the default shell, its compiler would win otherwise.
            RUSTC = "${toolchain}/bin/rustc";
            RUSTDOC = "${toolchain}/bin/rustdoc";
            shellHook = ''
              export PATH="${toolchain}/bin:$PATH"
              export CARGO_TARGET_DIR="$(git rev-parse --show-toplevel 2>/dev/null || pwd -P)/target/aarch64"
            '';
          };
        # Android SDK for `nix develop .#android` only. Versions match
        # apps/android/app/build.gradle.kts (compileSdk, buildToolsVersion, ndkVersion);
        # the SDK is read-only, so Gradle cannot download a missing one.
        androidAbi = if pkgs.stdenv.hostPlatform.isAarch64 then "arm64-v8a" else "x86_64";
        androidBuildToolsVersion = "36.0.0";
        androidSdk =
          (pkgs.androidenv.composeAndroidPackages {
            platformVersions = [ "36" ];
            buildToolsVersions = [ androidBuildToolsVersion ];
            includeNDK = true;
            ndkVersions = [ "29.0.14206865" ];
            # Emulator and one system image for the host's ABI, for scripts/android.sh.
            includeEmulator = true;
            includeSystemImages = true;
            systemImageTypes = [ "google_apis" ];
            abiVersions = [ androidAbi ];
            includeSources = false;
          }).androidsdk;
        androidSdkRoot = "${androidSdk}/libexec/android-sdk";
        androidShell = {
          extraInputs = [
            androidSdk
            pkgs.cargo-ndk
            # QR codes for `scripts/android.sh share` (install on a phone).
            pkgs.qrencode
          ];
          extraShellHook = ''
            export ANDROID_HOME="${androidSdkRoot}"
            export ANDROID_SDK_ROOT="${androidSdkRoot}"
            export ANDROID_NDK_HOME="${androidSdkRoot}/ndk-bundle"
            export ANDROID_NDK_ROOT="${androidSdkRoot}/ndk-bundle"
            # cargo-ndk also reads NDK_HOME, which a global SDK may set to another NDK.
            export NDK_HOME="${androidSdkRoot}/ndk-bundle"
            export PATH="${androidSdkRoot}/platform-tools:${androidSdkRoot}/emulator:$PATH"
            # Gradle downloads its own aapt2 from Maven, a dynamically linked binary that
            # cannot run on NixOS; use the SDK's.
            export GRADLE_OPTS="''${GRADLE_OPTS:+$GRADLE_OPTS }-Dorg.gradle.project.android.aapt2FromMavenOverride=${androidSdkRoot}/build-tools/${androidBuildToolsVersion}/aapt2"
            # Emulator ABI for the app's FFI build (apps/android: bmux.android.abis).
            export BMUX_ANDROID_ABI="${androidAbi}"
            if [ -z "''${BMUX_SHELL_QUIET:-}" ]; then
              echo "Android SDK: $ANDROID_HOME (emulator ABI $BMUX_ANDROID_ABI)"
            fi
          '';
        };
        # One shell definition for every dev shell, so the Android shell stays a superset
        # of the default one (same toolchain, target directory and checks).
        mkBmuxShell =
          {
            extraInputs ? [ ],
            extraShellHook ? "",
          }:
          pkgs.mkShell {
            buildInputs =
              with pkgs;
              [
                rustToolchain
                llvmProfileTools
                cargo-deny
                cargoNextest
                rust-analyzer
                cargoMachete
                markdownlint-cli
                pkg-config
                openssl
                jdk21_headless
                fish
                codeql
                python3
                # The tmux differential oracle's ledger is blessed against
                # this exact tmux (tools/tmux-oracle/divergences.json).
                tmux
                gh
                hcloud
                liveOpenTofu
              ]
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (
                with pkgs;
                [
                  libxkbcommon
                  wayland
                  libGL
                  vulkan-loader
                  libx11
                  libxcursor
                  libxi
                  libxrandr
                  # Callgrind, for `lean` release builds' training (scripts/build-flavour.sh).
                  valgrind
                ]
              )
              ++ extraInputs;

            # Native dependencies remain development-shell inputs, never server crates.
            LD_LIBRARY_PATH = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux (
              pkgs.lib.makeLibraryPath (
                with pkgs;
                [
                  libxkbcommon
                  wayland
                  libGL
                  vulkan-loader
                  libx11
                  libxcursor
                  libxi
                  libxrandr
                ]
              )
            );

            shellHook = ''
              for override in RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER; do
                if [ -n "''${!override:-}" ]; then
                  echo "BMUX: $override conflicts with the Nix-owned compiler; unset it before entering." >&2
                  exit 1
                fi
              done
              export PATH="${rustToolchain}/bin:$PATH"
              # Cargo runs `cargo <tool>` from $CARGO_HOME/bin BEFORE PATH unless PATH names
              # that directory. Name it last, so this shell's cargo-deny, nextest and machete
              # win over older `cargo install`ed copies (an old cargo-deny cannot parse the
              # current advisory database).
              cargo_home_bin="''${CARGO_HOME:-$HOME/.cargo}/bin"
              case ":$PATH:" in
                *":$cargo_home_bin:"*) ;;
                *) export PATH="$PATH:$cargo_home_bin" ;;
              esac
              export RUSTC="${rustToolchain}/bin/rustc"
              export RUSTDOC="${rustToolchain}/bin/rustdoc"
              export BMUX_NIX_TOOLCHAIN="${rustToolchain}"
              checkout="$(git rev-parse --show-toplevel 2>/dev/null || pwd -P)"
              export CARGO_TARGET_DIR="$checkout/target/nix/${builtins.baseNameOf rustToolchain}"
              # Debug builds keep their debug info beside the build (split DWARF `.dwo` files
              # in the target directory) instead of inside each executable: a debug bmux
              # shrinks from gigabytes to a fraction of that, so linking, Cargo's uplift copy
              # and every read of the executable (identity digests, retained images) shrink
              # with it. Debuggers and backtraces read the `.dwo` files in place. Set here
              # rather than in Cargo.toml because Windows accepts only packed debug info, and
              # target rustflags would replace the simulation workspace's build rustflags.
              export CARGO_PROFILE_DEV_SPLIT_DEBUGINFO="''${CARGO_PROFILE_DEV_SPLIT_DEBUGINFO:-unpacked}"
              for tool in cargo rustc cargo-clippy clippy-driver; do
                if [ "$(command -v "$tool")" != "${rustToolchain}/bin/$tool" ]; then
                  echo "BMUX: $tool does not resolve to the locked Nix toolchain" >&2
                  exit 1
                fi
              done
              ${extraShellHook}
              # Scripts that re-enter the shell for each command (scripts/android.sh) set
              # BMUX_SHELL_QUIET to keep their output to what they report.
              if [ -z "''${BMUX_SHELL_QUIET:-}" ]; then
                echo "bmux development environment loaded"
                echo "Available tools:"
                echo "  - cargo ($(cargo --version))"
                echo "  - rustc ($(rustc --version))"
                echo "  - clippy ($(cargo clippy --version))"
                echo "  - cargo-deny ($(cargo deny --version))"
                echo "  - cargo-machete ($(cargo machete --version))"
                echo "  - markdownlint ($(markdownlint --version))"
                echo "  - java ($(java -version 2>&1 | head -1))"
                echo "  - codeql ($(codeql --version | head -1))"
                echo ""
                echo "Run 'markdownlint *.md **/*.md' to lint all markdown files"
                echo "Run 'markdownlint --fix *.md **/*.md' to auto-fix markdown issues"
                echo "Run 'cargo clippy --all-targets -- -D warnings' for strict linting"
              fi

              # Only exec fish if we're in an interactive shell (not running a command)
              if [ -z "$IN_NIX_SHELL_FISH" ] && [ -z "$BASH_EXECUTION_STRING" ]; then
                case "$-" in
                  *i*) export IN_NIX_SHELL_FISH=1; exec fish ;;
                esac
              fi
            '';
          };
        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };
        # The bmux CLI as a release build flavour (scripts/build-flavour.sh): `speed`
        # (profile-guided, trained on headless playbooks), `lean` (hot-code ordering; Linux) or
        # `plain`. A flavour that cannot be made falls back to plain with a warning in the
        # build log; `bmux --version` names what the build became. Features: the published
        # `release` set. Not buildable yet: bcode_model_catalog embeds files outside its own
        # crate (`../../../catalog/...` in the bcode checkout), which vendored sources lack.
        mkBmux =
          flavour:
          rustPlatform.buildRustPackage {
            pname = "bmux";
            version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
            src = ./.;
            # Vendored with cargo (a fixed-output hash): Cargo.lock has crates at one version
            # from both crates.io and git, which importCargoLock cannot vendor. Update the hash
            # when Cargo.lock changes (`nix build .#bmux-plain` prints the new one).
            cargoHash = "sha256-s7Hq2RuP8GqkkldZsUW91ScEVTWZi9JVkWOzC9G7YXM=";
            nativeBuildInputs = [
              llvmProfileTools
              pkgs.pkg-config
              pkgs.git
              pkgs.python3
            ]
            ++ pkgs.lib.optionals (flavour == "lean" && pkgs.stdenv.hostPlatform.isLinux) [
              pkgs.valgrind
            ];
            buildInputs = [ pkgs.openssl ];
            buildPhase = ''
              runHook preBuild
              export HOME="$TMPDIR"
              bash scripts/build-flavour.sh --flavour ${flavour} --install "$TMPDIR/bmux" bmux
              runHook postBuild
            '';
            installPhase = ''
              runHook preInstall
              install -Dm755 "$TMPDIR/bmux" "$out/bin/bmux"
              runHook postInstall
            '';
            doCheck = false;
            meta.mainProgram = "bmux";
          };
      in
      {
        packages.rust-toolchain = rustToolchain;
        packages.llvm-tools = llvmTools;
        packages.bmux = mkBmux "speed";
        packages.bmux-speed = mkBmux "speed";
        packages.bmux-lean = mkBmux "lean";
        packages.bmux-plain = mkBmux "plain";
        # Native non-Nix CI can consume this value instead of floating rustup stable.
        rustVersion = rustToolchain.version;
        devShells = {
          default = mkBmuxShell { };
          android = mkBmuxShell androidShell;
        }
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") { aarch64 = aarch64Shell; };
      }
    );
}
