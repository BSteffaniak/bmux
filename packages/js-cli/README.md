# bmux_js_cli

The command line of `bmux js`, a script runner on bmux's own JavaScript engine.
It runs TypeScript too, whose types it erases and does not check. bmux has it
from the plugin [`bmux.js`](../../plugins/js-plugin/README.md); `bmux-js` is the
same as a program of its own. It needs no server, configuration or terminal.

```sh
bmux js FILE [ARGS…]        # or: bmux js run FILE [ARGS…]
bmux js -e CODE [ARGS…]     # run code
bmux js -p CODE [ARGS…]     # run code and print its value
bmux js -  [ARGS…]          # run standard input
bmux js                     # a prompt; without a terminal, standard input
```

What scripts can use is described in [`bmux_js_host`](../js-host/README.md), as
is how TypeScript and imports are read. Code for `-e` and `-p`, standard input
and the prompt may be TypeScript as well.

## The prompt

Each input runs when Enter finds it whole; otherwise Enter starts another line.
Inputs share their variables, and may declare them again. `await` works outside
functions, and `_` is the last value. Timers run while you type.

| Key                          |                                                |
| ---------------------------- | ---------------------------------------------- |
| Enter                        | run the input, or go on in another line        |
| Alt-Enter                    | go on in another line                          |
| Up, Down, Ctrl-P, Ctrl-N     | earlier inputs                                 |
| Ctrl-A, Ctrl-E, Alt-B, Alt-F | start and end of the line, word by word        |
| Ctrl-U, Ctrl-K, Ctrl-W       | delete to the start or end of the line, a word |
| Ctrl-Z, Ctrl-Y               | undo, redo                                     |
| Ctrl-C                       | stop what runs, or drop what is typed          |
| Ctrl-L                       | clear the screen                               |
| Ctrl-D, `.exit`              | leave (Ctrl-D in text deletes a character)     |

Inputs are kept in `bmux/js_history` under `$XDG_STATE_HOME` (`~/.local/state`),
which only you can read; one that starts with a space is not kept.
`BMUX_JS_HISTORY` names another file, or none when it is empty.

Values are shown with control characters escaped, so a value cannot change the
terminal. What a script prints with `console.log` goes out as it is.

`tests/drive/` holds sessions to replay with a build that has `bmux drive` and
with `bmux-js` in `PATH`:

```sh
bmux drive run packages/js-cli/tests/drive/prompt.drive
```

## Access

A script may reach whatever you may, and so may every package it loads: your
files, the network, and the environment variables, which often hold passwords
and keys. `--permission` closes that, and other options open parts of it again:

| Option                  | Opens                                                           |
| ----------------------- | --------------------------------------------------------------- |
| `--allow-fs-read=PATH`  | reading a file, or a directory and all in it; `*` is everything |
| `--allow-fs-write=PATH` | changing, creating and deleting the same                        |
| `--allow-net`           | the network                                                     |
| `--allow-child-process` | running programs, and acting on other processes                 |

```sh
bmux js --permission --allow-fs-read=. script.js
```

The first two can be repeated. An error for something that is closed names the
option that opens it. The script's own file is always open, but the modules it
loads are not. To restrict every run, say so in `bmux.toml`:

```toml
[plugins.settings."bmux.js"]
access = "restricted" # "open" is the default
allow_fs_read = ["~/projects"]
allow_fs_write = []
allow_net = false
allow_child_process = false
```

Paths there are absolute or start with `~`. Options then add to the settings; no
option turns them off. If a setting is unknown or wrong, no script runs. The
program `bmux-js` has the options only.

**`process.env` stays visible in a restricted run**, and it is no sandbox
against
flaws in the engine: see [what is restricted](../js-host/README.md#access).

## Limits and exit codes

| Option                 | Bounds                                      |
| ---------------------- | ------------------------------------------- |
| `--max-heap MB`        | memory (1024 MB by default, 0 for no bound) |
| `--time-limit SECONDS` | the whole run, waiting included             |
| `--turn-limit SECONDS` | running without returning to the event loop |

At the prompt they bound each input. Options go before the file: everything
after it belongs to the script.

| Exit code |                                                                                                   |
| --------- | ------------------------------------------------------------------------------------------------- |
| 0         | the script ran to its end, unless it set `process.exitCode` or called `process.exit`              |
| 1         | an uncaught exception, an unhandled rejection, a syntax error, a missing file or the memory bound |
| 2         | wrong arguments                                                                                   |
| 13        | the main module awaits something that never happens                                               |
| 124       | a time limit                                                                                      |
| 141       | the reader of standard output is gone                                                             |

Reports go to standard error, with the stack trace.

`run_from` is the whole program for a process of its own. One that has an async
runtime and signal handling already uses `run_with` and says when Ctrl-C was
pressed.
