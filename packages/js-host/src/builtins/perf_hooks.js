// Node's `perf_hooks`: the clock, and what a program records with it.
(function (natives, require) {
  "use strict";
  const { closed, lazily } = require("internal/stand-ins");
  const recorder = require("internal/performance");
  const constants = {};
  for (const [name, value] of Object.entries({
    MAJOR: 4, MINOR: 1, INCREMENTAL: 8, WEAKCB: 16, FLAGS_NO: 0, FLAGS_CONSTRUCT_RETAINED: 2, FLAGS_FORCED: 4,
    FLAGS_SYNCHRONOUS_PHANTOM_PROCESSING: 8, FLAGS_ALL_AVAILABLE_GARBAGE: 16, FLAGS_ALL_EXTERNAL_MEMORY: 32, FLAGS_SCHEDULE_IDLE: 64,
  })) Object.defineProperty(constants, `NODE_PERFORMANCE_GC_${name}`, { value, enumerable: true });

  return lazily({
    ...recorder,
    constants,
    eventLoopUtilization: recorder.performance.eventLoopUtilization,
    timerify: recorder.performance.timerify,
    PerformanceResourceTiming: closed("perf_hooks.PerformanceResourceTiming", recorder.PerformanceEntry),
  }, {
    createHistogram: () => require("internal/histogram").createHistogram,
    monitorEventLoopDelay: () => require("internal/histogram").monitorEventLoopDelay,
  });
})
