#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK_DIR="$(mktemp -d)"
RESULTS_FILE="$WORK_DIR/results.tsv"
HOME_DIR="$WORK_DIR/home"
CONFIG_FILE=""
TRACE_LIMIT="${BMUX_COMPAT_TRACE_LIMIT:-500}"
BMUX_BIN="${CARGO_TARGET_DIR:-$ROOT_DIR/target}/debug/bmux"
SCENARIO_FILTER="all"
CASE_TIMEOUT_SECS="${BMUX_COMPAT_CASE_TIMEOUT_SECS:-12}"
EXPLICIT_BINARY=0
KEEP_TMP="${BMUX_KEEP_COMPAT_TMP:-0}"

usage() {
  cat <<'EOF'
Usage: ./scripts/compat-matrix.sh [--scenario fish|vim|fzf|less|all]

Options:
  --binary <path>    Explicit coordinator-built binary (absolute regular file; skips build)
  --scenario <name>   Run a single scenario (fish, vim, fzf, less) or all (default)
  --timeout-secs <n>  Hard per-case PTY deadline in seconds (default: $BMUX_COMPAT_CASE_TIMEOUT_SECS or 12)
  -h, --help          Show this help message

Examples:
  ./scripts/compat-matrix.sh --help
  ./scripts/compat-matrix.sh --scenario fish
  ./scripts/compat-matrix.sh --scenario all --timeout-secs 20
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary)
      if [[ $# -lt 2 || "$2" != /* || ! -f "$2" || -L "$2" || ! -x "$2" ]]; then
        echo "error: --binary requires an absolute executable regular file, not a symlink" >&2
        exit 1
      fi
      BMUX_BIN="$2"
      EXPLICIT_BINARY=1
      shift 2
      ;;
    --scenario)
      if [[ $# -lt 2 ]]; then
        echo "error: --scenario requires a value" >&2
        usage
        exit 1
      fi
      SCENARIO_FILTER="$2"
      shift 2
      ;;
    --timeout-secs)
      if [[ $# -lt 2 ]]; then
        echo "error: --timeout-secs requires a value" >&2
        usage
        exit 1
      fi
      CASE_TIMEOUT_SECS="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument '$1'" >&2
      usage
      exit 1
      ;;
  esac
done

case "$SCENARIO_FILTER" in
  all|fish|vim|fzf|less)
    ;;
  *)
    echo "error: invalid scenario '$SCENARIO_FILTER' (expected fish|vim|fzf|less|all)" >&2
    exit 1
    ;;
esac

if [[ ! "$CASE_TIMEOUT_SECS" =~ ^[0-9]+$ ]] || [[ "$CASE_TIMEOUT_SECS" -lt 1 ]]; then
  echo "error: invalid --timeout-secs '$CASE_TIMEOUT_SECS' (expected positive integer)" >&2
  exit 1
fi

if ! command -v jq >/dev/null 2>&1; then
  echo "error: jq is required for compatibility assertions" >&2
  exit 1
fi

# Build the single bmux binary. An explicit --bmux-bin remains caller-owned;
# never rebuild or substitute it.
if [[ "$EXPLICIT_BINARY" == "0" ]] && ! cargo build -q --locked -p bmux_cli --bin bmux; then
  echo "error: failed to build bmux_cli before matrix run" >&2
  exit 1
fi

cleanup() {
  # Only the endpoint under this fixture's isolated root is eligible for stop.
  if [[ -n "$CONFIG_FILE" ]]; then
    "$BMUX_BIN" --runtime default --target local --config "$CONFIG_FILE" server stop >/dev/null 2>&1 || true
  fi
  if [[ "$KEEP_TMP" == "1" ]]; then
    echo "keeping compatibility temp dir: $WORK_DIR"
    return
  fi
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

# Never inherit a user's config, target, slot, attachment or runtime selectors.
# Read only names, never print inherited values (which may be credentials).
# Nix bashInteractive/minimal builds need not include the compgen builtin.
while IFS= read -r key; do
  unset "$key"
done < <(python3 -c 'import os; print("\n".join(k for k in os.environ if k.startswith("BMUX_")))')
mkdir -p "$HOME_DIR"
export HOME="$HOME_DIR"
export XDG_CONFIG_HOME="$HOME_DIR/.config"
export XDG_DATA_HOME="$HOME_DIR/.local/share"
export XDG_RUNTIME_DIR="$WORK_DIR/runtime"
export XDG_STATE_HOME="$WORK_DIR/state"
export XDG_CACHE_HOME="$WORK_DIR/cache"
export TMPDIR="$WORK_DIR/tmp"
export BMUX_NO_BASE_CONFIG=1
export BMUX_RUNTIME_NAME=default
export BMUX_TARGET=local
export BMUX_CONFIG_DIR="$WORK_DIR/config"
export BMUX_RUNTIME_DIR="$XDG_RUNTIME_DIR"
export BMUX_DATA_DIR="$XDG_DATA_HOME/bmux"
export BMUX_STATE_DIR="$XDG_STATE_HOME"
export BMUX_LOG_DIR="$WORK_DIR/logs"
export BMUX_RECORDINGS_DIR="$WORK_DIR/recordings"
mkdir -p -m 700 "$XDG_CONFIG_HOME/bmux" "$XDG_DATA_HOME/bmux" "$XDG_RUNTIME_DIR" \
  "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$TMPDIR" "$BMUX_CONFIG_DIR" \
  "$BMUX_LOG_DIR" "$BMUX_RECORDINGS_DIR"

if [[ "$(uname -s)" == "Darwin" ]]; then
  CONFIG_FILE="$HOME_DIR/Library/Application Support/bmux/bmux.toml"
else
  CONFIG_FILE="$XDG_CONFIG_HOME/bmux/bmux.toml"
fi
mkdir -p "$(dirname "$CONFIG_FILE")"

write_config() {
  local pane_term="$1"
  local default_shell="$2"
  cat >"$CONFIG_FILE" <<EOF
# The harness detaches with Ctrl+A, D, which is a normal-mode binding.
[keybindings]
initial_mode = "normal"

# No start screen: straight into a shell.
[start]
on_launch = "continue"

[general]
scrollback_limit = 10000
server_timeout = 5000
default_shell = "$default_shell"

[behavior]
pane_term = "$pane_term"
restore_last_layout = false
EOF
}

expected_primary_da_for_profile() {
  local profile="$1"
  case "$profile" in
    bmux|xterm|conservative)
      printf '\033[?1;2c'
      ;;
    screen)
      printf '\033[?64;1;2;6;9;15;18;21;22c'
      ;;
    *)
      return 1
      ;;
  esac
}

