@render-trace true
@shell sh
new-session
start-program name=pager
render-mark id='baseline'
# A second of the program's time, in which it writes nothing.
advance ms=1000
assert-render since='baseline' max_frames=0 max_rows_emitted=0 max_cells_emitted=0 full_frame=false expected_emitted_rows='' expected_emitted_row_segments='' expected_trace_ops=''
