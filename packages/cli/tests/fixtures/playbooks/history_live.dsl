@timeout 300000
@driver real-attach
@sandbox-config packages/cli/tests/fixtures/playbooks/history_live.toml
@viewport cols=80 rows=24
@shell sh
@env-mode clean

new-session
send-keys keys='printf "\\e[2J\\e[H"; seq 1 60\r'
# The command line itself shows 60; wait for seq's own last line.
wait-for pattern='(?m)^60 *$' timeout=60000
send-attach key='ctrl+a ['
wait-rendered contains='SCROLL' timeout=60000
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-keys keys='seq 61 120\r'
# The pane has the new output; the scrolled view stays where it was.
wait-for pattern='(?m)^120 *$' timeout=60000
assert-rendered contains='│1 '
resize-viewport cols=40 rows=30
send-attach key='g'
wait-rendered contains='SCROLL' timeout=60000
send-attach key='escape'
send-attach key='ctrl+a ['
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-attach key='escape'
