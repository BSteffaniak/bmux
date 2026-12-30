// Node's `inspector/promises`.
(function (natives, require) {
  "use strict";
  const inspector = require("inspector");
  return {
    ...inspector,
    Session: class Session extends inspector.Session {
      async post() { return super.post(); }
    },
  };
})
