#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MATRIX_SCRIPT="$ROOT_DIR/scripts/perf-plugin-runtime-matrix.sh"

MODE=""
REF=""
WORK_DIR=""
ARTIFACT_DIR=""
ITERATIONS="30"
WARMUP="3"
SCALE_ITERATIONS="16"
SCALE_WARMUP="2"
THRESHOLD_PERCENT="10"
SLO_MODE="enforce"
CARGO_JOBS="${CARGO_JOBS:-}"

usage() {
	cat <<'USAGE'
Usage: ./scripts/perf-plugin-ab-gate.sh (--pr-base REF | --push-before SHA | --base REF) [options]

Builds the baseline commit and this checkout, then measures both on this
machine with ./scripts/perf-plugin-runtime-matrix.sh --baseline-bin:
interleaved rounds per scenario, the candidate's absolute SLOs, and a paired
relative comparison that fails when a scenario is slower beyond the threshold.

Baseline selection:
  --pr-base REF       A pull request: the merge base of REF and HEAD
  --push-before SHA   A push: SHA, the branch's previous tip (HEAD^ when SHA is
                      empty or all zeros, as for a new branch)
  --base REF          An explicit baseline commit

Options:
  --work-dir DIR          Where binaries and the baseline worktree go (default: a temp dir)
  --artifact-dir DIR      Write samples, per-scenario reports and the comparison here
  --iterations N          Interleaved rounds per standard scenario (default: 30)
  --warmup N              Unmeasured rounds per standard scenario (default: 3)
  --scale-iterations N    Rounds per scale-profile scenario (default: 16)
  --scale-warmup N        Unmeasured rounds per scale-profile scenario (default: 2)
  --threshold-percent P   Fail beyond this relative slowdown (default: 10)
  --slo-mode MODE         enforce (default) or warn: the absolute SLOs are sized
                          for CI runners, not a busy workstation
  -j, --jobs N            Cargo build jobs
  -h, --help              Show this help message

When the baseline does not build, the gate warns and checks only this
checkout's absolute SLOs.
USAGE
}

while (($# > 0)); do
	case "$1" in
	--pr-base | --push-before | --base)
		MODE="${1#--}"
		REF="$2"
		shift 2
		;;
	--work-dir)
		WORK_DIR="$2"
		shift 2
		;;
	--artifact-dir)
		ARTIFACT_DIR="$2"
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
	--scale-iterations)
		SCALE_ITERATIONS="$2"
		shift 2
		;;
	--scale-warmup)
		SCALE_WARMUP="$2"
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
	-j | --jobs)
		CARGO_JOBS="$2"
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

if [[ -z "$MODE" ]]; then
	echo "one of --pr-base, --push-before or --base is required" >&2
	usage
	exit 2
fi

warn() {
	if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
		echo "::warning::$*"
	else
		echo "warning: $*" >&2
	fi
}

cd "$ROOT_DIR"

case "$MODE" in
pr-base)
	BASE_SHA="$(git merge-base "$REF" HEAD)"
	;;
push-before)
	if [[ -z "$REF" || "$REF" =~ ^0+$ ]]; then
		BASE_SHA="$(git rev-parse HEAD^)"
	elif ! git cat-file -e "${REF}^{commit}" 2>/dev/null; then
		warn "previous tip $REF is not in this clone (a force push?); comparing against HEAD^"
		BASE_SHA="$(git rev-parse HEAD^)"
	else
		BASE_SHA="$(git rev-parse "${REF}^{commit}")"
	fi
	;;
base)
	BASE_SHA="$(git rev-parse "${REF}^{commit}")"
	;;
esac
HEAD_SHA="$(git rev-parse HEAD)"
echo "baseline: $BASE_SHA ($MODE ${REF:-<empty>})"
echo "candidate: $HEAD_SHA$(git diff --quiet HEAD -- && echo '' || echo ' + working tree changes')"

if [[ -z "$WORK_DIR" ]]; then
	WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/bmux-perf-ab-gate.XXXXXX")"
