@timeout 300000
@driver real-attach
@sandbox-config packages/cli/tests/fixtures/playbooks/history_boundary.toml
@viewport cols=80 rows=24
@shell sh
@env-mode clean

new-session
send-keys keys='printf "\\e[2J\\e[H"; seq 1 30\r'
# The command line itself shows 30; wait for seq's own last line.
wait-for pattern='(?m)^30 *$' timeout=60000
send-attach key='ctrl+a ['
wait-rendered contains='SCROLL' timeout=60000
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
resize-viewport cols=40 rows=30
send-attach key='g'
# Line 27 fits only the taller page: a frame at the new size shows it.
wait-rendered contains='│27 ' timeout=60000
assert-rendered contains='│1 '
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
assert-rendered contains='│27 '
send-attach key='escape'
send-attach key='ctrl+a ['
wait-rendered contains='SCROLL' timeout=60000
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
wait-rendered contains='│27 ' timeout=60000
send-attach key='escape'
