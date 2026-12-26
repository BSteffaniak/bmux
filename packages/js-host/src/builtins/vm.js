// Node's `vm`: there is only the one context.
(function (natives, require) {
  "use strict";
  const { closed } = require("internal/stand-ins");
  const { invalidType } = require("internal/errors");
  return {
    Script: closed("vm.Script", undefined, "runInThisContext runInContext runInNewContext createCachedData"),
    isContext(object) {
      if (object === null || (typeof object !== "object" && typeof object !== "function")) throw invalidType("object", "Object", object);
      return false;
    },
    constants: Object.freeze({
      __proto__: null,
      USE_MAIN_CONTEXT_DEFAULT_LOADER: Symbol("vm_dynamic_import_main_context_default"),
      DONT_CONTEXTIFY: Symbol("vm_context_no_contextify"),
    }),
  };
})
