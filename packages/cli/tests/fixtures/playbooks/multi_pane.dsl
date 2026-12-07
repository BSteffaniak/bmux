@viewport cols=120 rows=40
@shell sh
new-session
split-pane direction=vertical
send-keys keys='printf "pane%s_marker\\n" 1\r' pane=1
wait-for pattern='pane1_marker' pane=1 timeout=60000
assert-screen contains='pane1_marker' pane=1
send-keys keys='printf "pane%s_marker\\n" 2\r' pane=2
wait-for pattern='pane2_marker' pane=2 timeout=60000
assert-screen contains='pane2_marker' pane=2
