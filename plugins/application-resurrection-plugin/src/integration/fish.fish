if status is-interactive; and set -q APPLICATION_RESURRECTION_HOST; and set -q BMUX_SHELL_CALLBACK; and not set -q __bmux_nested_installed
  set -g __bmux_nested_installed 1
  set -g __bmux_nested_executable (status fish-path)
  # A callback may be there but unable to start, when the libraries of a server that
  # ended were removed. These hooks came from it, so it could start then. Fish itself
  # says when it no longer can, whatever the redirection. So it is not tried again,
  # here or in shells below. (Only a long command is too long for a program that
  # works.) The loader's message goes nowhere; the callback's own errors come through
  # descriptor 3.
  function __bmux_nested_callback
    "$BMUX_SHELL_CALLBACK" __shell-invocation $argv 3 3>&2 2>/dev/null
    set -l result $status
    if contains $result 125 126 127; and test (string length -- "$argv[4]") -lt 16384
      set -e BMUX_SHELL_CALLBACK
    end
    return $result
  end
  function __bmux_nested_prompt --on-event fish_prompt
    # This shell's startup files may have replaced XDG_DATA_DIRS too; shells it
    # starts find their hooks through it. Once in the list it is not added again.
    if test -n "$BMUX_NESTED_SHARE"; and not contains -- "$BMUX_NESTED_SHARE" (string split : -- "$XDG_DATA_DIRS")
      if test -n "$XDG_DATA_DIRS"
        set -gx XDG_DATA_DIRS "$BMUX_NESTED_SHARE:$XDG_DATA_DIRS"
      else
        set -gx XDG_DATA_DIRS "$BMUX_NESTED_SHARE:/usr/local/share:/usr/share"
      end
    end
    # A program that outlives its bmux server (tmux, an editor) starts shells whose
    # callback may be gone, or go while they run. They say nothing.
    test -x "$BMUX_SHELL_CALLBACK"; or return 0
    set -l cwd (__bmux_nested_callback location "$__bmux_nested_executable" "$fish_pid" '' "$PWD")
    if test $status -ne 0; return; end
    if test -n "$cwd"; builtin cd -- "$cwd"; or return; end
    __bmux_nested_callback prompt "$__bmux_nested_executable" "$fish_pid" '' "$PWD"
  end
  function __bmux_nested_preexec --on-event fish_preexec
    test -x "$BMUX_SHELL_CALLBACK"; or return 0
    __bmux_nested_callback start "$__bmux_nested_executable" "$fish_pid" "$argv[1]" "$PWD"
  end
end