expected_secondary_da_for_profile() {
  local profile="$1"
  case "$profile" in
    bmux)
      printf '\033[>84;0;0c'
      ;;
    xterm)
      printf '\033[>0;115;0c'
      ;;
    screen)
      printf '\033[>83;40003;0c'
      ;;
    conservative)
      printf '\033[>0;1000;0c'
      ;;
    *)
      return 1
      ;;
  esac
}

profile_for_effective_term() {
  local term="$1"
  case "$term" in
    bmux-256color)
      printf 'bmux'
      ;;
    xterm-256color)
      printf 'xterm'
      ;;
    screen-256color|tmux-256color)
      printf 'screen'
      ;;
    *)
      printf 'conservative'
      ;;
  esac
}

# Search with grep, which every runner has (ripgrep is not on CI's PATH: a
# missing searcher made every check here a silent "no match"). A grep error
# (exit 2, e.g. an unreadable file) aborts the run instead of reading as no match.
file_matches() {
  local pattern="$1"
  local file="$2"
  local rc=0
  grep -aqE -- "$pattern" "$file" || rc=$?
  if [[ "$rc" -gt 1 ]]; then
    echo "error: could not search $file (grep exit $rc)" >&2
    exit 1
  fi
  return "$rc"
}

doctor_trace_json() {
  "$BMUX_BIN" --runtime default --target local --config "$CONFIG_FILE" terminal doctor --json --trace --trace-limit "$TRACE_LIMIT"
}

event_index() {
  local trace_json_file="$1"
  local name="$2"
  local direction="$3"
  jq -r --arg name "$name" --arg direction "$direction" '(.trace.events | to_entries | map(select(.value.name == $name and .value.direction == $direction)) | .[0].key) // -1' "$trace_json_file"
}

assert_query_reply_pair() {
  local trace_json_file="$1"
  local name="$2"
  local query_index
  local reply_index
  query_index="$(event_index "$trace_json_file" "$name" "query")"
  reply_index="$(event_index "$trace_json_file" "$name" "reply")"
  if [[ "$query_index" -lt 0 || "$reply_index" -lt 0 || "$query_index" -ge "$reply_index" ]]; then
    return 1
  fi
  return 0
}

