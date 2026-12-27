// Globals that are too small for files of their own: `CustomEvent` and `navigator`.
(function (natives, require, process) {
  "use strict";
  const secret = {};
  class Navigator {
    #is = true;
    constructor(by) { if (by !== secret) throw require("internal/errors").fail(TypeError, "ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor"); }
    get hardwareConcurrency() { return this.#is && natives.parallelism(); }
    get language() { return this.#is && new Intl.DateTimeFormat().resolvedOptions().locale; }
    get languages() { return Object.freeze([this.language]); }
    get userAgent() { return this.#is && `bmux-js/${natives.version}`; }
    get platform() { return this.#is && ({ darwin: "MacIntel", win32: "Win32" }[process.platform] ?? process.platform); }
  }
  for (const key of ["hardwareConcurrency", "language", "languages", "userAgent", "platform"]) Object.defineProperty(Navigator.prototype, key, { enumerable: true });
  Object.defineProperty(Navigator.prototype, Symbol.toStringTag, { value: "Navigator", configurable: true });

  class CustomEvent extends Event {
    #detail;
    constructor(type, options = undefined) {
      if (arguments.length < 1) throw require("internal/errors").fail(TypeError, "ERR_MISSING_ARGS", 'The "type" argument must be specified');
      super(type, options);
      this.#detail = options?.detail ?? null;
    }
    get detail() { return this.#detail; }
    [natives.show]() { return ["CustomEvent", super[natives.show]()[1]]; }
  }
  Object.defineProperty(CustomEvent.prototype, "detail", { enumerable: true });
  Object.defineProperty(CustomEvent.prototype, Symbol.toStringTag, { value: "CustomEvent", configurable: true });

  return { CustomEvent, Navigator, navigator: new Navigator(secret) };
})
