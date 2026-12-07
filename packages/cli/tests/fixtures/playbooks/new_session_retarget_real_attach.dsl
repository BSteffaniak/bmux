@driver real-attach
@timeout 300000
@viewport cols=100 rows=30
@shell sh
@sandbox-config packages/cli/tests/fixtures/playbooks/workspaces_real_attach.toml
new-session name='session-first'
send-keys keys='printf "\\033[2J\\033[HSESSION_%s_MARKER\\n" FIRST\r'
wait-for pattern='SESSION_FIRST_MARKER' timeout=60000
# send-attach returns once the attachment has committed its new target.
send-attach key='ctrl+a shift+c'
send-keys keys='printf "\\033[2J\\033[HSESSION_%s_MARKER\\n" SECOND\r'
wait-for pattern='SESSION_SECOND_MARKER' timeout=60000
assert-screen contains='SESSION_SECOND_MARKER'
assert-screen not_contains='SESSION_FIRST_MARKER'
