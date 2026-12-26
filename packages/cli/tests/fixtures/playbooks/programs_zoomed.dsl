# A zoomed pane hides the others; their programs go on and are there after it.
@driver real-attach
@viewport cols=80 rows=24
@shell sh
new-session
start-program name=pager data.lines=60
start-program name=log split=vertical data.count=3
assert-layout pane_count=2
advance ms=100
attach-command action='plugin:bmux.tabs:zoom-pane'
# Only the zoomed pane is shown.
assert-layout pane_count=1
assert-program state=running
advance ms=100
attach-command action='plugin:bmux.tabs:zoom-pane'
assert-layout pane_count=2
assert-program pane=1 state=running
assert-program pane=2 state=running
send-keys pane=1 keys='G'
assert-screen pane=1 contains='-60/60 100%'
program-exit pane=1 code=4
assert-program pane=1 state=exited code=4
advance pane=2 ms=100
assert-program pane=2 state=exited code=0
