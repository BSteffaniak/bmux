@viewport cols=30 rows=12
@shell sh
@env-mode clean
@resource TEXT=structured_reflow_text.toml

new-session
start-program resource=TEXT
assert-screen equals='abcdefghijklmnopqrstuvwxyz01\n23456789'
resize-viewport cols=22 rows=12
assert-screen equals='abcdefghijklmnopqrst\nuvwxyz0123456789'
resize-viewport cols=42 rows=12
assert-screen equals='abcdefghijklmnopqrstuvwxyz0123456789'
send-keys keys='n'
assert-screen equals='abcdefghijklmnopqrstuvwxyz0123456789\nhard-newline-one\nhard-newline-two'
resize-viewport cols=22 rows=12
assert-screen equals='abcdefghijklmnopqrst\nuvwxyz0123456789\nhard-newline-one\nhard-newline-two'
resize-viewport cols=42 rows=12
send-keys keys='n'
resize-viewport cols=22 rows=12
assert-screen equals='abcdefghijklmnopqrst\nuvwxyz0123456789\nhard-newline-one\nhard-newline-two\nstyledabcdefghijklmn\nopqrstuvwxyz01234567\n89'
