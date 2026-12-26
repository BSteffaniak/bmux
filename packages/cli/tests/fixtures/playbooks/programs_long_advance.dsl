# More time than can pass before the timeout: the playbook still ends then.
@timeout 6000
@viewport cols=60 rows=12
@shell sh
new-session
start-program name=log
advance ms=100000000000000
