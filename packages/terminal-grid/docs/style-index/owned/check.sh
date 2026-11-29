#!/usr/bin/env bash
# check.sh LEG...: ids/digest identity and allocations per workload.
set -euo pipefail
for key in none tiny indexed churn repeat conflict theme wide truecolor clone-hit clone-insert rebuild; do
  for leg in "$@"; do echo "$key $(basename "$leg") $("$leg/style_palette_benchmark" "$key" ids) | $("$leg/style_palette_allocations" "$key")"; done
done
for key in logs editor gradient; do
  for leg in "$@"; do echo "replay-$key $(basename "$leg") $("$leg/style_palette_benchmark" "replay-$key" digest) | $("$leg/style_palette_allocations" "replay-$key")"; done
done
