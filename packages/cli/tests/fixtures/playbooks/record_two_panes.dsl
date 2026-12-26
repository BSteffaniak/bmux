# Recorded, converted and run again by playbook_from_recording_two_panes.
@viewport cols=80 rows=24
@shell sh
new-session
send-keys keys='echo left-$((40 + 2))\r'
wait-for pattern='left-42\n.+' timeout=60000
split-pane direction=vertical ratio=0.3
send-keys keys='echo "it'
send-keys keys='\'s right"\r'
wait-for pattern='\nit.s right\n.+' pane=2 timeout=60000
send-keys keys='stty size\r'
wait-for pattern='\n\d+ \d+\n.+' pane=2 timeout=60000
resize-viewport cols=100 rows=30
send-keys keys='clear; stty size; echo ${TERM:+resized}\r' pane=2
wait-for pattern='\d+ \d+\nresized\n.+' pane=2 timeout=60000
focus-pane target=1
send-keys keys='echo back\\\\slash\r'
wait-for pattern='\nback.slash\n.+' pane=1 timeout=60000
snapshot id=end
