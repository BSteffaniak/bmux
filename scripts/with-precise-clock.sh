#!/usr/bin/env bash
# Run a command, and what it starts, with a clock no two readings of which are equal (Linux).
#
#   scripts/with-precise-clock.sh cargo nextest run -p bmux_cli --lib -E 'test(runtime::attach)'
#
# On a machine with a coarse clock (`hpet`: see
# /sys/devices/system/clocksource/clocksource0/current_clocksource) two readings in a row are
# often equal, so code that works only then passes its tests there, and fails on most others.
set -euo pipefail

if [[ "$(uname -s)" != Linux ]]; then
  echo "error: $0 runs on Linux only" >&2
  exit 1
fi
if [[ $# -eq 0 ]]; then
  sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
fi

source_file="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/precise-clock.c"
library_dir="$(mktemp -d)"
trap 'rm -f "$library_dir/precise-clock.so"; rmdir "$library_dir"' EXIT
"${CC:-cc}" -O2 -Wall -Wextra -Werror -shared -fPIC "$source_file" -o "$library_dir/precise-clock.so"
LD_PRELOAD="$library_dir/precise-clock.so${LD_PRELOAD:+:$LD_PRELOAD}" "$@"
