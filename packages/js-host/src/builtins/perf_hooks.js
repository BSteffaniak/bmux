// Node's `perf_hooks`: the clock. Nothing is recorded yet.
(function (natives, require) {
  "use strict";
  const { closed } = require("internal/stand-ins");
  const constants = {};
  for (const [name, value] of Object.entries({
    MAJOR: 4, MINOR: 1, INCREMENTAL: 8, WEAKCB: 16, FLAGS_NO: 0, FLAGS_CONSTRUCT_RETAINED: 2, FLAGS_FORCED: 4,
    FLAGS_SYNCHRONOUS_PHANTOM_PROCESSING: 8, FLAGS_ALL_AVAILABLE_GARBAGE: 16, FLAGS_ALL_EXTERNAL_MEMORY: 32, FLAGS_SCHEDULE_IDLE: 64,
  })) Object.defineProperty(constants, `NODE_PERFORMANCE_GC_${name}`, { value, enumerable: true });

  const PerformanceEntry = closed("perf_hooks.PerformanceEntry", undefined, "toJSON");
  const PerformanceObserver = closed("perf_hooks.PerformanceObserver", undefined, "observe disconnect takeRecords");
  PerformanceObserver.supportedEntryTypes = Object.freeze([]);
  return {
    performance: globalThis.performance,
    constants,
    Performance: closed("perf_hooks.Performance", EventTarget),
    PerformanceEntry,
    PerformanceMark: closed("perf_hooks.PerformanceMark", PerformanceEntry),
    PerformanceMeasure: closed("perf_hooks.PerformanceMeasure", PerformanceEntry),
    PerformanceObserver,
    PerformanceObserverEntryList: closed("perf_hooks.PerformanceObserverEntryList", undefined, "getEntries getEntriesByType getEntriesByName"),
    PerformanceResourceTiming: closed("perf_hooks.PerformanceResourceTiming", PerformanceEntry),
  };
})
