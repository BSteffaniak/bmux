#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BASE_SCRIPT="$ROOT_DIR/scripts/perf-plugin-command-latency.sh"

BMUX_BIN="${BMUX_BIN:-}"
BMUX_PERF_TOOLS_BIN="${BMUX_PERF_TOOLS_BIN:-}"
ITERATIONS="${ITERATIONS:-30}"
WARMUP="${WARMUP:-5}"
COLD_MODE="0"
ARTIFACT_DIR="${ARTIFACT_DIR:-}"
SCALE_PLUGIN_COUNT="${SCALE_PLUGIN_COUNT:-0}"
SCALE_PROFILE="${SCALE_PROFILE:-}"
BASELINE_BIN="${BASELINE_BIN:-}"
THRESHOLD_PERCENT="${THRESHOLD_PERCENT:-}"
SLO_MODE="${SLO_MODE:-enforce}"

usage() {
	cat <<'USAGE'
Usage: ./scripts/perf-plugin-runtime-matrix.sh [options]

Runs plugin usability/runtime latency checks across key command paths.

Every scenario checks the build's absolute p95/p99 SLOs and runtime faults.
With --baseline-bin, each scenario instead measures both builds on this
machine in interleaved rounds (bmux-perf-tools ab-sample), checks the SLOs
and faults on the candidate's observations, and finally fails when a scenario
is slower than the baseline beyond --threshold-percent with 95% confidence
(bmux-perf-tools ab-compare).

Options:
  --bmux-bin PATH     Use an explicit bmux executable (the candidate)
  --baseline-bin PATH Compare against this bmux executable on the same machine
  --threshold-percent P  Relative regression threshold for --baseline-bin (default: 10)
  --slo-mode MODE     With --baseline-bin: enforce (default) or warn. The SLOs are
                      sized for CI runners; warn lets a busy workstation still
                      run the relative comparison
  --iterations N      Measured iterations per scenario (default: 30)
  --warmup N          Warmup iterations per scenario (default: 5)
  --cold              Run without warmup (sets warmup to 0)
  --artifact-dir DIR  Write per-scenario JSON artifact reports
  --scale-plugin-count N  Generate N synthetic plugin manifests for scale scenarios
  --scale-profile NAME    Synthetic profile: small, medium, or large
  -h, --help          Show this help message
USAGE
}

require_number() {
	local value="$1"
	local name="$2"
	if ! [[ "$value" =~ ^[0-9]+$ ]]; then
		echo "${name} must be a non-negative integer" >&2
		exit 2
	fi
}

parse_args() {
	while (($# > 0)); do
		case "$1" in
		--bmux-bin)
			BMUX_BIN="$2"
			shift 2
			;;
		--baseline-bin)
			BASELINE_BIN="$2"
			shift 2
			;;
		--threshold-percent)
			THRESHOLD_PERCENT="$2"
			shift 2
			;;
		--slo-mode)
			SLO_MODE="$2"
			shift 2
			;;
		--iterations)
			ITERATIONS="$2"
			shift 2
			;;
		--warmup)
			WARMUP="$2"
			shift 2
			;;
		--cold)
			COLD_MODE="1"
			shift
			;;
		--artifact-dir)
			ARTIFACT_DIR="$2"
			shift 2
			;;
		--scale-plugin-count)
			SCALE_PLUGIN_COUNT="$2"
			shift 2
			;;
		--scale-profile)
			SCALE_PROFILE="$2"
			shift 2
			;;
		-h | --help)
			usage
			exit 0
			;;
		*)
			echo "unknown argument: $1" >&2
			usage
			exit 2
			;;
		esac
	done
}

case_slug() {
	printf '%s' "$1" | tr '[:upper:]' '[:lower:]' | tr ' ' '-' | tr -cd 'a-z0-9-'
}

