#!/usr/bin/env bash
# Compare the IPC transport of two builds: packages/client/benches/ipc_transport.rs, built from
# each. Runs them alternately, since this only means something against a build measured beside it,
# and prints the lowest and median of every number. Linux, with strace for the system calls.
#
#   cargo bench -p bmux_client --bench ipc_transport --no-run    # in each checkout; prints the path
#   scripts/bench-ipc-transport.sh OLD_BINARY NEW_BINARY [ROUNDS]
set -euo pipefail

[ $# -ge 2 ] || { sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }
old="$(realpath "$1")" new="$(realpath "$2")" rounds="${3:-7}"
out="$(mktemp -d)"
trap 'rm -rf "$out"' EXIT

workloads=(
    "frames 100 200000"
    "frames 1000 200000"
    "frames 16000 50000"
    "frames 100000 10000"
    "frames 1000000 1000"
    "images ui ${IMAGE_SECONDS:-10}"
)
echo "load average before: $(cut -d' ' -f1-3 /proc/loadavg)"
for ((round = 0; round < rounds; round++)); do
    for index in "${!workloads[@]}"; do
        read -ra args <<<"${workloads[$index]}"
        # The build that goes first takes turns too.
        builds=(old new)
        ((round % 2 == 0)) || builds=(new old)
        for build in "${builds[@]}"; do
            nice -n 10 "${!build}" "${args[@]}" >>"$out/$index.$build"
        done
    done
done
echo "load average after: $(cut -d' ' -f1-3 /proc/loadavg)"

python3 - "$out" "${workloads[@]}" <<'PYTHON'
import re, statistics, sys
from collections import defaultdict

out, workloads = sys.argv[1], sys.argv[2:]
print("| Workload | Per frame | Old lowest | Old median | New lowest | New median |")
print("| --- | --- | ---: | ---: | ---: | ---: |")
for index, workload in enumerate(workloads):
    builds = []
    for build in ("old", "new"):
        values = defaultdict(list)
        for line in open(f"{out}/{index}.{build}"):
            side = line.split()[0]
            for name, value in re.findall(r"(\w+)=([\d.]+)", line):
                if side == "frames" or line.startswith("  "):
                    values[f"{side} {name}" if side != "frames" else name].append(float(value))
        builds.append(values)
    for name in builds[0]:
        if name in ("size", "count"):
            continue
        cells = [f"{pick(build[name]):,.2f}" for build in builds for pick in (min, statistics.median)]
        print(f"| {workload} | {name} | " + " | ".join(cells) + " |")
PYTHON

command -v strace >/dev/null || { echo "no strace: system calls not counted"; exit 0; }
echo
echo "The receiver's system calls per frame (strace, which slows it: frames then queue up more):"
for args in "100 5000" "16000 5000" "1000000 200"; do
    for build in old new; do
        # shellcheck disable=SC2086 # Two arguments.
        strace -c -o "$out/calls" "${!build}" frames $args >/dev/null
        awk -v build="$build" -v args="$args" -v count="${args#* }" '
            $NF == "recvfrom" || $NF == "clock_gettime" || $NF == "epoll_wait" { n[$NF] = $4 }
            END { printf "%s, frames %s: recvfrom %.3f, epoll_wait %.3f, clock_gettime %.3f\n",
                build, args, n["recvfrom"] / count, n["epoll_wait"] / count, n["clock_gettime"] / count }
        ' "$out/calls"
    done
done
echo "clock source: $(cat /sys/devices/system/clocksource/clocksource0/current_clocksource) (tsc reads the clock without a system call)"
