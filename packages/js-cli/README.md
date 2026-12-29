# bmux_js_cli

The command line of `bmux js`, a script runner on bmux's own JavaScript engine.
It runs TypeScript and JSX too. Types are erased, not checked. bmux has it
from the plugin [`bmux.js`](../../plugins/js-plugin/README.md); `bmux-js` is the
same as a program of its own. It needs no server, configuration or terminal.

```sh
bmux js FILE [ARGS…]        # or: bmux js run FILE [ARGS…]
bmux js -e CODE [ARGS…]     # run code
bmux js -p CODE [ARGS…]     # run code and print its value
bmux js -  [ARGS…]          # run standard input
bmux js                     # a prompt; without a terminal, standard input
bmux js install             # install the npm packages of package-lock.json
```

What scripts can use is described in [`bmux_js_host`](../js-host/README.md), as
is how TypeScript and imports are read. Code for `-e` and `-p`, standard input
and the prompt may be TypeScript as well.

## Test runners

`bmux js` does not run the scripts of a `package.json`: `bmux js run test` looks for a file `test`.
Name the program instead, as in `bmux js node_modules/.bin/jest`.

- jest 29 works, with its workers, coverage, snapshots and the environment `jsdom`. Stacks name
  functions as this engine does, without the class (`toEqual`, not `Object.toEqual`).
- jest 30 does not start as npm installs it: it finds modules with `unrs-resolver`, a native module
  (`.node`), and these cannot be loaded. With a stand-in for that package, written for the test, our
  test files gave the results that they give in Node; this was only tried without workers (`-i`).
- mocha works. Its stacks show the whole path of a file where a function has no name.
- vitest 5 does not start: it bundles with `rolldown`, a native module as well.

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

## Installing packages

`bmux js install` makes the `node_modules` that the `package-lock.json` (or
`npm-shrinkwrap.json`) here describes, as `npm ci --ignore-scripts` does. It
does not choose versions: without a lock file, or if `package.json` asks for
something else, it stops, and `npm install` makes a new one. (A script that is
called `install` runs with `bmux js run install`.)

| Option                 | Does                                                               |
| ---------------------- | ------------------------------------------------------------------ |
| `--allow-scripts=NAME` | runs the install scripts of a package; can be repeated             |
| `--ignore-scripts`     | runs none, whatever your `bmux.toml` allows                        |
| `--omit=KIND`          | leaves out `dev`, `optional` or `peer` packages; can be repeated   |
| `--allow-sha1`         | takes packages whose entry has only a SHA-1 hash                   |
| `--replace`            | replaces a `node_modules` that has packages of unknown origin      |
| `--raise-limits`       | allows ten times the usual 256 MB, 1 GB unpacked and 100,000 files |