# Prepare one isolated sandbox (and its synthetic scale plugins, if any).
prepare_sandbox() {
	local sandbox="$1"
	mkdir -p "$sandbox/config" "$sandbox/data" "$sandbox/runtime" "$sandbox/state" "$sandbox/logs" "$sandbox/tmp"
	if [[ "$SCALE_PLUGIN_COUNT" -gt 0 ]]; then
		local prepare_args=(
			"$BMUX_PERF_TOOLS_BIN"
			prepare-scale-fixture
			--config-dir "$sandbox/config/bmux"
			--plugin-root "$sandbox/data/perf-scale-plugins"
			--count "$SCALE_PLUGIN_COUNT"
		)
		if [[ -n "$SCALE_PROFILE" ]]; then
			prepare_args+=(--profile "$SCALE_PROFILE")
		fi
		"${prepare_args[@]}" >/dev/null
	fi
}

# Whether the baseline build runs this scenario at all (a scenario the
# candidate introduced has nothing to compare against).
baseline_supports() {
	local allow_nonzero="$1"
	local sandbox="$2"
	shift 2
	[[ "$allow_nonzero" == "1" ]] && return 0
	XDG_CONFIG_HOME="$sandbox/config" XDG_DATA_HOME="$sandbox/data" \
		XDG_RUNTIME_DIR="$sandbox/runtime" BMUX_STATE_DIR="$sandbox/state" \
		BMUX_LOG_DIR="$sandbox/logs" TMPDIR="$sandbox/tmp" \
		"$BASELINE_BIN" "$@" >/dev/null 2>&1
}

run_ab_case() {
	local title="$1"
	local allow_nonzero="$2"
	local max_p95_ms="$3"
	local max_p99_ms="$4"
	local max_steady_p95_ms="$5"
	local max_steady_p99_ms="$6"
	shift 6
	local slug
	slug="$(case_slug "$title")"
	local sandbox_root
	sandbox_root="$(mktemp -d "${TMPDIR:-/tmp}/bmux-perf-ab.XXXXXX")"
	prepare_sandbox "$sandbox_root/baseline"
	prepare_sandbox "$sandbox_root/candidate"

	if ! baseline_supports "$allow_nonzero" "$sandbox_root/baseline" "$@"; then
		echo "baseline build does not run this scenario; checking the candidate's SLOs only"
		rm -rf "$sandbox_root"
		run_single_case "$title" "$allow_nonzero" "$max_p95_ms" "$max_p99_ms" "$max_steady_p95_ms" "$max_steady_p99_ms" "$@"
		return
	fi

	echo "A/B: ${ITERATIONS} interleaved rounds (+${WARMUP} warmup) of bmux $*"
	"$BMUX_PERF_TOOLS_BIN" ab-sample \
		--baseline-bin "$BASELINE_BIN" \
		--candidate-bin "$BMUX_BIN" \
		--baseline-sandbox "$sandbox_root/baseline" \
		--candidate-sandbox "$sandbox_root/candidate" \
		--baseline-out-json "$AB_DIR/${slug}.baseline.json" \
		--candidate-out-json "$AB_DIR/${slug}.candidate.json" \
		--iterations "$ITERATIONS" \
		--warmup "$WARMUP" \
		--allow-nonzero "$allow_nonzero" \
		-- "$@"
	rm -rf "$sandbox_root"

	local thresholds=(
		--max-p95-ms "$max_p95_ms"
		--max-p99-ms "$max_p99_ms"
		--max-steady-p95-ms "$max_steady_p95_ms"
		--max-steady-p99-ms "$max_steady_p99_ms"
	)
	local faults=(--max-runtime-retries 0 --max-runtime-respawns 0 --max-runtime-timeouts 0)
	local candidate_json="$AB_DIR/${slug}.candidate.json"
	if ! "$BMUX_PERF_TOOLS_BIN" report-latency --input "$candidate_json" "${thresholds[@]}"; then
		if [[ "$SLO_MODE" != "warn" ]]; then
			return 1
		fi
		echo "warning: absolute SLO missed (--slo-mode warn); continuing to the relative comparison" >&2
	fi
	"$BMUX_PERF_TOOLS_BIN" report-faults --input "$candidate_json" "${faults[@]}"
	if [[ -n "$ARTIFACT_DIR" ]]; then
		"$BMUX_PERF_TOOLS_BIN" report-json --input "$candidate_json" \
			--output "$ARTIFACT_DIR/${slug}.json" "${thresholds[@]}" "${faults[@]}"
	fi
}

