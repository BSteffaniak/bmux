@driver real-attach
@timeout 300000
@viewport cols=120 rows=36
@shell sh
@sandbox-config packages/cli/tests/fixtures/playbooks/theme_picker_real_attach.toml
new-session name='bootstrap'
send-keys keys='printf "\\033[2J\\033[HMARK\\n"\r'
wait-for pattern='MARK' timeout=60000
# The pick-theme command returns once the appearance panel is open; preview,
# cancel and confirm all run afterwards over the command's captured async route.
send-attach key='alt+t'
wait-rendered contains='Your configuration' timeout=60000
# Typing finds cyberpunk, which begins a live preview; Esc clears the search and
# then restores the previous theme. Only a successful restoration reports it.
send-attach key='c'
send-attach key='y'
send-attach key='b'
wait-rendered contains='Magenta and cyan' timeout=60000
sleep ms=1000
send-attach key='esc'
send-attach key='esc'
wait-rendered contains='theme: configured (preview restored)' timeout=60000
send-attach key='alt+t'
wait-rendered contains='Your configuration' timeout=60000
send-attach key='c'
send-attach key='y'
send-attach key='b'
wait-rendered contains='Magenta and cyan' timeout=60000
send-attach key='enter'
# Reported only after the confirmation committed.
wait-rendered contains='theme: cyberpunk' timeout=60000
# The theme in use is marked, and is the one the panel opens on.
send-attach key='alt+t'
wait-rendered contains='Magenta and cyan' timeout=60000
send-attach key='esc'
