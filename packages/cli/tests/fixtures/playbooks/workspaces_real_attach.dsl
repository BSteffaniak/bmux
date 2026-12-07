@driver real-attach
@timeout 300000
@viewport cols=100 rows=30
@shell sh
@sandbox-config packages/cli/tests/fixtures/playbooks/workspaces_real_attach.toml
# Each send-attach returns once the attachment has committed the action and
# its target, so the steps after it address the tab it selected.
new-session name='workspace-first'
send-attach key='c'
send-keys keys='printf "\\033[2J\\033[HWORKSPACE_%s_MARKER\\n" FIRST\r'
wait-for pattern='WORKSPACE_FIRST_MARKER' timeout=60000
send-attach key='alt+w'
assert-screen not_contains='WORKSPACE_FIRST_MARKER'
send-keys keys='printf "\\033[2J\\033[HWORKSPACE_%s_MARKER\\n" SECOND\r'
wait-for pattern='WORKSPACE_SECOND_MARKER' timeout=60000
send-attach key='c'
assert-screen not_contains='WORKSPACE_SECOND_MARKER'
send-attach key='alt+1'
assert-screen contains='WORKSPACE_SECOND_MARKER'
send-attach key='alt+l'
assert-screen contains='WORKSPACE_FIRST_MARKER'
send-attach key='alt+l'
assert-screen contains='WORKSPACE_SECOND_MARKER'
