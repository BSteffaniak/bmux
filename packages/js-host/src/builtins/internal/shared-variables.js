// `process.env` of threads that share their variables (`SHARE_ENV`): what one sets, all see.
(function (natives, require) {
  "use strict";
  const threads = natives.threads();
  const { get } = Reflect;
  const textOf = require("internal/variable-text");
  const read = (name) => (typeof name === "string" ? threads.variable(name) : undefined);

  function set(name, value, descriptor) {
    threads.setVariable(name, textOf(name, value, descriptor));
    return true;
  }

  return new Proxy({}, {
    get: (target, name, receiver) => read(name) ?? get(target, name, receiver),
    set: (_, name, value) => set(name, value),
    has: (target, name) => read(name) !== undefined || name in target,
    deleteProperty(target, name) {
      if (typeof name === "string") threads.setVariable(name);
      return delete target[name];
    },
    ownKeys: () => threads.variables(),
    getOwnPropertyDescriptor(target, name) {
      const value = read(name);
      return value === undefined ? Object.getOwnPropertyDescriptor(target, name) : { value, writable: true, enumerable: true, configurable: true };
    },
    defineProperty: (_, name, descriptor) => set(name, descriptor.value, descriptor),
    preventExtensions: () => false,
  });
})