make_shell_wrapper() {
  local scenario="$1"
  local shell_bin="$2"
  local wrapper="$WORK_DIR/${scenario}.sh"
  local flow_ok_file="$WORK_DIR/${scenario}.flow.ok"
  local vim_output_file="$WORK_DIR/${scenario}.vim.out"
  local fzf_output_file="$WORK_DIR/${scenario}.fzf.out"
  local less_input_file="$WORK_DIR/${scenario}.less.input"

  case "$scenario" in
    fish)
      cat >"$wrapper" <<EOF
#!/usr/bin/env bash
printf "__SCENARIO_fish__\\n"
# Emit an explicit DA probe so transcript assertions are deterministic
printf '\\033[c'
"$shell_bin" -ic 'echo __FISH_CMD_OK__' 2>/dev/null || true
printf "ok" >"$flow_ok_file"
exec "$shell_bin"
EOF
      ;;
    vim)
      cat >"$wrapper" <<EOF
#!/usr/bin/env bash
printf "__SCENARIO_vim__\\n"
printf '\\033[?25\\044p\\033P\\044qm\\033\\\\'
"$shell_bin" -Nu NONE -n -Es "$vim_output_file" -c "call setline(1, ['hello from bmux'])" -c "write!" -c "qall!" >/dev/null 2>&1 || true
if [[ -f "$vim_output_file" ]] && grep -qF "hello from bmux" "$vim_output_file"; then
  printf "__VIM_WRITE_OK__\\n"
  printf "ok" >"$flow_ok_file"
fi
EOF
      ;;
    fzf)
      cat >"$wrapper" <<EOF
#!/usr/bin/env bash
printf "__SCENARIO_fzf__\\n"
printf '\\033]10;?\\033\\\\\\033P+q5443;636f\\033\\\\'
printf "alpha\\nbeta\\ngamma\\n" | "$shell_bin" --filter a >/dev/null 2>"$WORK_DIR/fzf.stderr"
printf 'filter_a=%s\\n' "\$?" >"$WORK_DIR/fzf.status"
printf "alpha\\nbeta\\ngamma\\n" | "$shell_bin" --filter alpha >"$fzf_output_file" 2>>"$WORK_DIR/fzf.stderr"
printf 'filter_alpha=%s\\n' "\$?" >>"$WORK_DIR/fzf.status"
if [[ -f "$fzf_output_file" ]] && grep -qx "alpha" "$fzf_output_file"; then
  printf "__FZF_SELECT_OK__\\n"
  printf "ok" >"$flow_ok_file"
fi
EOF
      ;;
    less)
      cat >"$wrapper" <<EOF
#!/usr/bin/env bash
printf "__SCENARIO_less__\\n"
printf '\\033[c\\033[?25\\044p'
printf "alpha\\nbeta\\ngamma\\n" >"$less_input_file"
if LESS= LESSOPEN= LC_ALL=C "$shell_bin" -FX "$less_input_file" >/dev/null 2>&1; then
  printf "ok" >"$flow_ok_file"
fi
EOF
      ;;
    *)
      echo "unknown scenario '$scenario'" >&2
      return 1
      ;;
  esac

  chmod +x "$wrapper"
  printf "%s" "$wrapper"
}

