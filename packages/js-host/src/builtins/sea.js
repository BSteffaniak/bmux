// Node's `node:sea`: this program holds no script of its own.
(function (natives, require) {
  "use strict";
  const { fail, wantString } = require("internal/errors");
  const refuse = () => fail(Error, "ERR_NOT_IN_SINGLE_EXECUTABLE_APPLICATION", "Operation cannot be invoked when not in a single-executable application");
  const asset = (name) => ({ [name](key) {
    wantString(key, "key");
    throw refuse();
  } })[name];
  return {
    isSea() { return false; },
    getAsset: asset("getAsset"), getRawAsset: asset("getRawAsset"), getAssetAsBlob: asset("getAssetAsBlob"),
    getAssetKeys() { throw refuse(); },
  };
})
