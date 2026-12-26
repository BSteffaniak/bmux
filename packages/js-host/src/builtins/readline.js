// Node's `readline`: what moves the cursor. It cannot read lines yet.
(function (natives, require) {
  "use strict";
  const { closed, lazily } = require("internal/stand-ins");
  const { cursorTo, moveCursor, clearLine, clearScreenDown } = require("internal/cursor");
  return lazily({
    cursorTo, moveCursor, clearLine, clearScreenDown,
    Interface: closed("readline.Interface", require("events"), "question close pause resume prompt setPrompt getPrompt write getCursorPos"),
  }, { promises: () => require("readline/promises") });
})
