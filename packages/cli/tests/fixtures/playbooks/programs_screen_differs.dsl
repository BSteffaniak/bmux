@viewport cols=30 rows=5
@shell sh
@resource PAGE=programs_screen_differs.screen
new-session
start-program name=pager data.text='one'
assert-screen resource=PAGE
