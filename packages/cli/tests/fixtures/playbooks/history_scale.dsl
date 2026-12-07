@timeout 300000
@driver real-attach
@sandbox-config packages/cli/tests/fixtures/playbooks/history_boundary.toml
@viewport cols=80 rows=24
@shell sh
@env-mode clean
@var LINES=1000
new-session
send-keys keys='printf "\\e[2J\\e[H"; seq 1 ${LINES}\r'
# The command line itself shows ${LINES}; wait for seq's own last line.
wait-for pattern='(?m)^${LINES} *$' timeout=60000
send-attach key='ctrl+a ['
wait-rendered contains='SCROLL' timeout=60000
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-attach key='shift+g'
wait-rendered contains='${LINES} ' timeout=60000
send-attach key='ctrl+y'
send-attach key='ctrl+y'
send-attach key='ctrl+e'
send-attach key='ctrl+e'
wait-rendered contains='${LINES} ' timeout=60000
resize-viewport cols=40 rows=30
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-attach key='shift+g'
wait-rendered contains='${LINES} ' timeout=60000
send-attach key='escape'
