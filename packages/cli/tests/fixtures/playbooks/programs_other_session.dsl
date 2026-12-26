# The same without an attached terminal: what is killed is only session b.
@viewport cols=60 rows=12
@shell sh
new-session name=a
start-program name=pager data.lines=60
new-session name=b
start-program name=log
advance ms=100
kill-session name=a
advance ms=100
assert-program state=running
assert-screen contains='12:00:00.200'
