# bmux_js_resolve

Finds the files that `import` and `require` name, by Node's rules, for
[`bmux js`](../js-cli/README.md).

```rust,ignore
let resolver = Resolver::new(files); // any `Files`: what paths are, reading, real paths
let found = resolver.import("left-pad", &module_url)?; // or `require(name, &path)`
let format = resolver.format(&path)?; // module, CommonJS, TypeScript, JSON, or unsaid
```

It runs nothing, reads only `package.json` files, and keeps those it read. A
name leads to one of Node's own modules (`Resolved::Builtin`; whether it exists
here is up to the caller) or to a file without symbolic links.

## Rules

- `import` of paths, `file:` URLs, packages (`name`, `@scope/name`, and files in
  them) from the nearest `node_modules` that has them, names that start with `#`
  (`imports`), and a package's own name.
- `require` of the same (URLs excepted), trying `.js`, `.json`, `.node` and
  directories.
- `exports` with subpaths, patterns, arrays and conditions: `node`,
  `module-sync`, `default`, and `import` or `require`. Without `exports`, `main`
  and then `index`.
- The nearest `package.json` up to a `node_modules` says with `type` what a
  `.js` or `.ts` file is.

Where a target in `exports` or `imports` may lead is limited as in Node: inside
the package, not into its `node_modules`, and to names without encoded slashes.
`main` may lead out of it, also as in Node.

A `package.json` may have 4 MB and nest 128 levels, and a target 64 KB once its
`*`s are replaced.

What differs from Node:

- A `package.json` that cannot be read is an error. Node acts as if there were
  none.
- `package.json` has to be JSON throughout. Node overlooks mistakes in parts it
  does not use, and escapes in keys.
- The condition `node-addons` does not hold, since native code cannot be loaded.
- `NODE_PATH` and `~/.node_modules` are not searched.

The rules follow Node's `lib/internal/modules` (MIT licensed, © Node.js
contributors).

## Tests

`tests/cases.txt` holds small file trees, names, and what they lead to in Node
(v24.18), so the tests do not need Node. After adding cases (without `=>`),
record them with

```sh
node packages/js-resolve/tests/record.mjs
```

It asks Node about every case again and writes its version into the file. Where
bmux means to differ, add ` but ` and the answer wanted here after Node's; that
stays when recording.
