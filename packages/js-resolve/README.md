# bmux_js_resolve

Finds the files that `import` and `require` name, by Node's rules, for
[`bmux js`](../js-cli/README.md).

```rust,ignore
let resolver = Resolver::new(files); // any `Files`: what paths are, reading, real paths
let found = resolver.import("left-pad", &module_url)?; // or `require(name, &path)`
let format = resolver.format(&path)?; // module, CommonJS, TypeScript, JSON, or unsaid
```

It runs nothing, reads only `package.json` files (and for `element_settings`
`tsconfig.json`), and keeps those it read. A
name leads to one of Node's own modules (`Resolved::Builtin`; whether it exists
here is up to the caller) or to a file without symbolic links.

## Rules

- `import` of paths, `file:` URLs, packages (`name`, `@scope/name`, and files in
  them) from the nearest `node_modules` that has them, names that start with `#`
  (`imports`), and a package's own name.
- `require` of the same (URLs excepted), trying `.js`, `.json`, `.node` and
  directories.
- `exports` with subpaths, patterns, arrays and conditions: `node`,
  `module-sync`, `default`, `import` or `require`, and those of
  `Resolver::with_conditions`. Without `exports`, `main`
  and then `index`.
- The nearest `package.json` up to a `node_modules` says with `type` what a
  `.js`, `.jsx`, `.ts` or `.tsx` file is.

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
- Where `a.js` and `A.js` are one file, as mostly on macOS and Windows, a module
  has the name on the disk. In Node it has the one it was asked for, so the file
  can be loaded twice.
- `export * from` in compiled CommonJS is followed for any number of modules. Node
  stops after 255, so it misses names of a file such as `date-fns/fp`.

The rules follow Node's `lib/internal/modules` (MIT licensed, © Node.js
contributors).

## Settings for JSX and decorators

`compiler_settings(directory)` finds what the nearest `tsconfig.json` or
`jsconfig.json` says about JSX (`jsx`, `jsxFactory`, `jsxFragmentFactory`,
`jsxImportSource`) and classes (`experimentalDecorators`,
`emitDecoratorMetadata`,
`useDefineForClassFields`, `target`, `module`, `strict`, `strictNullChecks`),
with comments, trailing commas and `extends` (paths,
packages,
arrays) as TypeScript has them. A file may have 1 MB, and 100 may be read for
one.

## Exports of CommonJS modules

`commonjs_exports(source)` finds the names a CommonJS module exports without
running it, for `import { name } from "commonjs-package"`. It follows the
scanner that Node uses,
[cjs-module-lexer](https://github.com/nodejs/cjs-module-lexer)
(MIT licensed, © Guy Bedford), since compilers and packages count on what that
finds.

## Tests

`tests/cases.txt` holds small file trees, names, and what they lead to in Node
(v24.18), so the tests do not need Node. After adding cases (without `=>`),
record them with

```sh
node packages/js-resolve/tests/record.mjs
```

`tests/exports.txt` does the same for the exports of CommonJS sources.

The script asks Node about every case again and writes its version into the
files. Where bmux means to differ in `cases.txt`, add ` but ` and the answer
wanted here after Node's; that stays when recording.
