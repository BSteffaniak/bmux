#!/usr/bin/env bash
# instr.sh N LEG... : for each workload, alternate legs N times; print retired instructions of "work".
set -euo pipefail
n=$1; shift
W=${WORKLOADS:-"none tiny indexed churn repeat conflict theme wide truecolor clone-hit clone-insert rebuild replay-logs replay-editor replay-gradient"}
for key in $W; do
  for i in $(seq 1 "$n"); do
    for leg in "$@"; do
      v=$(/usr/bin/time -l "$leg/style_palette_benchmark" "$key" work 2>&1 | awk '/instructions retired/{print $1}')
      echo "$key $(basename "$leg") $i $v"
    done
  done
done
