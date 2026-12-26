// `util.inspect` and what goes with it, over the host's own (inspect.rs).
(function (natives, require) {
  "use strict";
  const kCustom = Symbol.for("nodejs.util.inspect.custom");

  let defaults = {
    showHidden: false, depth: 2, colors: false, customInspect: true, showProxy: false, maxArrayLength: 100, maxStringLength: 10000,
    breakLength: 80, compact: 3, sorted: false, getters: false, numericSeparator: false,
  };
  const names = Object.keys(defaults);

  // The defaults with those of `options` that are known; all of them go to objects that show
  // themselves.
  function complete(options) {
    const all = { ...defaults, ...options };
    for (const name of names) if (all[name] === undefined) all[name] = defaults[name];
    return all;
  }

  function inspect(value, options) {
    if (arguments.length >= 3) {
      // The old way: (value, showHidden, depth, colors).
      const old = {};
      if (typeof options === "boolean") old.showHidden = options;
      else if (options !== null && typeof options === "object") Object.assign(old, options);
      if (arguments[2] !== undefined) old.depth = arguments[2];
      if (arguments[3] !== undefined) old.colors = arguments[3];
      options = old;
    } else if (typeof options === "boolean") options = { showHidden: options };
    return natives.inspect(value, complete(options));
  }
  inspect.custom = kCustom;
  Object.defineProperty(inspect, "defaultOptions", {
    __proto__: null,
    get() { return defaults; },
    set(options) {
      const { wantObject } = require("internal/errors");
      wantObject(options, "options");
      Object.assign(defaults, options);
      natives.showAs(defaults);
    },
  });

  const colors = inspect.colors = { __proto__: null };
  const foreground = 39, background = 49;
  Object.assign(colors, {
    reset: [0, 0], bold: [1, 22], dim: [2, 22], italic: [3, 23], underline: [4, 24], blink: [5, 25], inverse: [7, 27], hidden: [8, 28],
    strikethrough: [9, 29], doubleunderline: [21, 24], black: [30, foreground], red: [31, foreground], green: [32, foreground],
    yellow: [33, foreground], blue: [34, foreground], magenta: [35, foreground], cyan: [36, foreground], white: [37, foreground],
    bgBlack: [40, background], bgRed: [41, background], bgGreen: [42, background], bgYellow: [43, background], bgBlue: [44, background],
    bgMagenta: [45, background], bgCyan: [46, background], bgWhite: [47, background], framed: [51, 54], overlined: [53, 55],
    gray: [90, foreground], redBright: [91, foreground], greenBright: [92, foreground], yellowBright: [93, foreground],
    blueBright: [94, foreground], magentaBright: [95, foreground], cyanBright: [96, foreground], whiteBright: [97, foreground],
    bgGray: [100, background], bgRedBright: [101, background], bgGreenBright: [102, background], bgYellowBright: [103, background],
    bgBlueBright: [104, background], bgMagentaBright: [105, background], bgCyanBright: [106, background], bgWhiteBright: [107, background],
  });
  const aliases = {
    gray: ["grey", "blackBright"], bgGray: ["bgGrey", "bgBlackBright"], dim: ["faint"], strikethrough: ["crossedout", "strikeThrough", "crossedOut"],
    hidden: ["conceal"], inverse: ["swapColors", "swapcolors"], doubleunderline: ["doubleUnderline"],
  };
  for (const [name, others] of Object.entries(aliases)) {
    for (const other of others) {
      Object.defineProperty(colors, other, { get() { return this[name]; }, set(value) { this[name] = value; }, configurable: true, enumerable: false });
    }
  }
  inspect.styles = {
    __proto__: null, special: "cyan", number: "yellow", bigint: "yellow", boolean: "yellow", undefined: "grey", null: "bold", string: "green",
    symbol: "green", date: "magenta", regexp: "red", module: "underline",
  };

  const plain = (text) => text;
  function stylize(text, style) {
    const codes = colors[inspect.styles[style]];
    return codes === undefined ? text : `\u001b[${codes[0]}m${text}\u001b[${codes[1]}m`;
  }

  // Lets an object show itself.
  function custom(object, method, depth, given, colored) {
    const options = complete(given);
    options.stylize = colored ? stylize : plain;
    return Reflect.apply(method, object, [depth === Infinity ? null : depth, options, inspect]);
  }

  return { inspect, custom, complete };
})
