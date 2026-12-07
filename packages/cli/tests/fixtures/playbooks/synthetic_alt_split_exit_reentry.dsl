@name synthetic-alt-split-exit-reentry
@timeout 300000
@viewport cols=120 rows=30
@shell sh

new-session
# The command ends by reading the terminal, so no prompt moves the cursor
# before it is checked.
send-keys keys="set +m; for i in 1 2 3 4 5 6; do echo PRE_PROMPT_$i; done\r"
wait-for pattern='PRE_PROMPT_6' timeout=60000
send-keys keys="printf '\\e[12;34H'; printf '\\e[?1049h\\e[2J\\e[HSEQ_TUI'; printf '\\e[?10'; sleep 0.02; printf '49l'; printf '\\e7\\e[1;1H%s%s\\e8' ALT_ RESTORED; read _\r"
wait-for pattern='ALT_RESTORED' timeout=60000
screen
assert-cursor row=11 col=33
