if [[ -o interactive && -n ${APPLICATION_RESURRECTION_HOST:-} && -n ${BMUX_SHELL_CALLBACK:-} && ${__BMUX_NESTED_PID:-} != $$ ]]; then
  __BMUX_NESTED_PID=$$
  __BMUX_NESTED_EXECUTABLE=${commands[zsh]}
  # This shell's startup files may have replaced XDG_DATA_DIRS too; shells it
  # starts find their hooks through it. Once in the list it is not added again.
  __bmux_nested_share() {
    if [[ -n "${BMUX_NESTED_SHARE:-}" && ":${XDG_DATA_DIRS:-}:" != *":${BMUX_NESTED_SHARE}:"* ]]; then
      export XDG_DATA_DIRS="${BMUX_NESTED_SHARE}:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
    fi
  }
  # A program that outlives its bmux server (tmux, an editor) starts shells whose
  # callback may be gone, or go while they run. They say nothing.
  __bmux_nested_precmd() {
    __bmux_nested_share
    [[ -x $BMUX_SHELL_CALLBACK ]] || return 0
    local cwd
    cwd=$("$BMUX_SHELL_CALLBACK" __shell-invocation location "$__BMUX_NESTED_EXECUTABLE" "$$" '' "$PWD") || return
    if [[ -n $cwd ]]; then builtin cd -- "$cwd" || return; fi
    "$BMUX_SHELL_CALLBACK" __shell-invocation prompt "$__BMUX_NESTED_EXECUTABLE" "$$" '' "$PWD"
  }
  __bmux_nested_preexec() {
    [[ -x $BMUX_SHELL_CALLBACK ]] || return 0
    "$BMUX_SHELL_CALLBACK" __shell-invocation start "$__BMUX_NESTED_EXECUTABLE" "$$" "$1" "$PWD"
  }
  autoload -Uz add-zsh-hook
  add-zsh-hook precmd __bmux_nested_precmd
  add-zsh-hook preexec __bmux_nested_preexec
fi
