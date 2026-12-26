@viewport cols=120 rows=40
@shell sh
new-session
start-program name=prompt data.prompt='one> ' pane=1
start-program name=prompt data.prompt='two> ' split=vertical pane=1
send-keys keys='echo pane1_marker\r' pane=1
send-keys keys='echo pane2_marker\r' pane=2
assert-screen equals='one> echo pane1_marker\npane1_marker\none>' pane=1
assert-screen equals='two> echo pane2_marker\npane2_marker\ntwo>' pane=2
