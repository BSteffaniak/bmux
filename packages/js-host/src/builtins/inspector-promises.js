// Node's `inspector/promises`.
(function (natives, require) {
  "use strict";
  const inspector = require("inspector");
  return {
    ...inspector,
    Session: class Session extends inspector.Session {
      post(method, params) {
        return new Promise((resolve, reject) => {
          super.post(method, params, (error, answer) => { if (error) reject(error); else resolve(answer); });
        });
      }
    },
  };
})
