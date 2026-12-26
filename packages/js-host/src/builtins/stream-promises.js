// Node's `stream/promises`.
(function (natives, require) {
  "use strict";
  const { wantBoolean } = require("internal/errors");
  const streams = require("internal/streams");

  function pipeline(...list) {
    const tools = require("internal/stream-tools");
    return new Promise((resolve, reject) => {
      let signal, end;
      const last = list[list.length - 1];
      if (last && typeof last === "object" && !streams.isStream(last) && !streams.isWeb(last) && !tools.isIterable(last)) ({ signal, end } = list.pop());
      tools.run(list, (error, value) => {
        if (error) reject(error);
        else resolve(value);
      }, { signal, end });
    });
  }
  function finished(stream, options) {
    let clean = false;
    if (options === null) options = undefined;
    if (options?.cleanup) {
      wantBoolean(options.cleanup, "cleanup");
      clean = options.cleanup;
    }
    return new Promise((resolve, reject) => {
      const cleanup = streams.finished(stream, options, (error) => {
        if (clean) cleanup();
        if (error) reject(error);
        else resolve();
      });
    });
  }
  return { finished, pipeline };
})
