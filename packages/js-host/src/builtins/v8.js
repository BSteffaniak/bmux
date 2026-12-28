// Node's `v8`. Of the engine itself little can be told, but its format for values is there.
(function (natives, require) {
  "use strict";
  const { closed, lazily, refusing } = require("internal/stand-ins");
  const wire = (name) => [name, () => require("internal/wire")[name]];

  const group = (what, names) => Object.fromEntries(names.split(" ").map((name) => [name, refusing(`${what}.${name}`)]));
  return lazily({
    GCProfiler: closed("v8.GCProfiler", undefined, "start stop"),
    promiseHooks: group("v8.promiseHooks", "createHook onInit onBefore onAfter onSettled"),
    startupSnapshot: {
      ...group("v8.startupSnapshot", "addDeserializeCallback addSerializeCallback setDeserializeMainFunction"),
      isBuildingSnapshot() { return false; },
    },
  }, Object.fromEntries(["Serializer", "Deserializer", "DefaultSerializer", "DefaultDeserializer", "serialize", "deserialize"].map(wire)));
})
