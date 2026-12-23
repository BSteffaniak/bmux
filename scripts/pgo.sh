#!/usr/bin/env bash
# Superseded by scripts/build-flavour.sh (`--flavour speed`, the default), which also checks
# the profile was applied and falls back to a plain build otherwise:
#
#   scripts/pgo.sh <name> '<training command, $BIN is the instrumented binary>' -- <cargo args>
#
# runs `scripts/build-flavour.sh custom '<training command>' -- <cargo args>`.
set -euo pipefail
shift
train=$1
shift
[ "$1" = "--" ] && shift
exec "$(dirname "${BASH_SOURCE[0]}")/build-flavour.sh" custom "$train" -- "$@"
