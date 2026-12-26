# The one program here that does not wait for the playbook.
@viewport cols=60 rows=12
@shell sh
new-session
start-program name=log time=real data.interval=20 data.count=5
# The fifth line; what is random in it comes from the seed on real time too.
wait-for pattern='job queued id=5660' timeout=60000
assert-program state=exited code=0
