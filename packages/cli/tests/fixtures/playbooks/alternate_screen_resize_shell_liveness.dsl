@name alternate-screen-resize-shell-liveness
@timeout 300000
@viewport cols=40 rows=10
@shell sh
@env-mode clean

new-session
# The alternate screen stays up until the line after the resize releases it.
send-keys keys='printf "SHELL_BEFORE\\n"; printf "\\e[?1049h\\e[2J\\e[HALT_ACTIVE"; read _; printf "\\e[?1049l"; printf "SHELL_RETURNED\\n"\r'
wait-for pattern='ALT_ACTIVE' timeout=60000
resize-viewport cols=80 rows=24
# The first key after a pane's size changed can get lost in Git for Windows' shells:
# here it is a space.
send-keys keys=' \r'
wait-for pattern='SHELL_RETURNED' timeout=60000
send-keys keys='printf "PANE_STILL_ALIVE\\n"\r'
wait-for pattern='PANE_STILL_ALIVE' timeout=60000
screen
assert-screen contains='SHELL_RETURNED'
assert-screen contains='PANE_STILL_ALIVE'