run_single_case() {
	local title="$1"
	local allow_nonzero="$2"
	local max_p95_ms="$3"
	local max_p99_ms="$4"
	local max_steady_p95_ms="$5"
	local max_steady_p99_ms="$6"
	shift 6

	if [[ "$COLD_MODE" == "1" ]]; then
		max_p95_ms=$((max_p95_ms * 20))
		max_p99_ms=$((max_p99_ms * 20))
	fi

	local cmd=("$BASE_SCRIPT")
	if [[ "$allow_nonzero" == "1" ]]; then
		cmd+=(--allow-nonzero)
	fi
	cmd+=(
		--iterations "$ITERATIONS"
		--warmup "$WARMUP"
		--max-p95-ms "$max_p95_ms"
		--max-p99-ms "$max_p99_ms"
		--max-steady-p95-ms "$max_steady_p95_ms"
		--max-steady-p99-ms "$max_steady_p99_ms"
		--max-runtime-retries 0
		--max-runtime-respawns 0
		--max-runtime-timeouts 0
		--bmux-bin "$BMUX_BIN"
	)
	if [[ -n "$ARTIFACT_DIR" ]]; then
		cmd+=(--artifact-json "$ARTIFACT_DIR/$(case_slug "$title").json")
	fi
	if [[ "$SCALE_PLUGIN_COUNT" -gt 0 ]]; then
		cmd+=(--scale-plugin-count "$SCALE_PLUGIN_COUNT")
	fi
	if [[ -n "$SCALE_PROFILE" ]]; then
		cmd+=(--scale-profile "$SCALE_PROFILE")
	fi
	cmd+=(-- "$@")
	"${cmd[@]}"
}

# run_case TITLE ALLOW_NONZERO MAX_P95 MAX_P99 MAX_STEADY_P95 MAX_STEADY_P99 ARGS...
run_case() {
	echo
	echo "=== $1 ==="
	if [[ -n "$BASELINE_BIN" ]]; then
		run_ab_case "$@"
	else
		run_single_case "$@"
	fi
}

# Discover inside a sandbox like the one the scenario runs in: a command that
# only succeeds against the caller's own running server is no candidate.
find_happy_plugin_run_args() {
	local sandbox
	sandbox="$(mktemp -d "${TMPDIR:-/tmp}/bmux-perf-discover.XXXXXX")"
	prepare_sandbox "$sandbox"
	local status=0
	XDG_CONFIG_HOME="$sandbox/config" XDG_DATA_HOME="$sandbox/data" \
		XDG_RUNTIME_DIR="$sandbox/runtime" BMUX_STATE_DIR="$sandbox/state" \
		BMUX_LOG_DIR="$sandbox/logs" TMPDIR="$sandbox/tmp" \
		"$BMUX_PERF_TOOLS_BIN" discover-run-candidate --bmux-bin "$BMUX_BIN" || status=$?
	rm -rf "$sandbox"
	return "$status"
}

parse_args "$@"
require_number "$ITERATIONS" "--iterations"
require_number "$WARMUP" "--warmup"
require_number "$SCALE_PLUGIN_COUNT" "--scale-plugin-count"

if [[ -n "$SCALE_PROFILE" ]]; then
	case "$SCALE_PROFILE" in
	small | medium | large) ;;
	*)
		echo "--scale-profile must be one of: small, medium, large" >&2
		exit 2
		;;
	esac
fi

if [[ "$SCALE_PLUGIN_COUNT" -eq 0 && -n "$SCALE_PROFILE" ]]; then
	case "$SCALE_PROFILE" in
	small) SCALE_PLUGIN_COUNT=40 ;;
	medium) SCALE_PLUGIN_COUNT=120 ;;
	large) SCALE_PLUGIN_COUNT=300 ;;
	esac
fi

if [[ "$COLD_MODE" == "1" ]]; then
	WARMUP=0
fi

if [[ ! -x "$BASE_SCRIPT" ]]; then
	echo "missing executable script: $BASE_SCRIPT" >&2
	exit 2
fi

cd "$ROOT_DIR"

if [[ -z "$BMUX_PERF_TOOLS_BIN" ]]; then
	cargo build -q -p bmux_perf_tools
	BMUX_PERF_TOOLS_BIN="${CARGO_TARGET_DIR:-$ROOT_DIR/target}/debug/bmux-perf-tools"
