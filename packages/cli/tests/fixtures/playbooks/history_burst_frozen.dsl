@timeout 300000
@driver real-attach
@sandbox-config packages/cli/tests/fixtures/playbooks/history_boundary.toml
@viewport cols=80 rows=24
@shell sh
@env-mode clean
new-session
send-keys keys='printf "\\e[2J\\e[H"; seq 1 10000\r'
# The command line itself shows 10000; wait for seq's own last line.
wait-for pattern='(?m)^10000 *$' timeout=60000
send-attach key='ctrl+a ['
wait-rendered contains='SCROLL' timeout=60000
send-attach key='ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e'
wait-rendered contains='10000 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e'
wait-rendered contains='10000 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e'
wait-rendered contains='10000 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e'
wait-rendered contains='10000 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+y ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e ctrl+e'
wait-rendered contains='10000 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='escape'
