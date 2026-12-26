// `util.parseArgs`, from its documentation.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, invalidValue, wantBoolean, wantObject, wantString } = require("internal/errors");
  const { hasOwn } = Object;

  const wrong = (kind, message) => fail(TypeError, `ERR_PARSE_ARGS_${kind}`, message);

  function checked(options) {
    wantObject(options, "options");
    for (const [name, option] of Object.entries(options)) {
      const where = `options.${name}`;
      if (option === null || typeof option !== "object") throw invalidType(where, "object", option);
      const { type } = option;
      if (type !== "string" && type !== "boolean") throw invalidType(`${where}.type`, "('string|boolean')", type);
      if (hasOwn(option, "short")) {
        wantString(option.short, `${where}.short`);
        if (option.short.length !== 1) throw invalidValue(`${where}.short`, option.short, "must be a single character");
      }
      const multiple = hasOwn(option, "multiple") ? option.multiple : false;
      wantBoolean(multiple, `${where}.multiple`);
      const value = option.default;
      if (value === undefined) continue;
      if (!multiple) {
        if (typeof value !== type) throw invalidType(`${where}.default`, type, value);
        continue;
      }
      if (!Array.isArray(value)) throw invalidType(`${where}.default`, "Array", value);
      value.forEach((one, i) => {
        if (typeof one !== type) throw invalidType(`${where}.default[${i}]`, type, one);
      });
    }
    return options;
  }

  // The arguments as options, positional ones and `--`, by the kinds of the options.
  function split(args, options) {
    const own = (name) => (hasOwn(options, name) ? options[name] : undefined);
    const long = (short) => Object.keys(options).find((name) => options[name].short === short) ?? short;
    const tokens = [];
    const option = (name, rawName, index, value, inlineValue) => tokens.push({ kind: "option", name, rawName, index, value, inlineValue });
    // A value in an argument of its own.
    const next = (index) => args[index + 1];
    for (let index = 0; index < args.length; index++) {
      const arg = args[index];
      if (arg === "--") {
        tokens.push({ kind: "option-terminator", index });
        while (++index < args.length) tokens.push({ kind: "positional", index, value: args[index] });
      } else if (arg.startsWith("--")) {
        const equals = arg.indexOf("=", 3);
        const name = equals === -1 ? arg.slice(2) : arg.slice(2, equals);
        if (equals !== -1) option(name, `--${name}`, index, arg.slice(equals + 1), true);
        else if (own(name)?.type === "string" && next(index) != null) option(name, arg, index, args[++index], false);
        else option(name, arg, index, undefined, undefined);
      } else if (arg.length > 1 && arg[0] === "-") {
        for (let at = 1; at < arg.length; at++) {
          const name = long(arg[at]);
          const rawName = `-${arg[at]}`;
          if (own(name)?.type !== "string") option(name, rawName, index, undefined, undefined);
          else if (at + 1 < arg.length) {
            option(name, rawName, index, arg.slice(at + 1), true);
            break;
          } else if (next(index) != null) option(name, rawName, index, args[++index], false);
          else option(name, rawName, index, undefined, undefined);
        }
      } else tokens.push({ kind: "positional", index, value: arg });
    }
    return tokens;
  }

  function check(token, options, allowPositionals, allowNegative) {
    const { name, rawName, value, inlineValue } = token;
    const negated = allowNegative && name.startsWith("no-") && hasOwn(options, name.slice(3)) && !hasOwn(options, name);
    const option = negated ? options[name.slice(3)] : hasOwn(options, name) ? options[name] : undefined;
    if (option === undefined || (negated && option.type !== "boolean")) {
      const hint = allowPositionals ? `. To specify a positional argument starting with a '-', place it at the end of the command after '--', as in '-- "${rawName}"` : "";
      throw wrong("UNKNOWN_OPTION", `Unknown option '${rawName}'${hint}`);
    }
    const shown = `${option.short ? `-${option.short}, ` : ""}--${name}`;
    if (option.type === "string" && typeof value !== "string") throw wrong("INVALID_OPTION_VALUE", `Option '${shown} <value>' argument missing`);
    if (option.type === "boolean" && value != null) throw wrong("INVALID_OPTION_VALUE", `Option '${shown}' does not take an argument`);
    if (!inlineValue && typeof value === "string" && value.length > 1 && value[0] === "-") {
      const example = rawName.startsWith("--") ? `'${rawName}=-XYZ'` : `'--${name}=-XYZ' or '${rawName}-XYZ'`;
      throw wrong("INVALID_OPTION_VALUE", `Option '${rawName}' argument is ambiguous.
Did you forget to specify the option argument for '${rawName}'?
To specify an option argument starting with a dash use ${example}.`);
    }
  }

  return function parseArgs(config = {}) {
    wantObject(config, "config");
    const given = (name, value) => (hasOwn(config, name) && config[name] !== undefined ? config[name] : value);
    const args = given("args", process.argv.slice(2));
    const strict = given("strict", true);
    const allowPositionals = given("allowPositionals", !strict);
    const withTokens = given("tokens", false);
    const allowNegative = given("allowNegative", false);
    if (!Array.isArray(args)) throw invalidType("args", "Array", args);
    wantBoolean(strict, "strict");
    wantBoolean(allowPositionals, "allowPositionals");
    wantBoolean(withTokens, "tokens");
    wantBoolean(allowNegative, "allowNegative");
    const options = checked(given("options", { __proto__: null }));

    const values = { __proto__: null };
    const positionals = [];
    const result = { values, positionals };
    const tokens = split(args, options);
    if (withTokens) result.tokens = tokens;
    for (const token of tokens) {
      if (token.kind === "positional") {
        if (!allowPositionals) throw wrong("UNEXPECTED_POSITIONAL", `Unexpected argument '${token.value}'. This command does not take positional arguments`);
        positionals.push(token.value);
      }
      if (token.kind !== "option") continue;
      if (strict) check(token, options, allowPositionals, allowNegative);
      let { name } = token;
      let value = token.value ?? true;
      if (allowNegative && token.value === undefined && name.startsWith("no-")) {
        name = token.name = name.slice(3);
        value = false;
      }
      if (name === "__proto__") continue;
      if (hasOwn(options, name) && options[name].multiple) (values[name] ??= []).push(value);
      else values[name] = value;
    }
    for (const [name, option] of Object.entries(options)) {
      if (option.default !== undefined && values[name] === undefined && name !== "__proto__") values[name] = option.default;
    }
    return result;
  };
})
