@render-trace true
@viewport cols=80 rows=24
@shell sh
@env-mode clean
new-session
split-pane direction=vertical
render-mark id='focus'
focus-pane target=1
assert-render since='focus' max_frames=0 max_rows_emitted=0 max_cells_emitted=0 full_frame=false expected_emitted_rows='' expected_emitted_row_segments='' expected_trace_ops=''
# The focus did move: what is typed goes to the first pane.
# The first key after a pane's size changed can get lost in Git for Windows' shells:
# here it is a space.
send-keys keys=' echo typed-$((40+2))\r'
wait-for pane=1 pattern='typed-42'
