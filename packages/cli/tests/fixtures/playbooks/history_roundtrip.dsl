@timeout 300000
@driver real-attach
@sandbox-config packages/cli/tests/fixtures/playbooks/history_boundary.toml
@viewport cols=80 rows=24
@shell sh
@env-mode clean
new-session
send-keys keys='printf "\\e[2J\\e[H"; seq 1 50\r'
# The command line itself shows 50; wait for seq's own last line.
wait-for pattern='(?m)^50 *$' timeout=60000
send-attach key='ctrl+a ['
wait-rendered contains='SCROLL' timeout=60000
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-attach key='shift+g'
send-attach key='ctrl+y'
send-attach key='ctrl+e'
# Line 50 is not on the top page: only a frame after these keys shows it.
wait-rendered contains='│50 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-attach key='shift+g'
send-attach key='ctrl+y'
send-attach key='ctrl+e'
# Line 50 is not on the top page: only a frame after these keys shows it.
wait-rendered contains='│50 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-attach key='shift+g'
send-attach key='ctrl+y'
send-attach key='ctrl+e'
# Line 50 is not on the top page: only a frame after these keys shows it.
wait-rendered contains='│50 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-attach key='shift+g'
send-attach key='ctrl+y'
send-attach key='ctrl+e'
# Line 50 is not on the top page: only a frame after these keys shows it.
wait-rendered contains='│50 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-attach key='shift+g'
send-attach key='ctrl+y'
send-attach key='ctrl+e'
# Line 50 is not on the top page: only a frame after these keys shows it.
wait-rendered contains='│50 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-attach key='shift+g'
send-attach key='ctrl+y'
send-attach key='ctrl+e'
# Line 50 is not on the top page: only a frame after these keys shows it.
wait-rendered contains='│50 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-attach key='shift+g'
send-attach key='ctrl+y'
send-attach key='ctrl+e'
# Line 50 is not on the top page: only a frame after these keys shows it.
wait-rendered contains='│50 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='g'
wait-rendered contains='│1 ' timeout=60000
send-attach key='shift+g'
send-attach key='ctrl+y'
send-attach key='ctrl+e'
# Line 50 is not on the top page: only a frame after these keys shows it.
wait-rendered contains='│50 ' timeout=60000
assert-rendered contains='SCROLL'
send-attach key='escape'
