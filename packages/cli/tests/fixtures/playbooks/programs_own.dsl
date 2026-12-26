@viewport cols=40 rows=8
@shell sh
@resource LOGIN=programs_own.toml
@resource LOGIN_SCREEN=programs_own.screen
new-session
start-program resource=LOGIN data.user='gr\'ace' clock=2030-05-06T07:08:09
assert-screen resource=LOGIN_SCREEN
send-keys keys='y'
advance ms=1499
assert-screen equals='Please wait, it is 07:08:09'
advance ms=1
assert-screen equals='Welcome after 1500 ms'
program-signal signal=USR1
assert-screen resource=LOGIN_SCREEN
send-keys keys='q'
assert-program state=exited code=3
