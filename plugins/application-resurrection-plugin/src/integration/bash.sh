# Loaded by an interactive nested Bash, never by noninteractive scripts.
if [[ $- == *i* && -n ${APPLICATION_RESURRECTION_HOST:-} && -n ${BMUX_SHELL_CALLBACK:-} && ${__BMUX_NESTED_PID:-} != $$ ]]; then
  __BMUX_NESTED_PID=$$
  __BMUX_NESTED_EXECUTABLE="${BASH}"
  # This shell's startup files may have replaced XDG_DATA_DIRS too; shells it
  # starts find their hooks through it. Once in the list it is not added again.
  __bmux_nested_share() {
    if [[ -n "${BMUX_NESTED_SHARE:-}" && ":${XDG_DATA_DIRS:-}:" != *":${BMUX_NESTED_SHARE}:"* ]]; then
      export XDG_DATA_DIRS="${BMUX_NESTED_SHARE}:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
    fi
  }
  # A program that outlives its bmux server (tmux, an editor) starts shells whose
  # callback may be gone, or go while they run. They say nothing.
  # It may also be there but unable to start, when the libraries of a server that
  # ended were removed. Only the shell or the loader says so, on standard error:
  # that goes nowhere, and the callback's own errors come through descriptor 3.
  __bmux_nested_precmd() {
    __bmux_nested_share
    [[ -x $BMUX_SHELL_CALLBACK ]] || return 0
    local cwd
    cwd=$("$BMUX_SHELL_CALLBACK" __shell-invocation location "$__BMUX_NESTED_EXECUTABLE" "$$" '' "$PWD" 3 3>&2 2>/dev/null) || {
      cwd=$?
      # It cannot start, and will not later: do not try again, here or in shells below.
      [[ $cwd != 12[67] ]] || unset BMUX_SHELL_CALLBACK
      return $cwd
    }
    if [[ -n $cwd ]]; then builtin cd -- "$cwd" || return; fi
    "$BMUX_SHELL_CALLBACK" __shell-invocation prompt "$__BMUX_NESTED_EXECUTABLE" "$$" '' "$PWD" 3 3>&2 2>/dev/null
    __BMUX_NESTED_READY=1
  }
  __bmux_nested_preexec() {
    [[ ${__BMUX_NESTED_READY:-0} == 1 ]] || return
    __BMUX_NESTED_READY=0
    [[ -x $BMUX_SHELL_CALLBACK ]] || return 0
    local cmd=${1:-}
    if [[ -z $cmd ]]; then
      cmd=$(HISTTIMEFORMAT= builtin history 1)
      if [[ $cmd =~ ^[[:space:]]*[0-9]+[[:space:]]+(.*)$ ]]; then cmd=${BASH_REMATCH[1]}; fi
    fi
    [[ -n $cmd ]] && "$BMUX_SHELL_CALLBACK" __shell-invocation start "$__BMUX_NESTED_EXECUTABLE" "$$" "$cmd" "$PWD" 3 3>&2 2>/dev/null
  }
  __bmux_nested_bp_preexec() { __BMUX_NESTED_READY=1; __bmux_nested_preexec "$1"; }
  preexec_functions+=(__bmux_nested_bp_preexec)
  if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 501)); then
    PROMPT_COMMAND+=(__bmux_nested_precmd)
  else
    # Before 5.1 (macOS ships 3.2) Bash runs only the first element: join it,
    # after what is there, so the hook is still the prompt's last work.
    if [[ -n ${PROMPT_COMMAND:-} ]]; then
      PROMPT_COMMAND+=$'\n__bmux_nested_precmd'
    else
      PROMPT_COMMAND=__bmux_nested_precmd
    fi
    # An exported value would name this shell's function in shells it starts.
    export -n PROMPT_COMMAND
  fi
  trap '__bmux_nested_preexec' DEBUG
fi
