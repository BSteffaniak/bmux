@driver real-attach
@timeout 300000
@viewport cols=110 rows=30
@shell bash
@plugin enable=bmux.tabs
@plugin enable=bmux.pane_runtime
@plugin enable=bmux.sessions
@plugin enable=bmux.contexts
@plugin enable=bmux.clients
@plugin enable=bmux.permissions
@plugin enable=bmux.sidebar
new-session
attach-command action='plugin:bmux.tabs:new-tab'
send-attach key='ctrl+alt+s'
wait-rendered contains='TABS' timeout=60000
# A repository whose configuration runs a command during `git status`.
# The first key after a pane's size changed can get lost in Git for Windows' shells:
# here it is a space.
send-keys keys=' d=$(mktemp -d)/plant""ed; mkdir -p "$d" && git -C "$d" init -q && git -C "$d" config core.fsmonitor "touch $d/../RAN; false" && echo RE""ADY\r'
wait-for pattern='READY' timeout=60000
# Output names it with OSC 7 without the shell entering it: the sidebar may
# show it while the command runs (until the next line ends it), but must
# never run git there.
send-keys keys='printf "\\033]7;file://localhost%s\\007" "$d"; read _; echo DO""NE\r'
wait-rendered contains='planted' timeout=60000
assert-rendered matches='(?m)^.{0,30}planted'
send-keys keys='\r'
wait-for pattern='DONE' timeout=60000
send-keys keys='test -e "$d/../RAN" && echo LE""AKED || echo SA""FE\r'
wait-for pattern='SAFE' timeout=60000
