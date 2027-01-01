@driver real-attach
@timeout 300000
@viewport cols=120 rows=30
@shell sh
@sandbox-config packages/cli/tests/fixtures/playbooks/cluster_up_real_attach.toml
new-session name='bootstrap'
# The attachment runs `cluster-up` on its kept cluster instance: the command
# returns once the launch has started, and the launch reports its outcome
# through the attachment's action port (`cluster-report`). That it is launching
# is not waited for: the outcome can take its place before it was ever drawn.
send-attach key='alt+u'
wait-rendered contains='cluster up fleet: unreachable-member degraded' timeout=120000
# `cluster-pane-retry` takes the same path: it starts probing, then reports
# that the pane it was asked for does not exist.
send-attach key='alt+r'
wait-rendered contains='cluster pane retry failed' timeout=120000
