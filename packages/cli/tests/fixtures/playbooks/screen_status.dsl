@viewport cols=80 rows=24
@shell sh
new-session
send-keys keys='printf "visible_text_%s\\n" marker\r'
wait-for pattern='visible_text_marker' timeout=60000
screen
status
