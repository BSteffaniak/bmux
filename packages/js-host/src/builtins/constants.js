// Node's old `constants`: those of `os` and `fs` in one object.
(function (natives, require) {
  "use strict";
  const { os, files } = require("internal/system");
  return Object.freeze({ __proto__: null, ...os.dlopen, ...os.errno, ...os.priority, ...os.signals, ...files });
})
