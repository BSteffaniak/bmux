# bmux_js_plugin

The `bmux.js` plugin: `bmux js`, a runner of JavaScript and TypeScript and a
prompt on bmux's own engine. bmux does not contain it; install it with

```sh
bmux plugin install bmux.js
```

A build that cannot load plugin libraries (musl) can contain it instead, with
`bmux_cli`'s `bundled-plugin-js` feature.

The command itself is [`bmux_js_cli`](../../packages/js-cli/README.md), which
describes its options, prompt, limits and exit codes. It runs in the process of
`bmux js`, on your terminal and in your directory, and never contacts or starts
a bmux server.

Scripts that start other scripts do that with `process.execPath`, a link to bmux
called `bmuxjs` in `js/names` of bmux's data directory. By that name, bmux does
nothing but run scripts. Beside it, in `bin`, is one called `node`, which the
scripts of a `package.json` find first in `PATH` (`bmux js run NAME`). Links of
versions that are gone are removed.

Scripts may reach whatever you may, unless `[plugins.settings."bmux.js"]` in
`bmux.toml` restricts them, as
[described there](../../packages/js-cli/README.md#access). Those settings are
read from the file for each run.
