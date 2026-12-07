@driver real-attach
@timeout 300000
@viewport cols=100 rows=30
@shell sh
@sandbox-config packages/cli/tests/fixtures/playbooks/workspaces_real_attach.toml
# The playbook ends its attachment while the finder's prompt is still open:
# ending the attachment must answer that prompt, so the finder's activation
# drains and the process shuts down promptly.
new-session name='bootstrap'
send-attach key='c'
wait-rendered contains='<active:tab-1>' timeout=60000
send-attach key='c'
wait-rendered contains='<active:tab-2>' timeout=60000
send-attach key='alt+f'
wait-rendered contains='Find Tab' timeout=60000
