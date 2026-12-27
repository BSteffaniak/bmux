#!/usr/bin/env bash
# Qualifies a cluster of real bmux servers on this machine (Linux): gates 4 and 7 of
# docs/federation/adr-0015-bmux-owned-consensus.md. Needs a C compiler, and no privileges: a
# preloaded library injects the faults of links and disks.
#
# Usage:
#   scripts/cluster-qualification.sh short [SEED]
#       One fault of each kind, on five voters, while clients write: a few minutes. CI runs this
#       with the other tests.
#   scripts/cluster-qualification.sh long [SECONDS] [SEED]
#       All faults for as long as asked (an hour), in orders that the seed decides: every one
#       before any again, which takes some 12 minutes.
#   scripts/cluster-qualification.sh budgets [REPORT]
#       Builds a release and measures the budgets of ADR-0008 with it; writes a Markdown table.
#       Fails if a budget is missed. BMUX_BUDGET_FAILURES (20) and BMUX_BUDGET_SAMPLES (300) say
#       how often to repeat; ADR-0008 asks for 100 failures before a release.
#
# BMUX_FIVE_VOTERS_FAULTS=KillTwo,SlowDisks limits `short` and `long` to some faults.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# The consensus store refuses directories others can write to.
umask 022

run() {
	local test=$1
	shift
	cargo test -p bmux_cli "$@" --test cluster_peer_auth_transport_integration -- \
		--exact "cluster_five_voters::$test" --include-ignored --nocapture
}

case "${1:-}" in
short)
	BMUX_FIVE_VOTERS_SEED=${2:-1} run five_voters_keep_every_acknowledged_write
	;;
long)
	BMUX_FIVE_VOTERS_SECONDS=${2:-3600} BMUX_FIVE_VOTERS_SEED=${3:-1} run five_voters_for_a_long_time
	;;
budgets)
	BMUX_BUDGET_REPORT=$(realpath -m "${2:-target/cluster-budgets.md}") \
		run budgets::budgets_of_adr_0008 --release
	;;
*)
	sed -n '2,/^set /{/^set /d;s/^# \{0,1\}//;p}' "$0"
	exit 2
	;;
esac
