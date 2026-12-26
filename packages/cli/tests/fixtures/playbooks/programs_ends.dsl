# Every way a program can end, each in the pane that the last one ended in.
@viewport cols=60 rows=12
@shell sh
new-session
start-program name=pager data.text='one\ntwo'
assert-program state=running
send-keys keys='q'
assert-program state=exited code=0
start-program name=prompt
send-keys keys='exit 7\r'
assert-program state=exited code=7
start-program name=progress data.total=3 data.interval=100
advance ms=299
assert-program state=running
advance ms=1
assert-program state=exited code=0
assert-screen contains='3 of 3 done'
start-program name=editor
program-exit code=9
assert-program state=exited code=9
start-program name=editor
program-signal signal=HUP
assert-program state=killed signal=HUP
start-program name=log
program-signal signal=KILL
assert-program state=killed signal=KILL
start-program name=log
send-keys keys='\x03'
assert-program state=killed signal=INT
start-program name=processes
program-crash
assert-program state=killed signal=SEGV
assert-layout pane_count=1
