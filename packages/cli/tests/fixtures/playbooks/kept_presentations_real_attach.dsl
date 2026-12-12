@driver real-attach
@timeout 300000
@viewport cols=120 rows=36
@shell sh
@sandbox-config packages/cli/tests/fixtures/playbooks/frontend_ports_real_attach.toml
new-session name='bootstrap'
# The tab bar this attachment keeps follows the tabs.
send-attach key='alt+a'
wait-rendered contains='<active:deps>' timeout=60000
send-attach key='alt+b'
wait-rendered contains='<active:docs>' timeout=60000
# The sidebar this attachment keeps answers its own command here.
send-attach key='ctrl+alt+s'
wait-rendered contains=' TABS ' timeout=60000
# So does the bar: hidden in this attachment, then shown again.
send-attach key='ctrl+alt+b'
wait-rendered contains=' TABS ' timeout=60000
assert-screen not_contains='<active:docs>'
send-attach key='ctrl+alt+b'
wait-rendered contains='<active:docs>' timeout=60000
