// `process.env` on Windows, where the names of variables have no case: `Path` is `PATH`, too. A
// variable keeps the name that it got first, and all are text.
(function (natives, require) {
  "use strict";
  const textOf = require("internal/variable-text");
  const { deleteProperty, get, getOwnPropertyDescriptor, has, ownKeys } = Reflect;
  // As the system compares them: letter by letter, and none becomes one of ASCII.
  const upper = (letter) => {
    const other = letter.toUpperCase();
    return other.length === 1 && other > "\x7f" ? other : letter;
  };
  const withoutCase = (name) => name.replace(/[a-z]+/g, (part) => part.toUpperCase()).replace(/[^\x00-\x7f]/g, upper);

  return (variables) => {
    const names = new Map(ownKeys(variables).map((name) => [withoutCase(name), name]));
    // The name that a variable has, if there is one.
    const known = (name) => (typeof name === "string" ? names.get(withoutCase(name)) ?? name : name);
    function set(name, value, descriptor) {
      const text = textOf(name, value, descriptor), key = withoutCase(name);
      if (!names.has(key)) names.set(key, name);
      variables[names.get(key)] = text;
      return true;
    }
    return new Proxy(variables, {
      get: (_, name) => get(variables, known(name)),
      set: (_, name, value) => set(name, value),
      has: (_, name) => has(variables, known(name)),
      deleteProperty(_, name) {
        const deleted = deleteProperty(variables, known(name));
        if (typeof name === "string") names.delete(withoutCase(name));
        return deleted;
      },
      // Sorted, without those that start with `=`, which the system keeps for itself.
      ownKeys: () => [...names.keys()].sort().map((key) => names.get(key)).filter((name) => name[0] !== "="),
      getOwnPropertyDescriptor: (_, name) => getOwnPropertyDescriptor(variables, known(name)),
      defineProperty: (_, name, descriptor) => set(name, descriptor.value, descriptor),
      preventExtensions: () => false,
    });
  };
})
