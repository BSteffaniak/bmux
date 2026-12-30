// Node's `v8`. Of the engine itself little can be told, but its format for values is there.
(function (natives, require) {
  "use strict";
  const { closed, lazily, refusing } = require("internal/stand-ins");
  const wire = (name) => [name, () => require("internal/wire")[name]];

  const group = (what, names) => Object.fromEntries(names.split(" ").map((name) => [name, refusing(`${what}.${name}`)]));
  function getHeapStatistics() {
    const [, total, used] = natives.memoryUsage();
    const limit = natives.memoryLimit();
    return {
      total_heap_size: total, total_heap_size_executable: 0, total_physical_size: total,
      total_available_size: Math.max(0, limit - used), used_heap_size: used, heap_size_limit: limit,
      malloced_memory: 0, peak_malloced_memory: 0, does_zap_garbage: 0, number_of_native_contexts: 0,
      number_of_detached_contexts: 0, total_global_handles_size: 0, used_global_handles_size: 0, external_memory: 0,
    };
  }

  return lazily({
    getHeapStatistics,
    stopCoverage() { natives.stopCoverage(); },
    takeCoverage() { natives.takeCoverage(); },
    GCProfiler: closed("v8.GCProfiler", undefined, "start stop"),
    promiseHooks: group("v8.promiseHooks", "createHook onInit onBefore onAfter onSettled"),
    startupSnapshot: {
      ...group("v8.startupSnapshot", "addDeserializeCallback addSerializeCallback setDeserializeMainFunction"),
      isBuildingSnapshot() { return false; },
    },
  }, Object.fromEntries(["Serializer", "Deserializer", "DefaultSerializer", "DefaultDeserializer", "serialize", "deserialize"].map(wire)));
})
