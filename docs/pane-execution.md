# Pane processes

The `bmux.pane_runtime` plugin starts each pane's program directly on the pane's
terminal. There is no helper process per pane: a pane costs one process, the
program itself.

## Process lifetime

Each pane's program leads its own terminal session (Unix) or runs in its own
Job Object (Windows). bmux cleans up everything the program started in that
session:

- when the pane is closed or its program is stopped;
- when the bmux server shuts down, panics or aborts;
- on Windows, also when the server is killed outright: closing the Job Object
  ends every process in it.

If the server is killed outright on Unix (`SIGKILL`, out-of-memory), the kernel
hangs up every pane terminal at once, which ends ordinary programs and jobs.
Jobs that ignore the hangup (`nohup`, disowned jobs) keep running until the next
server for the same runtime starts; it sweeps the sessions recorded under
`<runtime_dir>/pane-sessions/` before starting any pane. Managed program
executions left unfinished by such a crash are marked as ended with their exit
status lost.

Processes that leave the pane's session on purpose (`setsid`) are never touched.

## What runs in a pane

The pane runtime keeps, for every pane, what runs in its terminal's foreground:
the pane's shell, a job (the command lines of the terminal's foreground process
group, its leader first), or unknown. `bmux.agents` names agents from it.

Nothing is polled per listing. The terminal's foreground group is asked for
(one `tcgetpgrp`) when the pane prints, at most every 100ms, and for every pane
once a second, which catches programs that run silently. A group that stays the
same is not read again until that once-a-second refresh, or until its leader
exits or runs another program: bmux watches the leader with kqueue on macOS
(exit and exec) and a pidfd on Linux (exit). A new group is read from the kernel
for that group alone: `proc_listpgrppids` and the arguments `ps` shows on macOS,
`/proc` on Linux. Other Unix systems read `ps`.

A pane whose terminal or group cannot be read is listed as unknown, never as
running nothing, so a loaded machine delays what bmux sees without ever ending a
job that still runs. Windows panes have no foreground group and are always
unknown.

## Configuration

```toml
[plugins.settings."bmux.pane_runtime".execution]
# Kill background and nohup jobs when a pane's shell exits normally (default).
# Set to false to leave them running after the shell exits, as tmux does.
sweep_on_exit = true
# How much of a managed program's output is kept: 65536 to 268435456 bytes
# (64 KiB to 256 MiB). The default is 64 MiB.
capture_limit_bytes = 67108864
```

`sweep_on_exit` only affects a normal exit of an ordinary pane's shell; managed
program executions always sweep. With `sweep_on_exit = false`, jobs left running
when the shell exits are handled by whether they still use the pane's terminal:

- Jobs that still hold the terminal stay attached to the pane. Their output is
  shown, and closing the pane (or server shutdown) cleans them up.
- Once the pane's terminal reaches end of file (no job holds it any more), the
  remaining jobs are released and keep running; closing the pane no longer
  affects them. On macOS the kernel can detach the terminal from the session
  as soon as its shell exits, so leftover jobs are often released right away.

## The output capture

A managed program execution (`bmux drive`, `bmux record`, `bmux recording
process`) keeps its output in a capture on disk. Reaching
`capture_limit_bytes` never stops the program: the capture drops its oldest
output, about an eighth of the limit at a time, and goes on with the newest. The
server's log warns at three quarters of the limit and at the first drop.

- Offsets count from the start of the program's output, dropped output included.
  `pane-runtime-capture-v1` returns what is held and the offset it starts at, so
  a reader sees a gap instead of joining what lies on both sides of it.
- A capture that dropped output is never complete: once the program has ended,
  its `capture_integrity` is `incomplete`, without an error.
- The capture also stores event framing, limited to four times
  `capture_limit_bytes`. A program that writes a few bytes at a time can reach
  that first.

A capture that cannot be written (a full disk, for example) still ends the
execution with an error.
