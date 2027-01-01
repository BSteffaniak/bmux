# `focus-pane` and `close-pane` number the panes as every other step does.
@viewport cols=80 rows=24
@shell sh
@env-mode clean
new-session
split-pane direction=vertical
# The first key after a pane's size changed can get lost in Git for Windows' shells:
# here it is a space.
send-keys pane=1 keys=' A=first\r'
send-keys pane=2 keys='A=second\r'
focus-pane target=1
send-keys keys='echo in-$A-pane\r'
wait-for pane=1 pattern='in-first-pane'
focus-pane target=2
send-keys keys='echo in-$A-pane\r'
wait-for pane=2 pattern='in-second-pane'
close-pane target=1
assert-layout pane_count=1
# The space as above.
send-keys pane=1 keys=' echo left-$A-pane\r'
wait-for pane=1 pattern='left-second-pane'
