// Node's `node:test`.
(function (natives, require) {
  "use strict";
  const { functions } = require("internal/test/runner");
  const { lazily } = require("internal/stand-ins");
  const { wantFunction, wantString } = require("internal/errors");
  const { test, describe, before, after, beforeEach, afterEach } = functions;

  let mock;
  return Object.assign(lazily(Object.assign(test, {
    after, afterEach, before, beforeEach, describe, it: test,
    run(options) { return require("internal/test/files").run(options); },
    suite: describe, test,
  }), {
    mock() { return mock ??= new (require("internal/test/mocks").MockTracker)(); },
    snapshot: () => require("internal/test/snapshots").snapshot,
  }), {
    assert: {
      register(name, fn) {
        wantString(name, "name");
        wantFunction(fn, "fn");
        require("internal/test/contexts").registered.set(name, fn);
      },
    },
  });
})
