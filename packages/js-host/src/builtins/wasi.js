// Node's `wasi`. It has nothing to run: there is no WebAssembly.
(function (natives, require) {
  "use strict";
  return { WASI: require("internal/stand-ins").closed("wasi.WASI") };
})
