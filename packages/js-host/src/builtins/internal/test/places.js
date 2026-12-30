(function (natives) {
  "use strict";
  // Where the call of `start` is in the program.
  function placeOf(start) {
    const holder = {};
    const { stackTraceLimit, prepareStackTrace } = Error;
    try {
      Error.stackTraceLimit = 10;
      Error.prepareStackTrace = undefined;
      Error.captureStackTrace(holder, start);
    } finally {
      Error.stackTraceLimit = stackTraceLimit;
      Error.prepareStackTrace = prepareStackTrace;
    }
    for (let line of holder.stack.split("\n").slice(1)) {
      line = line.trim().slice(3);
      if (line.endsWith(")")) line = line.slice(line.indexOf(" (") + 2, -1);
      const [, file, row, column] = /^(?:async )?(.+):(\d+):(\d+)$/.exec(line) ?? [];
      if (file === undefined || file.startsWith("node:")) continue;
      return { line: +row, column: +column, file: file.startsWith("file:") ? natives.urlToPath(file) ?? file : file };
    }
    return undefined;
  }
  return { placeOf };
})
