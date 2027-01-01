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
bmux js --watch FILE        # run a file again whenever one changes that it loads
bmux js                     # a prompt; without a terminal, standard input
bmux js run                 # list the scripts of package.json
bmux js run NAME [ARGS…]    # run one of them, with bmux js as its `node`
bmux js install             # install the npm packages of package-lock.json
```

What scripts can use is described in [`bmux_js_host`](../js-host/README.md), as
is how TypeScript and imports are read. Code for `-e` and `-p`, standard input
and the prompt may be TypeScript as well.

## Test runners

`bmux js run test` runs the script `test` of the `package.json`; a runner can be named, too, as in
`bmux js node_modules/.bin/jest`.

- Node's own, `node:test`, works, in files that are run by themselves and with `node --test` in a
  script. What it cannot do is [below](#node---test).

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
| Tab                          | complete a name, or show those it can be       |
| Up, Down, Ctrl-P, Ctrl-N     | earlier inputs                                 |
| Ctrl-R                       | search them; again for the one before          |
| Ctrl-G                       | leave the search, with what was typed before   |
| Ctrl-A, Ctrl-E, Alt-B, Alt-F | start and end of the line, word by word        |
| Ctrl-U, Ctrl-K, Ctrl-W       | delete to the start or end of the line, a word |
| Ctrl-Z, Ctrl-Y               | undo, redo                                     |
| Ctrl-C                       | stop what runs, or drop what is typed          |
| Ctrl-L                       | clear the screen                               |
| Ctrl-D, `.exit`              | leave (Ctrl-D in text deletes a character)     |

Tab knows variables, and after a dot the properties of what is before it, if that
is a name or names with dots between them. It runs nothing of a script for that, so
it does not look into what a getter would return, nor into a `Proxy`, and it says
nothing after a call or an index. Names that cannot stand after a dot are not shown.

Values have colours in a terminal, as with `console.log`; `NO_COLOR=1` or
`TERM=dumb` turns them off.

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

## Scripts of package.json

`bmux js run NAME` runs a script of the nearest `package.json`, as `npm run`
does: with `preNAME` and `postNAME`, in the directory of that file, with the
commands of `node_modules/.bin` in `PATH`, and with the `npm_*` variables of the
package. It ends as the script ends, by its exit code or signal. Options go
before the name. What follows is for the script; as with npm, the first `--`
there is dropped.

A script goes before a file of the same name. A name with a directory
(`./NAME`), or one that ends as script files do (`NAME.js`), is the file if there
is one.

Packages that `workspaces` of a `package.json` lists run scripts, too, with the
options of npm:

- `bmux js run -w NAME SCRIPT` (`--workspace`) runs it in that workspace. NAME is
  its name, its directory, or one that several are in. The option can be repeated.
- `--workspaces` (`-ws`) runs it in all, one after the other in the order of the list. In
  the directory of a workspace, it is only that one.
- `--include-workspace-root` adds the package with the list to either.
- `--if-present` makes it no error if there is no such script.

If a script fails, the next workspace still gets its turn, and the exit code is
that of the last that failed. Of patterns, the list may have `*`, `**`, `?`,
`{a,b}` and a `!` at the start.

**In these scripts `node` is `bmux js`**, also for commands that start with
`#!/usr/bin/env node`, for the programs they start, and if Node is installed. For
that a link called `node` is first in `PATH`. It is in bmux's data directory
(`js/names`), where only you can write; if that is not so, nothing runs.
`bmux js run --installed-node NAME` uses the installed Node instead. With
`run_installed_node = true` in the [settings](#access) that is the default, and
`--no-installed-node` goes back to `bmux js` for one run.

This `node` takes Node's options and `NODE_OPTIONS`:

- `-e`, `-p`, `-r`, `--import`, `--env-file`, `--no-warnings` and `--permission`
  work. `--max-old-space-size` raises the bound for memory above 1024 MB.
- `--conditions` (`-C`) lets more conditions hold in the `exports` and `imports` of packages, also in
  threads, tests and programs started with `fork`. `bmux js` has it, too.
- `--experimental-vm-modules` gives `vm` its classes for modules, also in threads.
- Those that change nothing here are accepted, as `--pending-deprecation`.
- Those that ask for something that is not there end it with exit code 9:
  `--inspect`, `--check`, `--loader`, `--expose-gc` and profiles.

### `node --watch`

`bmux js --watch FILE`, `--watch-path` and `--watch-preserve-output` do the same without `node`.
The other options and the settings hold for the program each time it runs, as if it was started by
itself; it needs no permission more.

`bmux js run --watch NAME` runs a script of `package.json` again when a file changes that one of its
programs loaded. All that the script started ends before that, as with Ctrl-C.

- **Only `bmux js` tells which files it loads**: `node` in the script and what that starts. Files of
  other programs, such as a compiler or a shell, are not noticed; nor are those that a script only
  reads, or `package.json` itself. `--watch-path PATH` names files or directories instead.
- With the installed Node there is only `--watch-path`.
- A `node --watch FILE` in the script sees to its files itself.
- What the script leaves running in the background ends before the next run, too. What takes longer
  than 5 seconds after the script itself ended is killed.
- On Windows, a script is a job of the system. Nothing in it can be asked to end there, so all of it is
  ended at once, also when `bmux js` itself is killed. After Ctrl-C, which all of it hears, it has 5
  seconds to end by itself.

It runs a program again when a file changes that the program loaded, also one that a worker loaded
or a file of `--env-file`. `--watch-path PATH` watches a file or all in a directory instead, and
can be given several times. `--watch-kill-signal`, `--watch-preserve-output` and
`--test --watch`, which runs the files of tests again that a change concerns, work as well.

- After a run that failed, the files of the last one that worked count, too: Node does not notice
  when a file that was missing comes back. Nor does it always notice a file that an editor replaces.
- `--test --watch` says "Restarted at" only when tests run. Node says it for every change.
- `--watch` is not there with `--test-isolation=none`.

### `node --test`

It finds, runs and reports tests as Node 24.18 does, each file in a process of its own, with
`--test-name-pattern`, `--test-skip-pattern`, `--test-only`, `--test-concurrency`,
`--test-timeout`, `--test-isolation`, `--test-shard`, `--test-global-setup`,
`--test-force-exit`, `--test-update-snapshots`, and `--test-reporter` with `spec` (which is the
default), `tap`, `dot`, `junit`, `lcov` or a module, also several with
`--test-reporter-destination`. `--experimental-test-coverage` tells which lines, branches and
functions ran, also with `--test-coverage-include`, `--test-coverage-exclude`,
`--test-coverage-lines`, `--test-coverage-branches` and `--test-coverage-functions`. The counts
of `NODE_V8_COVERAGE=DIRECTORY` are for `c8` and other tools.

- With `--enable-source-maps` coverage is about the sources of files that have a source map, as in
  Node, and each source of a file made of several counts (Node misses some). Where there is no
  source or the map cannot be read, it is about the file itself; Node gives no coverage at all then,
  or leaves the file out. Node takes some places at the start of a line for the line before. That of
  TypeScript and JSX is about the source by itself. A file that was loaded under several names (`a.js?1`) counts
  as one, where Node takes the first. `run({ coverage: true })` leaves out what ran before it. A
  restricted run has to be allowed to read and write the directory of `NODE_V8_COVERAGE`, or, without
  that, the temporary one; if not, it does not begin.
- There is no `--test-randomize` or `--test-rerun-failures`. They end with an error that says so.
- `mock.module()` is only there with `--experimental-test-module-mocks`, as in Node, but there
  are no warnings that it is experimental and that `defaultExport` and `namedExports` are old.
  Exports of a mocked ES module may have names that are no identifiers, and a specifier with a
  `?` is mocked as well.
- If a hook `after` of the file itself fails, the exit code is 1. In Node it is 0 when the file is
  run without `--test`.
- What a file told before it called `process.exit()` is reported; Node loses some of it.

**An installed npm, npx, yarn, pnpm or corepack runs with the installed Node**,
as do install scripts that it starts, so that it installs the same as ever. If
only Node is missing, `bmux js` runs them as far as it can. Scripts that npm runs
for the project still get `bmux js`. yarn puts the Node that it runs with before
all others, so its scripts get that.

**If npm, npx, yarn or pnpm is not installed**, scripts that call it still find
one, last in `PATH`. It is `bmux js`, too, and does this:

| Called                                                 | Does                                          |
| ------------------------------------------------------ | --------------------------------------------- |
| `npm run NAME`, `npm test`, `start`, `stop`, `restart` | runs the script, as `bmux js run NAME`        |
| `yarn NAME`, `pnpm NAME`, both with `run`              | the same; also a command, as the next         |
| `npx NAME`, `npm exec NAME`, `yarn exec`, `pnpm exec`  | runs a command that is in `node_modules/.bin` |
| `-w NAME` and `--workspaces` of `npm`                  | runs it in workspaces, as above               |
| `yarn workspace NAME`, `yarn workspaces run`           | the same; it ends with the first that fails   |
| `pnpm -r`, `pnpm --filter NAME`, `pnpm -w`             | the same for those in `pnpm-workspace.yaml`   |
| `npm ci`, `npm install` without packages               | `bmux js install`, if there is a lock file    |

Of the options there are `--silent`, `--if-present`, those of `npx` that say
whether to ask, and for `npm ci` `--omit=KIND` and `--ignore-scripts`. All else,
such as `npm publish`, `npm audit` or a command that is not there, ends with exit
code 1 and a line that says what is missing. Options for a script have to follow
`--` with npm; without it, npm would drop them.

With `pnpm -r` a package comes after those that it depends on, and packages
without the script are left out. One runs after the other, so a script that never
ends keeps the rest from starting; `--parallel` is refused. So are filters that are
more than a name, such as `./packages/*` or `NAME...`, and `yarn workspaces
foreach`.

- `--permission`, its `--allow-…` options and the limits do not go with a script:
  it runs in a shell, which would not keep to them. The settings of `bmux.toml`
  hold for `node` in scripts, too. With `access = "restricted"`, scripts run only
  if `allow_child_process = true`.
- On Windows the link is a hard link, or a copy if bmux is on another volume.
- If bmux is replaced while a script runs, `node` is the new one from then on. If
  the old one is deleted and the new one is elsewhere, as with Nix after a
  garbage collection, `node` is the installed Node for the rest of that run, or
  is not found. On Windows it stays the old one.

What differs from npm: settings in `.npmrc`, such as `script-shell`, are not
read, and `npm_config_*` variables are not set but for `npm_config_user_agent`.
There are no scripts `env`, `restart` and `start` without an entry. Further
arguments arrive as they are; with npm the shell still expands `{a,b}`.
`npm_execpath` is `bmux js`, which tools that start other scripts then use. A
`--workspace` that means nothing is an error, also next to one that does.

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
| `--allow-worker`        | running other scripts on threads, which may do what it may      |

```sh
bmux js --permission --allow-fs-read=. script.js
```

**`--allow-child-process` opens everything**, in a roundabout way: a program that
is started is not restricted. Only `bmux js` and Node are, as the script that starts
them is, unless that says otherwise. For that `bmux js` looks for `--permission` in
`NODE_OPTIONS`, and for nothing else there.

The first two and `--allow-listen=PORT` can be repeated. A port is then open
on every address, and port 0, which is any that is free, needs
`--allow-listen` alone. Neither that nor `--allow-net` opens the other. A script
that only sends datagrams needs `--allow-net` alone, and hears only answers. A socket
with a path, such as Docker's, needs `--allow-net` and reading and writing that
path; to serve at one needs `--allow-listen` alone and writing. An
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
allow_worker = false
run_installed_node = false # `node` in scripts of package.json: see there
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
| 2         | wrong arguments (9 in place of `node`)                                                            |
| 13        | the main module awaits something that never happens                                               |
| 124       | a time limit                                                                                      |
| 130       | Ctrl-C while packages were installed                                                              |
| 141       | the reader of standard output is gone                                                             |

Reports go to standard error, with the stack trace.

`run_from` is the whole program for a process of its own. One that has an async
runtime and signal handling already uses `run_with` and says when Ctrl-C was
pressed.
