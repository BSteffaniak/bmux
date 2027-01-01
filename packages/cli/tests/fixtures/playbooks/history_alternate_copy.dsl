@timeout 300000
@driver real-attach
@sandbox-config packages/cli/tests/fixtures/playbooks/history_boundary.toml
@viewport cols=80 rows=24
@shell sh
@env-mode clean
new-session
send-keys keys='printf "MAIN-CONTENT\\n\\e[?1049h\\e[2J\\e[HALTERNATE-%s" COPY\r'
wait-for pattern='ALTERNATE-COPY' timeout=60000
send-attach key='ctrl+a ['
wait-rendered contains='SCROLL' timeout=60000
assert-rendered contains='ALTERNATE-COPY'
send-attach key='g'
wait-rendered contains='ALTERNATE-COPY' timeout=60000
resize-viewport cols=60 rows=20
wait-rendered contains='ALTERNATE-COPY' timeout=60000
send-attach key='escape'
# The first key after a pane's size changed can get lost in Git for Windows' shells:
# here it is a space.
send-keys keys=' printf "\\e[?1049l"\r'
