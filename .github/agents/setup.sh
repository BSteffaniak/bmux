#!/usr/bin/env bash
# Prepares a runner for the checks of the agents' jobs, as ci.yml and the packages' clippier.toml do.
# Usage: setup.sh RUST_VERSION
set -euo pipefail

# The whole workspace does not fit beside what the runner comes with.
sudo rm -rf /usr/local/lib/android /usr/share/dotnet /usr/share/swift /opt/ghc /usr/local/.ghcup

# The version that flake.lock selects.
rustup toolchain install "$1" --profile minimal --component clippy,rustfmt
rustup default "$1"

sudo apt-get update -q
sudo apt-get install -y -q --no-install-recommends \
  fish \
  libegl1-mesa-dev \
  libgl1-mesa-dev \
  libglu1-mesa-dev \
  libpango1.0-dev \
  libvulkan-dev \
  libwayland-dev \
  libx11-dev \
  libxcursor-dev \
  libxext-dev \
  libxfixes-dev \
  libxft-dev \
  libxi-dev \
  libxinerama-dev \
  libxkbcommon-dev \
  libxkbcommon-x11-0 \
  libxrandr-dev \
  libxrender-dev \
  mesa-vulkan-drivers
