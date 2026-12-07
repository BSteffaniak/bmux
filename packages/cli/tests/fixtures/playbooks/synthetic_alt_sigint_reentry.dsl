@name synthetic-alt-sigint-reentry
@timeout 300000
@viewport cols=120 rows=30
@shell sh

new-session
send-keys keys="for i in 1 2 3 4 5 6; do echo PRE_PROMPT_$i; done\r"
wait-for pattern='PRE_PROMPT_6' timeout=60000
# The trap leaves the alternate screen with DECRST 1049 split across writes, then
# stamps REENTRY_DONE in the corner between DECSC/DECRC (the cursor stays where the
# restore put it). The marker is built with %s so the echoed command never matches.
send-keys keys="state=1; trap 'state=0; printf \"\\e[?10\"; sleep 0.02; printf \"49l\"; printf \"\\e7\\e[1;1HREENTRY_%s\\e8\" DONE' INT; printf '\\e[12;34H'; printf '\\e[?1049h\\e[2J\\e[HSEQ_TUI'; sleep 0.6; kill -INT $$; while [ $state -eq 1 ]; do sleep 1; done; sleep 6\r"
wait-for pattern='REENTRY_DONE' timeout=60000
screen
assert-cursor row=11 col=33
