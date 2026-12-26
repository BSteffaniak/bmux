// Node's `readline/promises`.
(function (natives, require) {
  "use strict";
  const { closed } = require("internal/stand-ins");
  return {
    Interface: closed("readline.promises.Interface", require("events"), "question close pause resume prompt setPrompt getPrompt write getCursorPos"),
    Readline: closed("readline.promises.Readline", undefined, "cursorTo moveCursor clearLine clearScreenDown commit rollback"),
  };
})
