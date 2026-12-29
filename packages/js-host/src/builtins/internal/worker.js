// What is different in a thread that `new Worker` started: its data, its channel to who started it,
// and what a thread may not do to the whole process.
(function (natives, require, process) {
  "use strict";
  const { fail } = require("internal/errors");
  const { kit } = require("internal/messages");
  const { open, pack } = require("internal/crossing");
  const types = require("util/types");
  const { defineProperty, getOwnPropertyNames, getPrototypeOf } = Object;
  const threads = natives.threads();

  const [threadId, threadName, control, half] = threads.own();
  const { workerData, environmentData, hasInput, resourceLimits } = open(threads.receive(control), kit).data;
  const parentPort = kit.portOf(half);
  const tell = (value) => { threads.send(control, ...pack(value, [], kit)); };

  // --- Errors ------------------------------------------------------------------------------------

  const CLASSES = new Set(["Error", "EvalError", "RangeError", "ReferenceError", "SyntaxError", "TypeError", "URIError", "AggregateError"].map((name) => globalThis[name]));
  // `[true, name of the class, [name, value, whether it is enumerable]...]` of an error, `[false,
  // value]` of what can be written down, or a text that shows the rest.
  function written(error) {
    const packs = (value) => {
      try {
        pack(value, [], kit);
        return true;
      } catch {
        return false;
      }
    };
    if (types.isNativeError(error)) {
      let Class = getPrototypeOf(error)?.constructor;
      while (typeof Class === "function" && !CLASSES.has(Class)) Class = getPrototypeOf(Class);
      const properties = [];
      for (const name of new Set(["stack", ...getOwnPropertyNames(error)])) {
        let value;
        try {
          value = error[name];
        } catch {
          continue;
        }
        if (types.isNativeError(value)) properties.push([name, written(value), !!Object.getOwnPropertyDescriptor(error, name)?.enumerable, true]);
        else if (packs(value)) properties.push([name, value, !!Object.getOwnPropertyDescriptor(error, name)?.enumerable, false]);
      }
      return [true, Class?.name ?? "Error", properties];
    }
    return packs(error) ? [false, error] : natives.inspect(error);
  }
  // Tells who started this thread of the error that ends it.
  function failed(error) {
    let told;
    try {
      told = written(error);
    } catch {
      told = "an error that cannot be shown";
    }
    tell(["error", told]);
    threads.toldError();
  }

  // --- The process -------------------------------------------------------------------------------

  const unsupported = (what) => fail(TypeError, "ERR_WORKER_UNSUPPORTED_OPERATION", `${what} is not supported in workers`);
  for (const name of ["abort", "chdir", "initgroups", "setegid", "seteuid", "setgid", "setgroups", "setuid"]) {
    if (process.platform === "win32" && /^(?:set|init)/.test(name)) continue;
    const refuse = { [name]() { throw unsupported(`process.${name}()`); } }[name];
    refuse.disabled = true;
    process[name] = refuse;
  }
  const { umask } = process;
  process.umask = function (mask) {
    if (mask !== undefined) throw unsupported("Setting process.umask()");
    return umask();
  };
  if (threads.isShared()) process.env = require("internal/shared-variables");

  // Input is what the other thread writes to `worker.stdin`, or nothing.
  let input;
  const waiting = [];
  function read(chunk) {
    if (input === undefined) waiting.push(chunk);
    else input.push(chunk);
  }
  if (!hasInput) waiting.push(null);
  defineProperty(process, "stdin", {
    get() {
      if (input !== undefined) return input;
      const { Readable } = require("stream");
      let isOver = !hasInput;
      input = new Readable({ read() { natives.keepPort(id, !isOver); } });
      input.on("end", () => { isOver = true; });
      input.on("pause", () => { natives.keepPort(id, false); });
      for (const chunk of waiting.splice(0)) input.push(chunk);
      return input;
    },
    enumerable: true, configurable: true,
  });
  // (An event loop that waits for input goes on.)
  const id = natives.openPort(() => {
    const letter = threads.receive(control);
    if (!letter) return;
    const [, chunk] = open(letter, kit).data;
    read(chunk === null ? null : require("buffer").Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength));
    if (chunk === null) natives.keepPort(id, false);
  });
  natives.keepPort(id, false);
  threads.hear(control, id);

  return {
    begin() { tell(["online"]); },
    environmentData, failed, parentPort, resourceLimits, threadId, threadName, workerData,
  };
})
