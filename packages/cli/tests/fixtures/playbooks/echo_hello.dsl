@viewport cols=80 rows=24
@shell sh
new-session
# Only executed output contains the contiguous sentinel; terminal echo cannot
# satisfy the wait before the command runs. The keys may arrive before the
# shell's first prompt, which then precedes the output on its line, so the
# output starts a line of its own.
send-keys keys='printf "\\n%s%s\\n" hello_world_ test\r'
wait-for pattern='(?m)^hello_world_test *$' timeout=60000
assert-screen contains='hello_world_test'
