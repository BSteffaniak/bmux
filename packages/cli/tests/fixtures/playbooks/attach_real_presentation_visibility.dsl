@driver real-attach
@timeout 300000
@viewport cols=100 rows=30
@shell sh
@plugin enable=bmux.tabs
@plugin enable=bmux.pane_runtime
@plugin enable=bmux.sessions
@plugin enable=bmux.contexts
@plugin enable=bmux.clients
@plugin enable=bmux.permissions
@plugin enable=bmux.sidebar
new-session
# The sidebar starts hidden by default, so output begins right after the
# pane's border. Markers are printed in two halves so the echoed command line
# cannot match.
send-keys keys='clear; printf %s%s HID DEN_OK\r'
wait-rendered contains='HIDDEN_OK' timeout=60000
assert-rendered matches='(?m)^│HIDDEN_OK'
send-attach key='ctrl+alt+s'
wait-rendered contains=' TABS ' timeout=60000
send-attach key='ctrl+alt+s'
# The first key after a pane's size changed can get lost in Git for Windows' shells:
# here it is a space.
# The marker has a line of its own: the pane gets wider when the sidebar goes, and macOS's shell
# then draws its prompt's line again, which would clear the marker from it.
send-keys keys=' clear; echo HIDDEN""AGAIN_OK\r'
wait-rendered contains='HIDDENAGAIN_OK' timeout=60000
# The text can be drawn before the sidebar is gone. Then the pane's border is wider than the
# pane was beside it.
wait-rendered contains='──────────────────────────────────────────────────────────────────────────────────────────' timeout=60000
assert-rendered matches='(?m)^│HIDDENAGAIN_OK'
