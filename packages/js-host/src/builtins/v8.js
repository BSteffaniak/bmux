// Node's `v8`, of which little can be told of another engine.
(function (natives, require) {
  "use strict";
  const { closed, refusing } = require("internal/stand-ins");

  const group = (what, names) => Object.fromEntries(names.split(" ").map((name) => [name, refusing(`${what}.${name}`)]));
  const Serializer = closed("v8.Serializer", undefined, "writeHeader writeValue releaseBuffer transferArrayBuffer writeUint32 writeUint64 writeDouble writeRawBytes");
  const Deserializer = closed("v8.Deserializer", undefined, "readHeader readValue getWireFormatVersion transferArrayBuffer readUint32 readUint64 readDouble readRawBytes");
  return {
    Serializer, Deserializer,
    DefaultSerializer: closed("v8.DefaultSerializer", Serializer),
    DefaultDeserializer: closed("v8.DefaultDeserializer", Deserializer),
    GCProfiler: closed("v8.GCProfiler", undefined, "start stop"),
    promiseHooks: group("v8.promiseHooks", "createHook onInit onBefore onAfter onSettled"),
    startupSnapshot: {
      ...group("v8.startupSnapshot", "addDeserializeCallback addSerializeCallback setDeserializeMainFunction"),
      isBuildingSnapshot() { return false; },
    },
  };
})