fi
mkdir -p "$WORK_DIR/candidate" "$WORK_DIR/baseline"
BASE_SRC="$WORK_DIR/baseline-src"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target}"
export CARGO_TARGET_DIR="$TARGET_DIR"

# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
	if [[ -d "$BASE_SRC" ]]; then
		git -C "$ROOT_DIR" worktree remove --force "$BASE_SRC" >/dev/null 2>&1 || true
	fi
}
trap cleanup EXIT

cargo_build() {
	local args=(build -p bmux_cli)
	if [[ -n "$CARGO_JOBS" ]]; then
		args+=(-j "$CARGO_JOBS")
	fi
	cargo "${args[@]}" "$@"
}

echo "building candidate"
cargo_build -p bmux_perf_tools
# Run copies, so neither build finds plugin artifacts that only one target
# directory holds beside its executable.
cp "$TARGET_DIR/debug/bmux" "$WORK_DIR/candidate/bmux"
cp "$TARGET_DIR/debug/bmux-perf-tools" "$WORK_DIR/candidate/bmux-perf-tools"
export BMUX_PERF_TOOLS_BIN="$WORK_DIR/candidate/bmux-perf-tools"

BASELINE_BIN=""
if [[ "$BASE_SHA" == "$HEAD_SHA" ]] && git diff --quiet HEAD --; then
	warn "baseline is the candidate commit; checking absolute SLOs only"
else
	echo "building baseline $BASE_SHA"
	git worktree add --detach "$BASE_SRC" "$BASE_SHA" >/dev/null
	# The same target directory: the builds share every registry crate.
	if (cd "$BASE_SRC" && cargo_build); then
		cp "$TARGET_DIR/debug/bmux" "$WORK_DIR/baseline/bmux"
		BASELINE_BIN="$WORK_DIR/baseline/bmux"
	else
		warn "baseline $BASE_SHA does not build; checking absolute SLOs only"
	fi
fi

matrix() {
	local name="$1"
	shift
	local args=(--bmux-bin "$WORK_DIR/candidate/bmux")
	if [[ -n "$BASELINE_BIN" ]]; then
		args+=(--baseline-bin "$BASELINE_BIN" --threshold-percent "$THRESHOLD_PERCENT" --slo-mode "$SLO_MODE")
	fi
	if [[ -n "$ARTIFACT_DIR" ]]; then
		mkdir -p "$ARTIFACT_DIR/$name"
		args+=(--artifact-dir "$ARTIFACT_DIR/$name")
	fi
	"$MATRIX_SCRIPT" "${args[@]}" "$@"
}

status=0
matrix runtime-matrix --iterations "$ITERATIONS" --warmup "$WARMUP" || status=$?
matrix runtime-matrix-scale --iterations "$SCALE_ITERATIONS" --warmup "$SCALE_WARMUP" \
	--scale-profile medium || status=$?

if [[ -n "$ARTIFACT_DIR" ]]; then
	{
		echo "baseline=$BASE_SHA"
		echo "candidate=$HEAD_SHA"
		echo "mode=$MODE"
		echo "threshold_percent=$THRESHOLD_PERCENT"
		echo "compared=$([[ -n "$BASELINE_BIN" ]] && echo yes || echo no)"
	} >"$ARTIFACT_DIR/ab-gate.env"
	if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
		{
			echo "## Plugin runtime perf A/B"
			echo
			echo "Baseline \`$BASE_SHA\`, candidate \`$HEAD_SHA\`, threshold ${THRESHOLD_PERCENT}%."
			for name in runtime-matrix runtime-matrix-scale; do
				if [[ -f "$ARTIFACT_DIR/$name/ab-compare.md" ]]; then
					echo
					echo "### $name"
					echo
					cat "$ARTIFACT_DIR/$name/ab-compare.md"
				fi
			done
		} >>"$GITHUB_STEP_SUMMARY"
	fi
fi

exit "$status"
