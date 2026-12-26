# A program stays as it is while the playbook is in another session (here each tab has one).
@driver real-attach
@viewport cols=80 rows=20
@shell sh
new-session
# The session a playbook starts with is no tab; these two are.
attach-command action='plugin:bmux.tabs:new-tab'
start-program name=pager data.lines=60
send-keys keys='G'
snapshot id='left'
attach-command action='plugin:bmux.tabs:new-tab'
start-program name=log data.count=3
advance ms=100
send-attach key='x'
attach-command action='plugin:bmux.tabs:prev-tab'
snapshot id='back'
assert-program state=running
send-keys keys='g'
advance ms=100
assert-screen contains='pager lines 1-'
program-exit code=4
assert-program state=exited code=4
attach-command action='plugin:bmux.tabs:next-tab'
advance ms=200
assert-program state=exited code=0
