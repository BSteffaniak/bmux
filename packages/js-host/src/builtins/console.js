// Node's `console`: the global one, with what Node has only for its debugger.
(function (natives, require) {
  "use strict";
  const { closed } = require("internal/stand-ins");
  const { console } = globalThis;
  const none = {
    Console: closed("console.Console"),
    profile() {},
    profileEnd() {},
    timeStamp() {},
    createTask() { return { run(task) { return task(); } }; },
  };
  for (const name of Object.keys(none)) if (!(name in console)) console[name] = none[name];
  return console;
})
