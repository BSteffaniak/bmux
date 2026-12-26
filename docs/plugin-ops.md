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

A plugin is installed where it runs. Most run in the bmux server; some have a
part in the attached client, or only that. When the server is on another
machine,
one question covers both, and your machine installs its part from its own
repositories, whose keys you approved there: a server cannot install anything on
your machine.

A running bmux changes a plugin that supports it at once, and otherwise says
that
the server has to restart. When a new version does not start, the one before
runs again. When the old version does not stop, nothing takes its place until
the restart.

### Repositories

A repository is a folder with a signed index, on any web server, in a GitHub
release or on a disk:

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

A plugin works with every bmux that has the plugin interface it was built with,
so
publish it again only when it changes or that interface does. The rare plugin
declared `exact-host` needs a build for each bmux; `--keep` keeps those for
earlier ones.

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
