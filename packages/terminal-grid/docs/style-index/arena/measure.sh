# Fresh process per observation. Fail on a missing hardware counter.
set -euo pipefail
d=$1
for key in tiny indexed churn repeat conflict; do
  for n in {1..32}; do
    alloc=$("$d/style_palette_allocations" "$key")
    tail=$("$d/style_palette_benchmark" "$key" tail)
    printf '%s %s %s %s\n' "$key" "$n" "$alloc" "$tail"
  done
  for n in {1..3}; do
    /usr/bin/time -l "$d/style_palette_benchmark" "$key" work 2>&1 | grep 'instructions retired' | sed "s/^ */$key work /"
  done
done
