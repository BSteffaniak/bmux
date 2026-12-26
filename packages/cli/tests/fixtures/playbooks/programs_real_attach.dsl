# Keys, a paste and the mouse, from the attached terminal to the program.
@driver real-attach
@viewport cols=80 rows=24
@shell sh
new-session
start-program name=showcase
send-attach key='x'
assert-screen contains='key x'
paste-attach text='wide 漢'
assert-screen contains='paste "wide 漢"'
locate id=button text='Click me'
terminal-event kind=mouse phase=down button=left col='${button.center_col}' row='${button.row}'
assert-screen contains='left down at 9,'
terminal-event kind=mouse phase=up button=left col='${button.center_col}' row='${button.row}'
assert-screen contains='clicked 1 times'
assert-screen contains='left up at 9,'
resize-viewport cols=100 rows=30
assert-screen contains='clicked 1 times'
send-attach key='q'
assert-program state=exited code=0
