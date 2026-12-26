# bmux_ts

Turns TypeScript into JavaScript by erasing its types, and elements (JSX) into
calls. It checks nothing, and has no dependencies.

```rust
let source = "const a = (b: number): number => b + 1;";
let result = bmux_ts::to_javascript(source, &bmux_ts::Options::default())?;
assert_eq!(result.code, "const a = (b        )         => b + 1;");
# Ok::<(), bmux_ts::SyntaxError>(())
```

Types become blanks, so lines, columns and byte offsets stay what they were, and
errors and stack traces need no source map. `JavaScript::source_offset` finds
the place in the source for code that has generated parts
(`JavaScript::has_generated_code`).

## What it reads

All of TypeScript 5's syntax, except what is listed below:

- Types in every place they can be, `as`, `satisfies`, `<T>a`, `a!`, overloads,
  `declare`, `abstract` classes and members, index signatures, modifiers.
- `enum` and `const enum`, which both become objects. A member of an enum can use
  those of others in the file.
- `namespace` and `module`. What a namespace exports with `let` or `var` is a
  getter and a setter on its object. A later block of the same namespace sees
  what earlier ones export; names that can change it has to write as `A.b`.
- Parameter properties. Their fields are set after `super()`, as `tsc` does for
  current JavaScript: initializers of other fields run before that.
- `import a = b.c`; `import a = require("b")` and `export =`, which become
  `require` and `module.exports` and need a host that has them.

These are errors:

- Decorators and `accessor` fields.
- Without `Options::elements`, JSX: `<a>` is a type then.

## Elements

With `Options::elements`, the source is that of a `.tsx` file, or with
`Elements::javascript` of a `.jsx` file: JavaScript, in which types are errors
and all imports stay. `<a b="c">d</a>` becomes, depending on
`Elements::runtime`:

| Runtime       | `jsx` in `tsconfig.json` | Call                                                   |
| ------------- | ------------------------ | ------------------------------------------------------ |
| `Classic`     | `react`                  | `React.createElement("a", { b: "c" }, "d")`            |
| `Automatic`   | `react-jsx`              | `_jsx("a", { b: "c", children: "d" })`, and its import |
| `Development` | `react-jsxdev`           | `_jsxDEV` with the place of the element                |

The other fields are `jsxFactory`, `jsxFragmentFactory` and `jsxImportSource`.
The comments a file starts with can change all of them as for TypeScript:
`@jsx`,
`@jsxFrag`, `@jsxImportSource` and `@jsxRuntime`, in `/* */` only.

The calls are those that TypeScript 5.9 makes; `tests/elements` has recordings.
That goes for white space, entities, names with `-` and `:`, spread attributes
and children, and the `key`, which the automatic runtime gets after the
children.
So a key moves; if it takes more than one line, those after it move down.

In `.tsx` files `<T>(a) => b` is no function, as in TypeScript: write `<T,>` or
`<T extends U>`.

What differs from TypeScript:

- The place that `_jsxDEV` gets is that of the `<`. TypeScript takes the end of
  what comes before it, so maybe another line.
- `React` stays imported for `React.Fragment` when only `@jsx` names another
  factory. With the automatic runtime, a `React` that nothing uses is dropped as
  any other name is. TypeScript keeps it, and loads it for nothing.
- The strings of attributes never have escapes. TypeScript reads some if there is
  a blank after the `=`.
- `<a-b.c/>`, a comma in `{a, b}`, two `key`s around a spread object, and entities
  of characters that do not exist are errors.

## Types among imports

One file does not say whether a name it imports is a type. As `tsc` does by
default, an imported name that no value uses is taken for one and dropped, and
with the last name the import itself. `Options::keep_unused_imports` keeps them.
A type that is exported again has to say so: `export type { A } from "./a"`.

Uses are told apart by name, not by scope. So an imported type whose name is
also that of a local variable needs `import type`.

## What the engine has to do

The parser finds the ends of types. Most errors in the JavaScript around them it
leaves to the engine that runs the result. Class fields without a value stay
(`a: T` becomes `a`), and `using` stays as it is.

Source from strangers is safe to read: time grows with its length, and source
that nests deeper than `Options::stack_bytes` allows is an error.
