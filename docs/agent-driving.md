# Driving Terminal Programs (for Agents)

`bmux drive` lets a coding agent (or a script) use a terminal program the way a
person tests one by hand: start it, press keys, type, click, resize, and read
what it shows after every action. It is built for the feedback loop agents need
when they write or fix TUIs, interactive CLIs, REPLs and shells.

Agents commonly do this with `tmux send-keys`, `sleep` and `tmux capture-pane`.
That loop guesses at timing, sees only plain text, and cannot tell a program
that is done from one still working or one that crashed. `bmux drive` replaces
each guess with something bmux knows because it is the terminal:

| Agents need to know                    | tmux loop          | `bmux drive`                                                                               |
| -------------------------------------- | ------------------ | ------------------------------------------------------------------------------------------ |
| When the program has finished reacting | `sleep N` and hope | Waits until no output and no CPU use in the program's foreground process group, or exit    |
| Whether it is waiting for input        | Unknown            | Says when it is quiet but sleeping on a timer, a pipe or the network                       |
| What changed                           | Diff it yourself   | Changed rows marked `*`, restyled rows (a moved selection) marked `~`                      |
| What is selected or highlighted        | Lost (plain text)  | Styled spans: inverse, backgrounds, colors, bold, listed by position                       |
| Terminal modes                         | Unknown            | Alternate screen, mouse reporting, keyboard mode, cursor visibility, title                 |
| Whether it exited, and how             | Check separately   | Every report says `EXITED` with exit code or signal                                        |
| Whether it broke the terminal          | Invisible          | Protocol lint: modes left on at exit, unended synchronized updates, flicker, invalid UTF-8 |
| What scrolled away                     | `capture-pane -S`  | `look --history N`, logical lines of the terminal's scrollback                             |
| Colors and layout                      | No                 | `screenshot` writes a PNG                                                                  |
| A regression test of what was tried    | Write one by hand  | Every action is recorded as a replayable script, runnable at several sizes                 |

## Quick start

```bmux-cli
bmux drive start --size 100x30 -- htop
bmux drive press Down Down
bmux drive press F10
bmux drive stop
```

Each command prints a report such as:

```text
[menu] press k k -> settled after 262ms | wrote 344 B in 2 writes, 2 full clears
screen 50x14 | cursor row 9 col 1 (hidden) | alternate screen | mouse press-release
~ 4|  Save file
~ 6|  Quit
styled (differs from default):
  row 4 col 1-22: "Save file" [inverse]
```

Rows and columns are numbered from 1, and `click ROW COL` uses the same
numbers. With a single session running, no session name is needed; otherwise
pass `-s NAME`.

## How it works

`bmux drive start` creates a private bmux server for the session (under
`$TMPDIR/bmux-drive-$UID`, or `BMUX_DRIVE_HOME`) and launches the program as
that server's pane program with your exact environment, current directory and
`TERM=xterm-256color`. Sessions persist between commands: each `bmux drive`
invocation is a short client call, so agents can use it from any shell tool.

Input goes to the program the way a terminal would send it. Each key of a
`press` is a separate write with a short settle between keys (as typed), encoded
for the modes the program has set by then: its cursor-key and keypad modes, and
the kitty keyboard flags it pushed. A program that asked for releases gets one
after each key; typed text follows the same flags. Characters are typed on a US
keyboard. Modifier keys are not reported on their own.

A program that did not ask for the kitty protocol reads the same byte for some
keys: `S-Enter` and `Enter`, `C-i` and `Tab`. The key is sent, as a terminal
would, and a note says what it arrives as. The report's `keyboard` part, and
`modes` in JSON, show what the program enabled.

Mouse events use the encoding the program enabled, and paste uses bracketed
paste when the program asked for it. A click on a program that never enabled
mouse reporting, or a `hover` on one that did not ask for all motion, is not
sent, and the report says so.

After input, `bmux drive` waits until the program **settles**: no output and,
on Linux and macOS, no CPU use by any process in the terminal's foreground
process group, and none of them runnable, for 200 ms (`--settle-ms`), or exit.
A program a busy machine has not yet scheduled is still runnable, so it is not
mistaken for idle. A build that prints nothing while it
compiles is still busy; a program blocked reading its terminal is idle as soon
as it stops drawing. When the program is quiet but blocked on a timer, a pipe,
the network or a file lock, the report says it is not waiting for input.

