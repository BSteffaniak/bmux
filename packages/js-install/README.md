# bmux_js_install

Installs the npm packages that a `package-lock.json` lists into `node_modules`,
for [`bmux js install`](../js-cli/README.md#installing-packages). It runs none
of their code but the install scripts of packages that the person allows.

```rust,ignore
let report = install(&project, &Options::default(), &around, &|done, all| {})?;
```

`Around` has what belongs to the person: the home directory, bmux's cache, the
environment, the network (a trait), a flag that ends the install, and who hears
what install scripts print.

`Project` has the scripts of the nearest `package.json` and what npm tells them;
`command_line` and `Foreground` run one with the person's terminal, for `bmux js
run NAME`.

## Rules

- The lock file decides which package goes where; versions 2 and 3 do so. There
  is no choosing of versions.
- The project's files are not trusted. They cannot name a folder outside of
  `node_modules`, get no token and no environment variable, and their `.npmrc`
  is read for `registry`, `@scope:registry` and `omit` only.
- Tokens come from the person's own `~/.npmrc`, and go to the host, port and
  path they are written for there. Each redirect is judged anew.
- An archive is unpacked once its SHA-512 is right. SHA-1 counts only if the
  person allows it, and never where there is a SHA-512.
- Archives are read within bounds: 256 MB, unpacked 1 GB and 100,000 files. What
  is in them stays in the package's folder, and links are left out.

## The swap

Everything is made in `.node_modules.bmux-new`, beside `node_modules`. When it
is complete and on the disk, a file in it says so, and two renames put it in
place. If the process ends anywhere in between, the next install finishes or
undoes it; `src/swap.rs` has a table of what is found and what is done then.
Between the two renames there is no `node_modules` for a moment.

Install scripts run after the renames, as they write down absolute paths. Until
they are done the file says that they are due, and the old directory stays
beside the new one: whatever breaks off, a failing script or Ctrl-C bring it
back.

A project could bring directories with these names. So a repair needs a random
mark that the install left in bmux's cache directory, and stops if there is none
or if one of the names is a link; then nothing is changed.

Archives are kept in bmux's cache directory by their SHA-512, which is checked
again when they are read. Beside each is a list of the addresses it was really
fetched from.

## Install scripts

`Options::allow_scripts` names packages. The project writes the lock file, so it
could have other code under such a name, or in a package that the script loads.
So the package and everything its own `package.json` leads to has to come from
the registry of the person's `~/.npmrc`, or npm's, at the address of its name
and version (`src/vouch.rs`). What was put into the store from another address
is fetched again.

Each script gets a session (on Windows a job object) of its own without input or
terminal. It holds the project's lock, so that nothing is repaired under it if
the installer is killed. What it leaves running is ended.
