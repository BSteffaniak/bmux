# Plugin Ops Index

Operator entrypoint for plugin usability, diagnosis, and performance workflows.

## Start Here

Run this sequence first for most plugin issues:

```bmux-cli
bmux plugin list --json
bmux plugin doctor --json --strict
bmux plugin rebuild --list --json
```

Then use command help for a specific plugin command surface:

```bmux-cli
bmux plugin run <plugin-id> --help
bmux plugin run <plugin-id> <command> --help
```

## Installing Plugins

In an attached bmux, `ctrl+alt+p` (or "Browse, install, update and remove
plugins" in the command palette) opens the plugins that the configured
repositories offer, beside what each one is and asks for. Type to search, `tab`
to go from what there is to what you have, its updates and the repositories,
`space` to select several, and `enter` to install them. The mouse works too, and
closing the screen does not stop an installation. The same from a shell:

```bmux-cli
bmux plugin search
bmux plugin install <plugin-id>
bmux plugin install --all-featured
bmux plugin update
bmux plugin installed
bmux plugin rollback <plugin-id>
bmux plugin remove <plugin-id>
```

bmux itself comes with what panes, tabs and workspaces need. Its own repository
features the plugins most people add, such as saving sessions across restarts:
"Featured" at the top of the list, or `--all-featured`, installs those together.

Plugins are native code: one can do anything you can on the machine it runs on.
A signature shows who published a plugin, not that it is harmless.

Some packages bring only files, such as a [shader pack](bterm-shaders.md#shader-packs).
They run no program code on the machine, and bmux says so before it installs one.
Shaders among them still run on the graphics processor. Files are installed,
updated, rolled back and removed like any plugin, without a restart.

A plugin does not have to be in a repository. Name the place its files are at:

```bmux-cli
bmux plugin install github:OWNER/REPO
bmux plugin install https://plugins.example.com/libcool.so
bmux plugin install ./libcool.so
```

bmux takes the libraries for your system from the newest GitHub release that has
some, or the one you named, reads what they are from the files themselves and
asks before it installs them. In the marketplace screen, paste such a link into
the search, or press `ctrl+l`; the link of a repository offers to add it. `bmux plugin update` looks for newer releases of
what came from GitHub; for a plugin from an address or a file, install the newer
file. Nothing vouches for such a plugin but the place it is at. To accept only
signed repositories, put this into `bmux.toml`:

```toml
[plugins.settings."bmux.marketplace"]
signed_only = true
```

A plugin is installed where it runs. Most run in the bmux server; some have a
part in the attached client, or only that. When the server is on another
machine,
one question covers both, and your machine installs its part from its own
repositories, whose keys you approved there: a server cannot install anything on
your machine.

Files such as shaders go to both machines the same way, because the window that
draws with them is on yours. The commands do it too when you run them on your own
machine for a server elsewhere, if your machine has the repository. They cannot
when you type them in a shell on the server: install from the marketplace screen
then, or run the command on your machine. On a second computer, install the
package there as well.

A running bmux changes a plugin that supports it at once, and otherwise says
that
the server has to restart. When a new version does not start, the one before
runs again. When the old version does not stop, nothing takes its place until
the restart. A plugin that starts but does not handle the events that tell it so
(`server_starting`, `server_started`) stays. `bmux plugin install` says what
went wrong and fails, and `bmux plugin installed` shows it too: restart the
server to try again, or remove the plugin.

### Publishing a Plugin

Attach the plugin's libraries to a release of your GitHub project, or put them on
any web server. That is all: they need no index, key or manifest beside them.
When a release has them for several systems, say in each name which one it is for,
as in `cool-x86_64-unknown-linux-gnu.so` or `cool-macos-arm64.dylib`. A plugin
with a part in the server and one in the client is two files.

This GitHub workflow does it for every tag you push:

```yaml
name: Release
on:
  push:
    tags: ["v*"]
permissions:
  contents: write
jobs:
  plugin:
    strategy:
      matrix:
        os: [ubuntu-latest, ubuntu-24.04-arm, macos-latest, windows-latest]
    runs-on: ${{ matrix.os }}
    steps:
      - uses: actions/checkout@v5
      - uses: BSteffaniak/bmux/.github/actions/package-plugin@master
```

For another host, run this in a bmux checkout on each system and upload what is
in `files`:

```sh
python3 scripts/package-plugin.py --implementation-manifest path/to/Cargo.toml \
  --build --release --files files
```

A plugin works with every bmux that has the plugin interface it was built with,
so publish it again only when it changes or that interface does.

### Repositories

A repository offers many plugins together, to search and with a signature. It is a folder with a signed index, on any web server, in a GitHub
release or on a disk. Few authors need one:

```bmux-cli
bmux plugin repository add https://plugins.example.com
bmux plugin repository add github:OWNER/REPO
bmux plugin repository list
```

Adding one shows the fingerprint of its key: compare it with one its owner gave
you some other way. bmux refuses an index that is unsigned (except in a local
folder), signed by another key, expired or older than the last one it saw. A
repository whose key changed gives nothing more until you approve the new key.
An installed plugin takes updates only from the repository it came from.

To run your own, install packaged plugins into a folder with
`scripts/package-plugin.py --install-root`, then sign and write the repository,
and upload its files, `index.json` last:

```bmux-cli
bmux plugin repository key my-plugins.key
bmux plugin repository publish ./repository --source ./packaged --name "My plugins" --publisher "Me" --key my-plugins.key
```

Files that are no library, such as shaders and themes, are published from a folder with
`--resources`. The folder has a `plugin.toml` with `id`, `name`, `version` and, if
you like, `description`, `homepage` and `dependencies`; hidden files are left out:

```bmux-cli
bmux plugin repository publish ./repository --resources ./my-shaders --name "My plugins" --publisher "Me" --key my-plugins.key
```

With the `id` and `version` of a plugin given with `--source` too, the files belong
to that plugin. On their own they are a package without program code. bmux loads
every shader in the folder's `shaders` and every theme in its `themes` first and writes nothing when one
is broken.
There can be 1024 files, 32 MB each and 64 MB together, up to 8 folders deep; names
have only letters, digits, `-`, `_`, `.` and single spaces between them. A bmux from before there were such
packages still reads the repository and offers the other plugins in it, but none
with files. `--keep all` keeps earlier versions of such packages on offer, and so
does naming builds, since files are for no build. Without `--keep`, only what is
published now is on offer.

The rare plugin declared `exact-host` needs a build for each bmux, and a
repository to say which one each is for; `--keep` keeps those for earlier ones.

#### Themes in packages

A folder `themes` holds theme files like those in `~/.config/bmux/themes`, alone or beside `shaders`. Once
installed, `themes/evening.toml` of `example.pack` is the theme `example.pack/evening`, in the gallery and in
the configuration; `evening` alone means it, too, unless you or bmux have a theme of that name, or another
package that comes first.

- `shader = "dusk"` is the package's own `dusk` if it has one, else bmux's. A theme can use another
  package's shader by its full name, `other.pack/rain`, if `plugin.toml` lists `other.pack` under
  `dependencies`.
- Themes of packages run no program code either: a border script can only be one of bmux's own, named
  without a path, and such a theme has no `settings` and sets up no other plugin.
- The Appearance panel names the package behind the theme, by the `name` in its `plugin.toml`, and finds
  its themes by that name. If you chose effects of your own, they are drawn instead of the theme's;
  `Ctrl+R` in the panel switches to the theme's and back.
- Removing the package leaves open windows as they are. Windows opened later use the configured theme.
- Themes are read where bmux runs, shaders where the window is. A window without the shader says which
  plugin to install.

## Navigation Map

- Triage playbook (failure diagnosis and report artifacts):
  - `docs/plugin-triage-playbook.md`
- Performance troubleshooting (gates, same-machine A/B compare):
  - `docs/plugin-perf-troubleshooting.md`
- Perf/usability gates and thresholds:
  - `docs/plugin-performance-usability-gates.md`
- Game day scenarios:
  - `docs/plugin-game-day.md`

## If-Then Quick Guide

- If plugin not found in list:
  - Verify plugin id and search roots, then rerun `bmux plugin list --json`.
- If doctor reports issues:
  - Fix `error` findings first; in strict mode warnings are treated as failures.
- If rebuild selector fails:
  - Use `bmux plugin rebuild --list` and select by id, short name, or crate name.
- If run fails with not-found command:
  - Use `bmux plugin run <plugin-id> --help` to inspect known commands.
- If run fails with policy denial:
  - Verify policy provider state and authorized principal.
- If perf compare reports WARN:
  - Re-run with warmup/iterations and compare startup vs steady-state before refreshing baselines.

## High-Value Command Recipes

```bmux-cli
bmux plugin list --enabled-only --json
bmux plugin list --capability bmux.commands --json
bmux plugin list --compact

bmux plugin doctor --summary-only
bmux plugin doctor --severity error --json
bmux plugin doctor --code manifest --json
```
