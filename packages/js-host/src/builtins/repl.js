// Node's `repl`: what programs use beside a prompt of their own, which it cannot open yet.
(function (natives, require) {
  "use strict";
  const { closed, unavailable } = require("internal/stand-ins");
  const { Interface } = require("readline");
  const { inspect } = require("internal/inspect");

  function writer(value) { return inspect(value, writer.options); }
  writer.options = { ...inspect.defaultOptions, showProxy: true };

  // What `eval` of a prompt gives back when more lines are needed.
  class Recoverable extends SyntaxError {
    constructor(err) {
      super();
      this.err = err;
    }
  }

  return Object.defineProperty({
    start() { throw unavailable("repl.start"); },
    writer,
    REPLServer: closed("repl.REPLServer", Interface, "setupHistory clearBufferedCommand close createContext resetContext displayPrompt setPrompt complete completeOnEditorMode defineCommand"),
    REPL_MODE_SLOPPY: Symbol("repl-sloppy"),
    REPL_MODE_STRICT: Symbol("repl-strict"),
    Recoverable,
    isValidSyntax(input) { return natives.isInput(`${input}`); },
  }, "builtinModules", { get: () => require("module").builtinModules.filter((name) => !name.startsWith("_") && !name.startsWith("node:")), configurable: true });
})
