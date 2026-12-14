#!/usr/bin/env bash
# Fails if a shipped build enables a simulator backend.
#
# `switchy_random` and `switchy_uuid` serve seeded, predictable values under
# their "simulator" feature. That is right inside simulation/ (a separate
# workspace) and wrong anywhere else: secrets, pairing tokens and share links
# would be guessable. Cargo unifies features across a build, so one dependency
# asking for "simulator" would switch every user of the crate over. This checks
# the feature graph of every shipped package, for every target, without dev
# dependencies (resolver 2 keeps those out of non-test builds).
set -euo pipefail

cd "$(dirname "$0")/.."

# Packages whose builds reach users: the release binary, the Android core and
# the hosted relays.
packages=(bmux_cli bmux_mobile_ffi bmux-live-relay bmux_share_relay)
guarded='^(switchy_random|switchy_uuid) '

status=0
for package in "${packages[@]}"; do
  tree="$(cargo tree --locked -p "$package" --target all -e normal,build,features \
    --prefix none --format '{p} {f}')"
  found="$(printf '%s\n' "$tree" | grep -E "$guarded" | grep -E '(^| |,)simulator(,| |$)' | sort -u || true)"
  if [[ -n "$found" ]]; then
    echo "error: $package enables a simulator backend:" >&2
    printf '  %s\n' "$found" >&2
    echo "  find the dependency asking for it with:" >&2
    echo "    cargo tree -p $package --target all -e features -i switchy_random" >&2
    status=1
  else
    echo "ok: $package enables no simulator backend"
  fi
done
exit "$status"
