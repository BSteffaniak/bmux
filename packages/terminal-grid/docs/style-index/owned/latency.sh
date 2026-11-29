#!/usr/bin/env bash
# latency.sh N LEG... : per workload, N rounds; each round runs every leg's "tail" mode once, in
# rotating order. Prints: workload leg round p50 p99 max (ns per batch).
set -euo pipefail
n=$1; shift
legs=("$@")
W=${WORKLOADS:-"tiny indexed churn repeat conflict theme wide truecolor clone-hit clone-insert rebuild replay-logs replay-editor replay-gradient"}
for key in $W; do
  for i in $(seq 1 "$n"); do
    k=${#legs[@]}
    for j in $(seq 0 $((k - 1))); do
      leg=${legs[$(((i + j) % k))]}
      out=$("$leg/style_palette_benchmark" "$key" tail)
      p50=${out#p50=}; p50=${p50%% *}
      p99=${out#*p99=}; p99=${p99%% *}
      max=${out#*max=}; max=${max%% *}
      echo "$key $(basename "$leg") $i $p50 $p99 $max"
    done
  done
done
