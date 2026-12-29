// `process.env` of threads that share their variables (`SHARE_ENV`): what one sets, all see.
(function (natives) {
  "use strict";
  const threads = natives.threads();
  const { get, set, defineProperty } = Reflect;
  const read = (name) => (typeof name === "string" ? threads.variable(name) : undefined);

  return new Proxy({}, {
    get: (target, name, receiver) => read(name) ?? get(target, name, receiver),
    set(target, name, value, receiver) {
      if (typeof name !== "string") return set(target, name, value, receiver);
      threads.setVariable(name, `${value}`);
      return true;
    },
    has: (target, name) => read(name) !== undefined || name in target,
    deleteProperty(target, name) {
      if (typeof name === "string") threads.setVariable(name);
      return delete target[name];
    },
    ownKeys: (target) => [...threads.variables(), ...Object.getOwnPropertySymbols(target)],
    getOwnPropertyDescriptor(target, name) {
      const value = read(name);
      return value === undefined ? Object.getOwnPropertyDescriptor(target, name) : { value, writable: true, enumerable: true, configurable: true };
    },
    defineProperty(target, name, descriptor) {
      if (typeof name !== "string") return defineProperty(target, name, descriptor);
      threads.setVariable(name, `${descriptor.value}`);
      return true;
    },
  });
})