fi

if [[ ! -x "$BMUX_PERF_TOOLS_BIN" ]]; then
	echo "bmux perf tools binary not executable: $BMUX_PERF_TOOLS_BIN" >&2
	exit 2
fi
export BMUX_PERF_TOOLS_BIN

if [[ -z "$BMUX_BIN" ]]; then
	cargo build -q -p bmux_cli
	BMUX_BIN="${CARGO_TARGET_DIR:-$ROOT_DIR/target}/debug/bmux"
fi

if [[ -n "$ARTIFACT_DIR" ]]; then
	mkdir -p "$ARTIFACT_DIR"
fi

if [[ ! -x "$BMUX_BIN" ]]; then
	echo "bmux binary not executable: $BMUX_BIN" >&2
	exit 2
fi

case "$SLO_MODE" in
enforce | warn) ;;
*)
	echo "--slo-mode must be enforce or warn" >&2
	exit 2
	;;
esac

if [[ -n "$BASELINE_BIN" ]]; then
	if [[ ! -x "$BASELINE_BIN" ]]; then
		echo "baseline bmux binary not executable: $BASELINE_BIN" >&2
		exit 2
	fi
	THRESHOLD_PERCENT="${THRESHOLD_PERCENT:-10}"
	if ! [[ "$THRESHOLD_PERCENT" =~ ^[0-9]+([.][0-9]+)?$ ]]; then
		echo "--threshold-percent must be a non-negative number" >&2
		exit 2
	fi
	if [[ "$ITERATIONS" -lt 5 ]]; then
		echo "--baseline-bin needs at least 5 iterations to compare" >&2
		exit 2
	fi
	if [[ -n "$ARTIFACT_DIR" ]]; then
		AB_DIR="$ARTIFACT_DIR/ab-samples"
		mkdir -p "$AB_DIR"
	else
		AB_DIR="$(mktemp -d "${TMPDIR:-/tmp}/bmux-perf-ab-samples.XXXXXX")"
		# Nothing keeps these samples without --artifact-dir.
		trap 'rm -rf "$AB_DIR"' EXIT
	fi
fi

if [[ "$SCALE_PLUGIN_COUNT" -gt 0 ]]; then
	echo "scale fixture enabled: count=$SCALE_PLUGIN_COUNT profile=${SCALE_PROFILE:-medium}"
fi

run_case "plugin list json" 0 250 350 250 350 plugin list --json
run_case "plugin doctor json" 0 350 500 350 500 plugin doctor --json
run_case "plugin rebuild list json" 0 550 750 550 750 plugin rebuild --list --json
run_case "plugin run missing plugin" 1 350 550 350 550 plugin run missing.plugin-id no-op

if [[ "$SCALE_PLUGIN_COUNT" -gt 0 ]]; then
	run_case "plugin doctor json scale" 0 900 1300 850 1200 plugin doctor --json
	run_case "plugin rebuild list json scale" 0 1200 1700 1100 1600 plugin rebuild --list --json
fi

if happy_args=$(find_happy_plugin_run_args); then
	mapfile -t parts <<<"$happy_args"
	run_case "plugin run discovered command" 0 450 650 450 650 plugin run "${parts[0]}" "${parts[1]}"
else
	echo
	echo "=== plugin run discovered command ==="
	echo "Skipping: no successful plugin run candidate discovered in this environment"
fi

if [[ -n "$BASELINE_BIN" ]]; then
	echo
	echo "=== A/B comparison against $BASELINE_BIN ==="
	compare_cmd=(
		"$BMUX_PERF_TOOLS_BIN" ab-compare
		--input-dir "$AB_DIR"
		--threshold-percent "$THRESHOLD_PERCENT"
	)
	if [[ -n "$ARTIFACT_DIR" ]]; then
		compare_cmd+=(
			--json-output "$ARTIFACT_DIR/ab-compare.json"
			--markdown-output "$ARTIFACT_DIR/ab-compare.md"
		)
	fi
	"${compare_cmd[@]}"
fi

echo
echo "plugin runtime matrix perf checks passed"
