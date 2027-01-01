# Recorded, converted and run again by playbook_from_recording_what_differs_and_ends.
@viewport cols=80 rows=24
@shell sh
new-session
split-pane direction=vertical
# One prompt on every system, on a screen without the shell's own: that can have
# several lines.
# The first key after a pane's size changed can get lost in Git for Windows' shells:
# here it is a space.
send-keys keys=' PS1="$ "; printf "\\033[2J\\033[Hrea%s\\n" dy\r' pane=1
wait-for pattern='^ready\n\$$' pane=1 timeout=60000
send-keys keys='date\r' pane=1
wait-for pattern='date\n.*\d+:.*\n.+' pane=1 timeout=60000
send-keys keys='mktemp -u\r' pane=1
wait-for pattern='mktemp -u\n.+\n.+' pane=1 timeout=60000
send-keys keys='stty -echo; read x; stty echo; echo; echo "$x" | wc -c\r' pane=1
sleep ms=500
send-keys keys='hunter2\r' pane=1
wait-for pattern='\n *8\n.+' pane=1 timeout=60000
send-keys keys='exit\r' pane=2
wait-for pattern='pane process exited' pane=2 timeout=60000
sleep ms=400
send-keys keys='echo end\r' pane=1
wait-for pattern='\nend\n.+' pane=1 timeout=60000
