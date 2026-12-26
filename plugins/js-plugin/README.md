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

Scripts may reach whatever you may, unless `[plugins.settings."bmux.js"]` in
`bmux.toml` restricts them, as
[described there](../../packages/js-cli/README.md#access). Those settings are
read from the file for each run.
