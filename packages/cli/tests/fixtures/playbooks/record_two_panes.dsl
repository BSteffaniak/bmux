# Recorded, converted and run again by playbook_from_recording_two_panes.
@viewport cols=80 rows=24
@shell sh
new-session
# One prompt on every system, on a screen without the shell's own: that can have
# several lines, which break elsewhere when the pane is resized.
send-keys keys='PS1="$ "; printf "\\033[2J\\033[Hrea%s\\n" dy\r'
wait-for pattern='^ready\n\$$' timeout=60000
# Short enough for the pane's width after the split: a line that wraps there is drawn
# again in steps on Windows, and the recording can have any of them.
send-keys keys='echo left-$((40+2))\r'
wait-for pattern='left-42\n.+' timeout=60000
split-pane direction=vertical ratio=0.3
send-keys keys='PS1="$ "; printf "\\033[2J\\033[Hrea%s\\n" dy\r'
wait-for pattern='^ready\n\$$' pane=2 timeout=60000
send-keys keys='echo "it'
send-keys keys='\'s right"\r'
wait-for pattern='\nit.s right\n.+' pane=2 timeout=60000
send-keys keys='stty size\r'
wait-for pattern='\n\d+ \d+\n.+' pane=2 timeout=60000
resize-viewport cols=100 rows=30
# The first key after a pane's size changed can get lost in Git for Windows' shells:
# here it is Ctrl+U, which shows nothing either way.
send-keys keys='\x15clear; stty size; echo ${TERM:+resized}\r' pane=2
wait-for pattern='\d+ \d+\nresized\n.+' pane=2 timeout=60000
focus-pane target=1
# Ctrl+U as above.
send-keys keys='\x15echo back\\\\slash\r'
wait-for pattern='\nback.slash\n.+' pane=1 timeout=60000
snapshot id=end