- **Install scripts do not run** unless you allow it for a package. The output
  names those that have some. See [Install scripts](#install-scripts).
- Every archive has to have the SHA-512 hash of the lock file. SHA-1 can be
  forged; to take it always, set `install_allow_sha1 = true` in
  `[plugins.settings."bmux.js"]` of `bmux.toml`.
- Registries come from the project's `.npmrc` and yours, tokens only from yours
  (`~/.npmrc`). They are sent to the host, port and path they stand for there,
  whatever the project says. A project's `.npmrc` may not use `${NAME}`.
- Packages from git, from files and from addresses without https are refused,
  unless your own `~/.npmrc` names that registry with `http:`. So are workspaces
  that need a `node_modules` of their own.
- Workspaces become links. On Windows, making one needs developer mode or
  administrator rights.
- Commands whose file is a link out of the project or package are left out.
- The new directory replaces the old one when it is complete. An install that
  breaks off changes nothing, or the next one finishes or undoes it.
- If `node_modules` has packages that neither npm nor this command put there, it
  stops. With `--replace` the old directory stays as `node_modules.old`. Names
  with a dot, such as `.cache`, move to the new one. **What you changed by hand
  inside of an installed package is lost**, as with `npm ci`.
- `access = "restricted"` limits scripts, not this command. No script can start
  it unless it may run programs.

A hostile package is still hostile once a script loads it: it can do what the
script can. See [Access](#access).

### Install scripts

Some packages fetch or build a program when they are installed. A script that
does so may do whatever you may, reading `~/.npmrc` included, so allow it only
for packages that you trust:

- `bmux js install --allow-scripts=esbuild` for this run and the version in the
  lock file. If there are several, say which: `esbuild@0.25.0`.
- For all your projects, in your own `bmux.toml`:

  ```toml
  [plugins.settings."bmux.js"]
  install_allow_scripts = ["esbuild@0.25.0"]
  ```

A project cannot allow anything. If its `package.json` has `allowScripts`, the
output only says so.

**What you allow** is the package of that name and version and everything its
`package.json` leads to, in the versions of the lock file. All of it has to come
from the registry in your `~/.npmrc`, or npm's, at the usual address
(`NAME/-/NAME-VERSION.tgz`); if a part comes from elsewhere, nothing is
installed. Registries with other addresses, such as GitHub's, do not work here.
Three things are not covered:

- A script that loads something its `package.json` does not name, such as a
  helper it can do without, finds what the project put into a folder above.
- Some helpers, such as `prebuild-install`, read settings from files in the
  folders above. With these a project can choose where a program comes from.
- Packages inside of another one's archive cannot be allowed themselves.

**How they run:**

- With your `node` from `PATH`, never with `bmux js`, and with `node-gyp` from
  `PATH` or from the npm beside that Node. Without them nothing is installed.
- After `node_modules` is in place, one at a time: `preinstall` of all, then
  `install`, then `postinstall`. They run at each install.
- Without input and terminal. What they print is shown with the package's name;
  control characters are replaced, so there are no colours.
- With your environment, but without `npm_*` variables of your own and without
  those that `~/.npmrc` uses as `${NAME}`. `PATH` begins with the commands of the
  package and of what it needs directly; `node_modules/.bin` is not in it.
- If one fails, or at Ctrl-C, `node_modules` is as it was before. A script has 5
  seconds to end then; a second Ctrl-C ends it at once. If the package is
  optional, only it is removed. What scripts did elsewhere stays.
- The project's own scripts, such as `postinstall` and `prepare`, do not run.

`bmux js` cannot load native add-ons, so what is built this way is for Node, or
a
program that is started.

## Access

A script may reach whatever you may, and so may every package it loads: your
files, the network, and the environment variables, which often hold passwords
and keys. `--permission` closes that, and other options open parts of it again:

| Option                  | Opens                                                           |
| ----------------------- | --------------------------------------------------------------- |
| `--allow-fs-read=PATH`  | reading a file, or a directory and all in it; `*` is everything |
| `--allow-fs-write=PATH` | changing, creating and deleting the same                        |
| `--allow-net`           | the network                                                     |
| `--allow-listen=PORT`   | being a server on that port; without `=PORT`, on any            |
| `--allow-child-process` | running programs, and acting on other processes                 |

```sh
bmux js --permission --allow-fs-read=. script.js
```

**`--allow-child-process` opens everything**, in a roundabout way: a program
that is
started is not restricted, not even if it is `bmux js` again.

The first two and `--allow-listen=PORT` can be repeated. A port is then open
on every address, and port 0, which is any that is free, needs
`--allow-listen` alone. Neither that nor `--allow-net` opens the other. An
error for something that is closed names the option that opens it. The
script's own file is always open, but the modules it loads are not. To
restrict every run, say so in `bmux.toml`:

```toml
[plugins.settings."bmux.js"]
access = "restricted" # "open" is the default
allow_fs_read = ["~/projects"]
allow_fs_write = []
allow_net = false
allow_listen = false # or true, or a list: [3000, 8443]
allow_child_process = false
install_allow_sha1 = false # see "Installing packages"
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
| 130       | Ctrl-C while packages were installed                                                              |
| 141       | the reader of standard output is gone                                                             |

Reports go to standard error, with the stack trace.

`run_from` is the whole program for a process of its own. One that has an async
runtime and signal handling already uses `run_with` and says when Ctrl-C was
pressed.
