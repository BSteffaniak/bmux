@driver real-attach
@timeout 300000
@viewport cols=100 rows=30
@shell sh
@sandbox-config packages/cli/tests/fixtures/playbooks/frontend_ports_real_attach.toml
new-session name='bootstrap'
send-attach key='alt+a'
wait-rendered contains='<active:deps>' timeout=60000
# The prompted action's form outlives its command; submitting it dispatches
# the substituted action to the attach loop.
send-attach key='alt+y'
wait-rendered contains='Named tab' timeout=60000
send-attach key='p'
send-attach key='a'
send-attach key='l'
send-attach key='enter'
wait-rendered contains='<active:pal>' timeout=60000
