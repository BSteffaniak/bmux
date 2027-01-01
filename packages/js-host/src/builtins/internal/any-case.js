// `process.env` on Windows, where the names of variables have no case: `Path` is `PATH`, too. A
// variable keeps the name that it got first, and all are text.
(function (natives, require) {
  "use strict";
  const textOf = require("internal/variable-text");
  const { deleteProperty, get, getOwnPropertyDescriptor, has, ownKeys } = Reflect;
  // (`console` reads variables, too: what scripts put in the place of methods has no say in that.)
  const upperCase = Function.prototype.call.bind(String.prototype.toUpperCase);
  // As the system compares them: letter by letter, and none becomes one of ASCII.
  const upper = (letter) => {
    const other = upperCase(letter);
    return letter <= "\x7f" || (other.length === 1 && other > "\x7f") ? other : letter;
  };
  const withoutCase = (name) => {
    let all = "";
    for (let i = 0; i < name.length; i++) all += upper(name[i]);
    return all;
  };

  return (variables) => {
    // By the names without a case.
    const names = { __proto__: null }, first = ownKeys(variables);
    for (let i = 0; i < first.length; i++) names[withoutCase(first[i])] = first[i];
    // The name that a variable has, if there is one.
    const known = (name) => (typeof name === "string" ? names[withoutCase(name)] ?? name : name);
    function set(name, value, descriptor) {
      const text = textOf(name, value, descriptor), key = withoutCase(name);
      names[key] ??= name;
      variables[names[key]] = text;
      return true;
    }
    return new Proxy(variables, {
      __proto__: null,
      get: (_, name) => get(variables, known(name)),
      set: (_, name, value) => set(name, value),
      has: (_, name) => has(variables, known(name)),
      deleteProperty(_, name) {
        const deleted = deleteProperty(variables, known(name));
        if (typeof name === "string") delete names[withoutCase(name)];
        return deleted;
      },
      // Sorted, without those that start with `=`, which the system keeps for itself.
      ownKeys: () => ownKeys(names).sort().map((key) => names[key]).filter((name) => name[0] !== "="),
      getOwnPropertyDescriptor: (_, name) => getOwnPropertyDescriptor(variables, known(name)),
      defineProperty: (_, name, descriptor) => set(name, descriptor.value, descriptor),
      preventExtensions: () => false,
    });
  };
})
