#!/usr/bin/env bash
# Measures the interactive input budgets of docs/federation/adr-0008 for a cluster pane, on
# its LAN and regional WAN profiles: one JSON line a profile, and failure when one is missed.
#
# Three nodes in one process run the production ingress, leader, worker, leases and consensus;
# the links between them are simulated (round trip and loss). The real transport's own cost, the
# attach client and the terminal are not measured.
#
# Usage: scripts/perf-cluster-input.sh        (about a minute after the release build)
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# The consensus store refuses directories others can write to.
umask 022
cargo test --release -p bmux_cluster_plugin --lib -- \
	--ignored --exact worker_leases::cluster_tests::bench_cluster_input --nocapture