The screen, cursor and modes come from the pane runtime's own terminal state;
`look --history` reads that terminal's scrollback (up to 100,000 lines). Protocol
lint reads the ordered capture of the program's output. Its state is kept with
the session, so each command reads and checks only what the program wrote since
the last one, however long the session runs.

### When a session ends

`stop` ends the program and the session's server and removes its directory. It
knows both processes by number and start time, so it does not take another
process that got the number later for one of them. A server that does not answer
is asked to end with SIGTERM and killed 10 seconds later. What outlives its
terminal is killed too: the program, and what it started in its terminal
session. The recorded script is read from disk, so it is reported even then; the
exit status, last screen and lint of the program are not known. When a process
cannot be ended, `stop` exits with 1, names it, and keeps the directory.

A server that ends as asked ends the program with all it started. When it ends as
asked but its cleanup fails, something the program started may be left running
unreported. Only when it did not end as asked, and the program itself has ended,
does `stop` look for what the program left (`nohup worker &` in a shell) by the
number of its terminal session alone.
Processes older than the program are another session's, and are left alone. On
macOS start times come from a clock that can be set back, so there `stop` fails
instead and names the process. One case remains in which it can end processes
that are not the session's: the server did not end as asked, the program and all
it started have ended, their number went to a new session, and that one's leader
has ended too.

Sessions persist until stopped, unless `start` got `--owner-pid PID` (end with
that process) or `--idle-limit SECS` (end when no drive command used the session
for that long, whether or not the program is busy). `list` marks a session
`DEAD` when its server has ended without `stop`: after an idle limit, a crash or
a restart of the machine. `stop` then prints its script and removes it.

### The capture limit

