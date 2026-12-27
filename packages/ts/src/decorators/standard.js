(count, own) => {
  const lists = () => Array.from({ length: count }, () => []);
  const given = (value) => {
    if (value !== undefined && typeof value !== "function") throw new TypeError("Function expected");
    return value;
  };
  const rename = (value, name) => Object.defineProperty(value, "name", { configurable: true, value: name });
  const text = (name) => typeof name === "symbol" ? (name.description ? `[${name.description}]` : "") : name;
  const state = {
    // By member: decorators, computed names, keys for a time, descriptors of private members, the
    // values of static fields that are not on the class, functions for first values, and what
    // members have to run after that.
    d: [], n: [], k: [], p: [], v: [], i: lists(), x: lists(),
    // What methods have to run for each object and for the class, and what the class has to.
    o: [], s: [], c: [],
    key: (name) => typeof name === "symbol" ? name : `${name}`,
    first(target, member, value) {
      for (const change of state.i[member]) value = Reflect.apply(change, target, [value]);
      return value;
    },
    run(target, list) {
      for (const run of list) Reflect.apply(run, target, []);
    },
    // The class itself in place of the one that decorators made of it, which has no private members.
    real: (value) => value === state.made ? state.target : value,
    // For `#a in value`.
    only: (value) => value === state.made ? state.target : value === state.target ? state : value,
    seen: (value) => value === state.target ? state.made : value,
    apply(target, derived, name, members) {
      state.target = state.made = target;
      if (name !== undefined && Object.getOwnPropertyDescriptor(target, "name")?.value === "") rename(target, text(name));
      const metadata = typeof Symbol === "function" && Symbol.metadata
        ? Object.create((derived ? Object.getPrototypeOf(target)[Symbol.metadata] : null) ?? null) : undefined;
      for (const [index, kind, name, isStatic, isPrivate, access, functions] of members) {
        const holder = isStatic ? target : target.prototype;
        let descriptor = functions;
        const key = state.k[index];
        if (key !== undefined) {
          const place = kind === "field" || functions ? target : holder;
          if (!functions) descriptor = Object.getOwnPropertyDescriptor(place, key);
          delete place[key];
          const { value, get, set } = descriptor;
          if (kind === "method") rename(value, name);
          if (get) rename(get, `get ${name}`);
          if (set) rename(set, `set ${name}`);
        } else if (kind !== "field") descriptor = Object.getOwnPropertyDescriptor(holder, name);
        const context = {
          kind, name, static: isStatic, private: isPrivate,
          access: access ?? {
            has: (object) => name in object,
            ...(kind !== "setter" && { get: (object) => object[name] }),
            ...((kind === "field" || kind === "accessor" || kind === "setter") && { set: (object, value) => { object[name] = value; } }),
          },
          metadata,
        };
        const hasFirst = kind === "field" || kind === "accessor";
        decorate(state.d[index], kind, descriptor, context, state.i[index], hasFirst ? state.x[index] : isStatic ? state.s : state.o);
        if (kind === "field") continue;
        if (key !== undefined) state.p[index] = descriptor;
        else Object.defineProperty(holder, name, descriptor);
      }
      if (own) {
        const descriptor = { value: target };
        decorate(own, "class", descriptor, { kind: "class", name: target.name, metadata }, null, state.c);
        state.made = descriptor.value;
      }
      if (metadata) Object.defineProperty(state.made, Symbol.metadata, { enumerable: true, configurable: true, writable: true, value: metadata });
      return state.made;
    },
  };
  const decorate = (decorators, kind, descriptor, context, firsts, after) => {
    const part = kind === "getter" ? "get" : kind === "setter" ? "set" : "value";
    let done = false;
    for (let index = decorators.length - 1; index >= 0; index--) {
      const own = {
        ...context,
        ...(context.access && { access: { ...context.access } }),
        addInitializer(run) {
          if (done) throw new TypeError("Cannot add initializers after decoration has completed");
          after.push(given(run || null));
        },
      };
      const decorator = decorators[index];
      const result = decorator(kind === "accessor" ? { get: descriptor.get, set: descriptor.set } : kind === "field" ? undefined : descriptor[part], own);
      if (kind === "accessor") {
        if (result === undefined) continue;
        if (result === null || typeof result !== "object") throw new TypeError("Object expected");
        const get = given(result.get);
        if (get) descriptor.get = get;
        const set = given(result.set);
        if (set) descriptor.set = set;
        const first = given(result.init);
        if (first) firsts.unshift(first);
      } else if (given(result)) {
        if (kind === "field") firsts.unshift(result);
        else descriptor[part] = result;
      }
    }
    done = true;
  };
  return state;
};