run_case() {
  local scenario="$1"
  local shell_bin="$2"
  local profile_name="$3"
  local pane_term="$4"
  local wrapper
  local log_file="$WORK_DIR/${scenario}-${profile_name}.log"
  local trace_json_file="$WORK_DIR/${scenario}-${profile_name}.trace.json"
  local flow_ok_file="$WORK_DIR/${scenario}.flow.ok"
  local vim_output_file="$WORK_DIR/${scenario}.vim.out"
  local fzf_output_file="$WORK_DIR/${scenario}.fzf.out"
  local less_input_file="$WORK_DIR/${scenario}.less.input"

  wrapper="$(make_shell_wrapper "$scenario" "$shell_bin")"
  write_config "$pane_term" "$wrapper"

  rm -f "$flow_ok_file" "$vim_output_file" "$fzf_output_file" "$less_input_file" \
    "$WORK_DIR/fzf.stderr" "$WORK_DIR/fzf.status"

  "$BMUX_BIN" --runtime default --target local --config "$CONFIG_FILE" server stop >/dev/null 2>&1 || true
  rm -rf "$XDG_RUNTIME_DIR" "$XDG_DATA_HOME/bmux"
  mkdir -p -m 700 "$XDG_RUNTIME_DIR" "$XDG_DATA_HOME/bmux"

  local status="PASS"
  local notes="ok"

  echo "compat: $scenario / $profile_name (deadline ${CASE_TIMEOUT_SECS}s)"
  if ! python3 "$ROOT_DIR/scripts/compat-pty.py" \
    --marker "$flow_ok_file" --transcript "$log_file" --timeout "$CASE_TIMEOUT_SECS" \
    -- "$BMUX_BIN" --runtime default --target local --config "$CONFIG_FILE" \
    >"$WORK_DIR/${scenario}-${profile_name}.attach.log" 2>&1; then
    status="FAIL"
    notes="bmux command failed or PTY deadline exceeded"
    cat "$WORK_DIR/${scenario}-${profile_name}.attach.log" >&2
  fi

  if [[ "$status" == "PASS" ]]; then
    if ! doctor_trace_json >"$trace_json_file"; then
      status="FAIL"
      notes="terminal doctor trace failed"
    elif ! jq -e 'type == "object"' "$trace_json_file" >/dev/null; then
      status="FAIL"
      notes="terminal doctor emitted invalid JSON"
      echo "terminal doctor stdout (bounded diagnostic):" >&2
      head -c 4096 "$trace_json_file" >&2
    fi
  fi

  if [[ "$status" == "PASS" && "$scenario" == "fish" ]]; then
    if file_matches "Primary Device Attribute query" "$log_file"; then
      status="FAIL"
      notes="fish DA warning detected"
    fi
  fi

  if [[ "$status" == "PASS" ]]; then
    if file_matches "failed to spawn shell in pane|failed reading pane PTY output|PTY output thread panicked" "$log_file"; then
      status="FAIL"
      notes="pane runtime error in log"
    fi
  fi

  if [[ "$status" == "PASS" ]]; then
    case "$scenario" in
      fish)
        if [[ ! -f "$flow_ok_file" ]]; then
          status="FAIL"
          notes="fish_command_flow_missing"
        fi
        ;;
      vim)
        if [[ ! -f "$flow_ok_file" ]] || [[ ! -f "$vim_output_file" ]]; then
          status="FAIL"
          notes="vim_edit_flow_missing"
        fi
        ;;
      fzf)
        if [[ ! -f "$flow_ok_file" ]] || [[ ! -f "$fzf_output_file" ]]; then
          status="FAIL"
          notes="fzf_filter_select_flow_missing"
        fi
        ;;
      less)
        if [[ ! -f "$flow_ok_file" ]] || [[ ! -f "$less_input_file" ]]; then
          status="FAIL"
          notes="less_pager_flow_missing"
        fi
        ;;
    esac
  fi

  if [[ "$status" == "PASS" ]]; then
    local protocol_profile
    local effective_term
    local expected_profile
    local primary_da
    local secondary_da
    local expected_primary
    local expected_secondary

    protocol_profile="$(jq -r '.protocol_profile // empty' "$trace_json_file")"
    effective_term="$(jq -r '.effective_pane_term // empty' "$trace_json_file")"
    primary_da="$(jq -r '.primary_da_reply // empty' "$trace_json_file")"
    secondary_da="$(jq -r '.secondary_da_reply // empty' "$trace_json_file")"

    expected_profile="$(profile_for_effective_term "$effective_term")"
    if [[ "$protocol_profile" != "$expected_profile" ]]; then
      status="FAIL"
      notes="bad_protocol_profile"
    fi

    if [[ "$status" == "PASS" ]]; then
      expected_primary="$(expected_primary_da_for_profile "$protocol_profile")"
      expected_secondary="$(expected_secondary_da_for_profile "$protocol_profile")"

      if [[ "$primary_da" != "$expected_primary" ]]; then
        status="FAIL"
        notes="bad_primary_da_reply"
      elif [[ "$secondary_da" != "$expected_secondary" ]]; then
        status="FAIL"
        notes="bad_secondary_da_reply"
      fi
    fi
  fi

  # NOTE: server-backed attach path currently validates protocol behavior
  # through scenario flow success, TERM/profile outputs, and warning checks.

  if [[ "$status" == "FAIL" ]]; then
    echo "case failed: $scenario/$profile_name ($notes); diagnostics: $log_file, $WORK_DIR/${scenario}-${profile_name}.attach.log" >&2
    if [[ "$scenario" == "fzf" ]]; then
      for suffix in status stderr; do
        if [[ -f "$WORK_DIR/fzf.$suffix" ]]; then
          echo "fzf $suffix:" >&2
          head -c 4096 "$WORK_DIR/fzf.$suffix" >&2
        fi
      done
    fi
  fi
  printf "%s\t%s\t%s\t%s\n" "$scenario" "$profile_name" "$status" "$notes" >>"$RESULTS_FILE"
}

