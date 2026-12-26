@render-trace true
@viewport cols=80 rows=24
@shell sh
@env-mode clean
new-session
start-program name=log data.interval=60000
# The frame that shows the program itself is not the one that is measured.
assert-screen equals=''
render-mark id='after_boot'
program-data data.line='bmux_render_one_line'
assert-screen equals='12:00:00.000 NOTE  bmux_render_one_line'
assert-render since='after_boot' min_frames=1 max_frames=1 full_frame=false max_full_frame_frames=0 max_rows_emitted=1 max_cells_emitted=78
