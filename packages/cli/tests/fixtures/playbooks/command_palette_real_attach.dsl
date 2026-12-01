@driver real-attach
@timeout 300000
@viewport cols=120 rows=36
@shell sh
@sandbox-config packages/cli/tests/fixtures/playbooks/frontend_ports_real_attach.toml
new-session name='bootstrap'
send-attach key='alt+a'
wait-rendered contains='<active:deps>' timeout=60000
send-attach key='alt+b'
wait-rendered contains='<active:docs>' timeout=60000
# The palette's selection outlives its command and is dispatched to the attach
# loop: switching to the previous tab.
send-attach key='alt+p'
wait-rendered contains='Command Palette' timeout=60000
send-attach key='p'
send-attach key='r'
send-attach key='e'
send-attach key='v'
send-attach key='i'
send-attach key='o'
send-attach key='u'
send-attach key='s'
send-attach key='space'
send-attach key='w'
send-attach key='o'
send-attach key='r'
send-attach key='k'
send-attach key='s'
send-attach key='p'
send-attach key='a'
send-attach key='c'
send-attach key='e'
wait-rendered contains='bmux.tabs:prev-tab' timeout=60000
send-attach key='enter'
wait-rendered contains='<active:deps>' timeout=60000
