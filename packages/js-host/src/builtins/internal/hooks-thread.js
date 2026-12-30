// The thread that `register` of Node's `module` starts: the hooks run here, and may wait for what
// they like. The other thread waits for each answer (`ask` in internal/module-hooks.js).
(function (natives, require, process) {
  "use strict";
  const { fail, described } = require("internal/errors");
  const { workerData: { port, state } } = require("internal/worker");
  const { written } = require("internal/sent-errors");
  const { crossing, isBytes, placeByHost, sourceByHost } = require("internal/module-hooks");
  const { assign } = Object;

  // The question that is being answered: its number, or 0.
  let open = 0;
  const chain = [];

  function answer(number, value) {
    if (number !== open) return;
    port.postMessage(value);
    open = 0;
    Atomics.store(state, 0, number);
    Atomics.notify(state, 0);
    port.ref();
  }
  port.on("message", async ([number, task, ...args]) => {
    open = number;
    // What the hooks wait for keeps this thread, or nothing does.
    port.unref();
    try {
      answer(number, [true, await tasks[task](...args)]);
    } catch (error) {
      answer(number, [false, written(error, crossing().canSend)]);
    }
  });
  process.on("beforeExit", () => {
    if (open === 0) return;
    const error = fail(Error, "ERR_LOADER_CHAIN_INCOMPLETE", "A module hook waits for something that cannot happen: nothing is left to run in its thread, and the thread that imports waits for the hook");
    answer(open, [false, written(error, crossing().canSend)]);
  });
  // Ends the program, whose main thread listens only while it waits.
  const { exit } = process;
  process.exit = function (code = process.exitCode ?? 0) {
    if (open !== 0) answer(open, ["exit", code]);
    return exit.call(process, code);
  };

  // Calls the hooks of a kind, the last registered first, and `last` after them. `check(result,
  // name)` looks at what the whole of them gave, which is by the first.
  async function run(kind, argument, context, last, check) {
    const all = chain.filter((one) => typeof one[kind] === "function");
    const next = `next${kind === "load" ? "Load" : "Resolve"}`;
    let reached;
    const step = (at) => async (value, changes) => {
      reached = at;
      if (changes && changes !== context) assign(context, changes);
      if (at === 0) return last(value, context);
      const { name, [kind]: hook } = all[at - 1];
      const result = await hook(value, context, step(at - 1));
      if (result === null || typeof result !== "object") {
        throw fail(TypeError, "ERR_INVALID_RETURN_VALUE", `Expected an object to be returned from the "${name} '${kind}' hook's ${next}()" function but got ${described(result)}.`);
      }
      if (reached === at && !result.shortCircuit) {
        throw fail(Error, "ERR_LOADER_CHAIN_INCOMPLETE", `"${name} '${kind}'" did not call the next hook in its chain and did not explicitly signal a short circuit. If this is intentional, include \`shortCircuit: true\` in the hook's return.`);
      }
      return result;
    };
    const result = await step(all.length)(argument);
    const name = `${all.at(-1)?.name} '${kind}'`;
    return check(result, (expected, property, value) => fail(TypeError, "ERR_INVALID_RETURN_PROPERTY_VALUE", `Expected ${expected} to be returned for the "${property}" from the "${name}" hook but got ${described(value)}.`));
  }

  const tasks = {
    async register(name, parentURL, data) {
      const { url } = placeByHost(name, { parentURL });
      const { initialize, resolve, load } = await natives.importModule(url);
      if (typeof initialize === "function") await initialize(data);
      chain.push({ name, resolve, load });
    },
    resolve(name, context) {
      return run("resolve", name, context, placeByHost, ({ url, format, importAttributes }, wrong) => {
        if (typeof url !== "string" || !URL.canParse(url)) throw wrong("a URL string", "url", url);
        if (format != null && typeof format !== "string") throw wrong("a string", "format", format);
        if (importAttributes != null && typeof importAttributes !== "object") throw wrong("an object", "importAttributes", importAttributes);
        return { url, format, importAttributes: importAttributes && { ...importAttributes } };
      });
    },
    load(url, context) {
      return run("load", url, context, (url, context) => {
        const result = sourceByHost(url, context);
        // Its file is read where it runs.
        if (result.format === "commonjs") result.source = null;
        return result;
      }, ({ format, source }, wrong) => {
        if (format != null && typeof format !== "string") throw wrong("a string", "format", format);
        if (source != null && typeof source !== "string" && !isBytes(source)) throw wrong("a string, an ArrayBuffer, or a TypedArray", "source", source);
        return { format, source };
      });
    },
  };
  return {};
})