run_matrix_for_scenario() {
  local scenario="$1"
  local shell_bin="$2"

  run_case "$scenario" "$shell_bin" "bmux" "bmux-256color"
  run_case "$scenario" "$shell_bin" "xterm" "xterm-256color"
  run_case "$scenario" "$shell_bin" "screen" "screen-256color"
  run_case "$scenario" "$shell_bin" "conservative" "weird-term"
}

# The first server a new build starts hashes its executable and keeps a copy of it, which takes
# longer than a case's deadline for a large debug build. Later servers reuse both, so one start
# before the matrix leaves the deadlines to what the cases check.
first_start() {
  local wrapper="$WORK_DIR/first-start.sh"
  local marker="$WORK_DIR/first-start.ok"
  printf '#!/usr/bin/env bash\nprintf ok >"%s"\n' "$marker" >"$wrapper"
  chmod +x "$wrapper"
  write_config "xterm-256color" "$wrapper"
  if ! python3 "$ROOT_DIR/scripts/compat-pty.py" \
    --marker "$marker" --transcript "$WORK_DIR/first-start.log" --timeout 180 \
    -- "$BMUX_BIN" --runtime default --target local --config "$CONFIG_FILE" \
    >"$WORK_DIR/first-start.attach.log" 2>&1; then
    echo "error: bmux did not start and run a pane's shell within 180 seconds" >&2
    cat "$WORK_DIR/first-start.attach.log" >&2
    exit 1
  fi
}
first_start

echo -e "scenario\tprofile\tstatus\tnotes" >"$RESULTS_FILE"

if [[ "$SCENARIO_FILTER" == "all" || "$SCENARIO_FILTER" == "fish" ]]; then
  if command -v fish >/dev/null 2>&1; then
    run_matrix_for_scenario "fish" "$(command -v fish)"
  else
    echo -e "fish\tall\tSKIP\tfish not installed" >>"$RESULTS_FILE"
  fi
fi

if [[ "$SCENARIO_FILTER" == "all" || "$SCENARIO_FILTER" == "vim" ]]; then
  if command -v vim >/dev/null 2>&1; then
    run_matrix_for_scenario "vim" "$(command -v vim)"
  else
    echo -e "vim\tall\tSKIP\tvim not installed" >>"$RESULTS_FILE"
  fi
fi

if [[ "$SCENARIO_FILTER" == "all" || "$SCENARIO_FILTER" == "fzf" ]]; then
  if command -v fzf >/dev/null 2>&1; then
    run_matrix_for_scenario "fzf" "$(command -v fzf)"
  else
    echo -e "fzf\tall\tSKIP\tfzf not installed" >>"$RESULTS_FILE"
  fi
fi

if [[ "$SCENARIO_FILTER" == "all" || "$SCENARIO_FILTER" == "less" ]]; then
  if command -v less >/dev/null 2>&1; then
    run_matrix_for_scenario "less" "$(command -v less)"
  else
    echo -e "less\tall\tSKIP\tless not installed" >>"$RESULTS_FILE"
  fi
fi

printf "Compatibility Matrix\n"
printf "%-8s %-13s %-8s %s\n" "SCENARIO" "PROFILE" "STATUS" "NOTES"
printf "%-8s %-13s %-8s %s\n" "--------" "-------------" "------" "-----"
tail -n +2 "$RESULTS_FILE" | while IFS=$'\t' read -r scenario profile status notes; do
  printf "%-8s %-13s %-8s %s\n" "$scenario" "$profile" "$status" "$notes"
done

if file_matches $'\tFAIL\t' "$RESULTS_FILE"; then
  echo "compatibility matrix checks failed" >&2
  exit 1
fi

echo "compatibility matrix checks passed"
