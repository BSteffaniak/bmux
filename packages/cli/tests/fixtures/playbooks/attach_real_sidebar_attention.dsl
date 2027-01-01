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
attach-command action='plugin:bmux.tabs:new-tab'
send-attach key='ctrl+alt+s'
wait-rendered contains='TABS' timeout=60000
# The second tab rings the bell after we have switched away from it: its
# background job waits on a FIFO the tab we switch to writes. It needs a
# backslash and an `a`, so the backslash is doubled: a single one types the BEL byte
# itself, at which the shell rings at once, in the tab still on screen, and leaves
# the job nothing to ring. The length it echoes proves which of the two arrived.
# The first key after a pane's size changed can get lost in Git for Windows' shells:
# here it is a space.
send-keys keys=' bell="\\a"; mkfifo "$HOME/ring"; (read _ < "$HOME/ring"; printf "$bell") & echo "$${#bell}-READY"\r'
wait-for pattern='2-READY' timeout=60000
attach-command action='plugin:bmux.tabs:prev-tab'
# Ring only once the attachment shows the tab we switched to: a bell from the
# tab still on screen is not a background bell.
# The space as above.
send-keys keys=' echo SHO""WN\r'
wait-rendered contains='SHOWN' timeout=60000
send-keys keys='echo > "$HOME/ring"\r'
wait-rendered contains='needs input' timeout=60000
assert-rendered matches='(?m)^.{0,30}needs input'
