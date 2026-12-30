// Node's `trace_events`: nothing is traced, and nothing can be.
(function (natives, require) {
  "use strict";
  const { fail, invalidType, wantObject, wantString } = require("internal/errors");
  const { inspect } = require("internal/inspect");
  const { unavailable } = require("internal/stand-ins");

  class Tracing {
    #categories;
    constructor(categories) { this.#categories = categories; }
    enable() { throw unavailable("trace_events.Tracing.enable"); }
    disable() {}
    get enabled() { return false; }
    get categories() { return this.#categories.join(","); }
    [inspect.custom](depth, options) {
      if (typeof depth === "number" && depth < 0) return this;
      return `Tracing ${inspect({ enabled: this.enabled, categories: this.categories }, options)}`;
    }
  }

  return {
    createTracing(options) {
      wantObject(options, "options");
      const { categories } = options;
      if (!Array.isArray(categories)) throw invalidType("options.categories", "Array", categories);
      categories.forEach((name, at) => wantString(name, `options.categories[${at}]`));
      if (categories.length === 0) throw fail(TypeError, "ERR_TRACE_EVENTS_CATEGORY_REQUIRED", "At least one category is required");
      return new Tracing([...categories]);
    },
    getEnabledCategories() { return undefined; },
  };
})
