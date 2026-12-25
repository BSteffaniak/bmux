# bmux_ts

Turns TypeScript into JavaScript by erasing its types. It checks nothing, and
has no dependencies.

```rust
let source = "const a = (b: number): number => b + 1;";
let result = bmux_ts::to_javascript(source, &bmux_ts::Options::default())?;
assert_eq!(result.code, "const a = (b        )         => b + 1;");
# Ok::<(), bmux_ts::SyntaxError>(())
```

Types become blanks, so lines, columns and byte offsets stay what they were, and
errors and stack traces need no source map. `JavaScript::source_offset` finds
the place in the source for the lines that do have generated code.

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
- JSX, so `.tsx` files: there `<a>` is no type.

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
