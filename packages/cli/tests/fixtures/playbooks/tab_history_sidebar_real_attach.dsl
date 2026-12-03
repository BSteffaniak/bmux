@driver real-attach
@timeout 300000
@viewport cols=110 rows=30
@shell sh
@sandbox-config packages/cli/tests/fixtures/playbooks/tab_history_sidebar_real_attach.toml
new-session name='bootstrap'
send-attach key='alt+a'
wait-rendered contains='<active:alpha>' timeout=60000
send-keys keys='printf "\\033[2J\\033[HALPHA_MARKER\\n"\r'
wait-for pattern='ALPHA_MARKER' timeout=60000
send-attach key='alt+b'
wait-rendered contains='<active:beta>' timeout=60000
send-keys keys='printf "\\033[2J\\033[HBETA_MARKER\\n"\r'
wait-for pattern='BETA_MARKER' timeout=60000
send-attach key='alt+c'
wait-rendered contains='<active:gamma>' timeout=60000
send-keys keys='printf "\\033[2J\\033[HGAMMA_MARKER\\n"\r'
wait-for pattern='GAMMA_MARKER' timeout=60000
send-attach key='ctrl+alt+s'
wait-rendered contains=' TABS ' timeout=60000
# Click alpha, then beta, in the sidebar.
locate id='alpha' text='alpha'
terminal-event kind=mouse phase=down button=left col='${alpha.center_col}' row='${alpha.row}'
terminal-event kind=mouse phase=up button=left col='${alpha.center_col}' row='${alpha.row}'
wait-rendered contains='<active:alpha>' timeout=60000
wait-for pattern='ALPHA_MARKER' timeout=60000
locate id='beta' text='beta'
terminal-event kind=mouse phase=down button=left col='${beta.center_col}' row='${beta.row}'
terminal-event kind=mouse phase=up button=left col='${beta.center_col}' row='${beta.row}'
wait-rendered contains='<active:beta>' timeout=60000
wait-for pattern='BETA_MARKER' timeout=60000
# last-tab returns to the tab clicked before.
send-attach key='l'
wait-rendered contains='<active:alpha>' timeout=60000
wait-for pattern='ALPHA_MARKER' timeout=60000
assert-screen contains='ALPHA_MARKER'
# A finder jump to gamma; last-tab then returns to alpha, not to beta.
send-attach key='alt+f'
wait-rendered contains='Find Tab' timeout=60000
send-attach key='g'
send-attach key='a'
send-attach key='m'
send-attach key='m'
send-attach key='a'
wait-rendered contains='1/1 matches' timeout=60000
send-attach key='enter'
wait-rendered contains='<active:gamma>' timeout=60000
wait-for pattern='GAMMA_MARKER' timeout=60000
send-attach key='l'
wait-rendered contains='<active:alpha>' timeout=60000
wait-for pattern='ALPHA_MARKER' timeout=60000
assert-screen contains='ALPHA_MARKER'
