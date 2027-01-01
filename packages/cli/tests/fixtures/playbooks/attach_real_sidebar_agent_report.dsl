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
@plugin enable=bmux.agents
new-session
attach-command action='plugin:bmux.tabs:new-tab'
send-attach key='ctrl+alt+s'
wait-rendered contains='TABS' timeout=60000
# The first key after a pane's size changed can get lost in Git for Windows' shells:
# here it is a space.
send-keys keys=' set +H\r'
# A job reports, with the pane's marker, that it is blocked: the sidebar
# says so with its message (assembled here, so it is never typed).
send-keys keys='a=app; M=$(printf ${a}rove | base64); R="\\033]633;bmux;$BMUX_SHELL_MARKER;agent;blocked;;$M\\007"; export R; echo RE""ADY\r'
wait-for pattern='READY' timeout=60000
# The job keeps running (reading the terminal) for the rest of the playbook.
send-keys keys='sh -c "printf %b \$R; read _"\r'
wait-rendered contains='needs input' timeout=60000
assert-rendered matches='(?m)^.{0,30}needs input'
wait-rendered contains='approve' timeout=60000
assert-rendered matches='(?m)^.{0,30}approve'