The capture keeps the newest output, 64 MiB unless `start --capture-limit SIZE`
(64KiB to 256MiB) or `capture_limit_bytes` in your configuration (see
[Pane execution](pane-execution.md#the-output-capture)) says otherwise. A report
warns once the capture is past three quarters of it. Past the limit, the oldest
output is dropped and the program goes on. Output that was already linted loses
nothing; when output is dropped before any command read it, the lint says so
(`truncated` in JSON) instead of claiming to have checked everything.

The `drive` command belongs to the `bmux.playbook` plugin and uses the pane
runtime's typed execution, presentation and state services; nothing about it is
special-cased in core.

## Commands

| Command                                                                                                                   | What it does                                                                                                                                                                                              |
| ------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `start [--size COLSxROWS] [--cwd DIR] [--env K=V] [--name N] -- PROGRAM ARGS...`                                          | Start a program and show its first settled screen; `--capture-limit SIZE` sets how much output is kept; `--idle-limit SECS` ends a forgotten session                                                      |
| `press KEY...`                                                                                                            | Keys: `Enter Esc Tab S-Tab Backspace Space Up Down Left Right Home End PgUp PgDn Insert Delete F1`-`F12`, `KP0`-`KP9` and `KPEnter` of the keypad, characters, `C-x`, `M-x`, `S-x`, repeats like `Down*5` |
| `type TEXT [--enter]`                                                                                                     | Type text; real newlines are Enter                                                                                                                                                                        |
| `paste TEXT`                                                                                                              | Paste, bracketed when the program enabled it                                                                                                                                                              |
| `click ROW COL [--button right] [--double]`                                                                               | Click a cell. All mouse commands take `--ctrl`, `--alt` and `--shift`                                                                                                                                     |
| `hover ROW COL`                                                                                                           | Move the mouse over a cell without a button                                                                                                                                                               |
| `scroll up\|down [N] [--at ROW COL]`                                                                                      | Mouse wheel                                                                                                                                                                                               |
| `drag R1 C1 R2 C2`                                                                                                        | Drag with the left button                                                                                                                                                                                 |
| `resize COLSxROWS`                                                                                                        | Resize (SIGWINCH)                                                                                                                                                                                         |
| `look [--history [N]]`                                                                                                    | Show the screen, or the last N lines of output including scrolled-off ones                                                                                                                                |
| `wait --text RE \| --gone RE \| --idle \| --exit \| --change [--timeout SECS]`                                            | Wait for an outcome; fails with the screen when it never comes                                                                                                                                            |
| `expect --text S \| --no-text S \| --cursor R C \| --running \| --exited \| --exit-code N \| --styled TEXT --style STYLE` | Check now; exits 1 with the reason on failure                                                                                                                                                             |
| `screenshot [PATH]`                                                                                                       | PNG of the terminal                                                                                                                                                                                       |
| `lint`                                                                                                                    | Terminal protocol problems (see below)                                                                                                                                                                    |
| `stop [--grace SECS]`                                                                                                     | Stop the program and session; prints exit status, final screen, lint and script; also ends one whose server hangs or has died                                                                             |
| `list`                                                                                                                    | Sessions; those whose server has ended are marked `DEAD`                                                                                                                                                  |
| `script [-o FILE]`                                                                                                        | The session's actions as a replayable script                                                                                                                                                              |
| `run FILE [--size 80x24,40x12]`                                                                                           | Replay a script, once per size; exits 1 if any run fails                                                                                                                                                  |
| `watch`                                                                                                                   | Mirror a session read-only in your own terminal                                                                                                                                                           |
| `mcp`                                                                                                                     | Serve the same tools over the Model Context Protocol                                                                                                                                                      |
| `guide`                                                                                                                   | Print the agent guide (usable as a skill or `AGENTS.md` section)                                                                                                                                          |

Every command accepts `--json`, `--changes` (only changed rows), `--no-screen`
(summary only), `--styles` (every styled span) and `--settle-ms MS`. Exit codes
are 0 for success, 1 for a failed check (`expect`, `wait`, `run`) and 2 for an
error.

## Protocol lint

`lint`, `stop`, and every action (for new problems) report what the program did
to the terminal:

- **Left on at exit** (errors): alternate screen, mouse reporting, bracketed
  paste, focus reporting, hidden cursor, application cursor keys or keypad,
  kitty keyboard flags, a scrolling region, text attributes. These break the
  user's shell after the program exits. They are checked once the program has
  exited, so quit it with its own keys before `stop` to test the normal exit
  path; `stop` on a running program tests the signal path instead.
- **Synchronized update never ended** (error): `CSI ?2026h` without the
  matching `l` freezes real terminals.
- **Flicker** (warning): repeated whole-screen clears without synchronized
  updates.
- **Invalid UTF-8** (warning), with the first offending bytes.
- **Full terminal resets** (warning), clipboard reads and bells (info).
- **Terminal queries sent**, such as DA1, cursor position, colors, XTVERSION,
  DECRQM and XTGETTCAP: worth knowing when a program hangs at startup on a
  terminal that does not answer.

## Scripts and size matrices

Every action is appended to the session's script, along with every passing
`wait --text` and `expect`. Save it with `bmux drive script -o
tests/menu.drive`:

```text
start --size 50x14 -- ./menu.py
press j j
expect --styled Settings --style inverse
click 6 5
expect --styled Quit --style inverse
press k k Enter
expect --text 'chose: Save file'
```

`bmux drive run tests/menu.drive --size 80x24,40x12,200x60` replays it at each
size. Each run reports pass or fail, the failing line with the screen at that
moment, and the lint findings, so layout bugs at small or large sizes show up
as test failures.

## MCP

```sh
claude mcp add bmux-drive -- bmux drive mcp
```

The server offers `start`, `type`, `press`, `paste`, `click`, `hover`, `scroll`, `drag`,
`resize`, `look`, `wait`, `expect`, `screenshot` (returned as an image), `lint`,
`stop`, `list`, `script` and `run_script`. Tool calls build the same command
lines as the CLI and share its sessions, so a session started over MCP can be
inspected with the CLI and the other way round.

## Limits

- CPU-based settling works on Linux (`/proc`) and macOS (`proc_pidinfo`).
  Wait classification (timer, pipe, network, file lock) needs Linux's wait
  channels. Elsewhere, settling relies on output alone; use `wait --text` for
  programs that work silently.
- Programs that animate (spinners, clocks) never settle; actions report them as
  still busy after their timeout (`--timeout`). Wait for the text you expect
  instead.
- Do not attach to a drive session with `bmux attach`. A regular client resizes
  the pane outside the execution's control path, which ends the execution. Use
  `bmux drive watch`.
- Every `bmux` plugin command snapshots and hashes the bmux executable at
  startup. With multi-gigabyte debug builds this costs seconds per command;
  release builds take a fraction of a second. The MCP server pays it once.
