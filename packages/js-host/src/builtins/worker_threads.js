// Node's `worker_threads`, as the main thread sees it. There are no other threads yet.
(function (natives, require) {
  "use strict";
  const { closed, refusing } = require("internal/stand-ins");
  const EventEmitter = require("events");

  const shared = new Map(), kept = new WeakSet();
  const locks = {};
  for (const name of ["request", "query"]) locks[name] = refusing(`worker_threads.locks.${name}`, true);

  const exports = {
    isInternalThread: false,
    isMainThread: true,
    parentPort: null,
    workerData: null,
    threadId: 0,
    threadName: "",
    resourceLimits: {},
    SHARE_ENV: Symbol.for("nodejs.worker_threads.SHARE_ENV"),
    locks,
    getEnvironmentData(key) { return shared.get(key); },
    setEnvironmentData(key, value) {
      if (value === undefined) shared.delete(key);
      else shared.set(key, value);
    },
    // Only what sends values to other threads would mind.
    markAsUncloneable() {},
    markAsUntransferable(value) { if (Object(value) === value) kept.add(value); },
    isMarkedAsUntransferable(value) { return kept.has(value); },
    Worker: closed("worker_threads.Worker", EventEmitter, "postMessage terminate ref unref getHeapSnapshot getHeapStatistics cpuUsage startCpuProfile startHeapProfile"),
    BroadcastChannel: closed("worker_threads.BroadcastChannel", EventTarget, "postMessage close ref unref"),
  };
  for (const name of ["MessageChannel", "MessagePort", "receiveMessageOnPort"]) {
    const place = (value) => { Object.defineProperty(exports, name, { value, writable: true, enumerable: true, configurable: true }); return value; };
    Object.defineProperty(exports, name, { get: () => place(require("internal/messages")[name]), set: place, enumerable: true, configurable: true });
  }
  return exports;
})
