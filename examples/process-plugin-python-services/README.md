# Python plugin with services

A process plugin written with `bmux_plugin` (`packages/plugin-ui-python`) that

- serves the contract of `examples/counter-plugin-api`, so that
  `examples/watcher-plugin` (Rust) works with it unchanged, stream included;
- serves an operation of its own, which switches a tab through the tabs plugin;
- keeps its values in the host's storage and writes the host's log.

```sh
bmux plugin invoke example.python-counter counter-commands/v1 incr '{"by": 2}'
bmux plugin invoke example.python-counter goto-commands/v1 goto-tab '{"target": "2"}'
```

`plugin.toml` and the four modules beside `plugin.py` are generated from BPDL.
After changing `bpdl/python-counter.bpdl`, or a contract it uses, run

```sh
UPDATE_GENERATED=1 cargo test -p bmux_plugin_schema --test python_example
```

which without the variable checks that they are current. For a plugin of your
own, see `docs/plugin-author-api.md`, "Plugins in Python", and `docs/plugins.md`
for installing it.
