// CSP string compilation (`'unsafe-eval'`, HostEnsureCanCompileStrings), the
// `SecurityPolicyViolationEvent` class and Trusted Types (W3C Trusted Types, CSP
// `require-trusted-types-for` / `trusted-types`).
//
// Compiled on first use (a CSP policy applies, the page reads one of these globals, or a
// violation event fires), so documents without policies pay nothing at startup. The
// prelude calls this with the global object, the host natives and its own internals.
(function securityModule(G, H, internals) {
  "use strict";
  const { internalEval, NativeFunction, NativeError, isCspActive, isTTRequired, Event, classes } = internals;
  // The global classes and `trustedTypes` are the prelude's (plain globals, so startup
  // pays nothing for them); this module gives them their behaviour.
  const {
    TrustedHTML, TrustedScript, TrustedScriptURL, TrustedTypePolicy, TrustedTypePolicyFactory,
    trustedTypes: factory,
  } = classes;
  const define = (target, members) => {
    for (const [name, value] of Object.entries(members)) {
      Object.defineProperty(target, name, { value, writable: true, configurable: true });
    }
  };
  const getters = (target, members) => {
    for (const [name, get] of Object.entries(members)) {
      Object.defineProperty(target, name, { get, configurable: true });
    }
  };
  const REFUSED_EVAL = "Refused to evaluate a string as JavaScript because 'unsafe-eval' is not an allowed source of script in the Content Security Policy.";

  // `new SecurityPolicyViolationEvent(type, init)` (the prelude's constructor forwards here).
  function constructViolationEvent(newTarget, type, init) {
    for (const m of ["documentURI", "violatedDirective", "effectiveDirective", "originalPolicy", "disposition", "statusCode"]) {
      if (!init || init[m] === undefined) throw new TypeError("Failed to construct 'SecurityPolicyViolationEvent': required member " + m + " is undefined.");
    }
    if (init.disposition !== "enforce" && init.disposition !== "report") throw new TypeError("Failed to construct 'SecurityPolicyViolationEvent': invalid disposition.");
    const event = Reflect.construct(Event, [type, init], newTarget);
    for (const m of ["documentURI", "referrer", "blockedURI", "violatedDirective", "effectiveDirective", "originalPolicy", "sourceFile", "sample"]) event[m] = init[m] === undefined ? "" : String(init[m]);
    event.disposition = init.disposition;
    for (const m of ["statusCode", "lineNumber", "columnNumber"]) event[m] = init[m] >>> 0;
    return event;
  }
  // Trusted values and policies by object: the value's class and data, the policy's options.
  const values = new WeakMap();
  const policies = new WeakMap();
  const dataOf = (value, Class) => {
    const entry = typeof value === "object" && value !== null ? values.get(value) : undefined;
    return entry && entry.Class === Class ? entry.data : undefined;
  };
  const brand = (Class, data) => {
    const value = Object.create(Class.prototype);
    values.set(value, { Class, data });
    return value;
  };
  const stringOf = (Class) => function () {
    const data = dataOf(this, Class);
    if (data === undefined) throw new TypeError("Illegal invocation");
    return data;
  };
  for (const Class of [TrustedHTML, TrustedScript, TrustedScriptURL]) {
    const toString = stringOf(Class);
    define(Class.prototype, { toString, toJSON: toString });
    Object.defineProperty(Class.prototype, Symbol.toStringTag, { value: Class.name, configurable: true });
  }
  const KINDS = {
    TrustedHTML: { Class: TrustedHTML, method: "createHTML" },
    TrustedScript: { Class: TrustedScript, method: "createScript" },
    TrustedScriptURL: { Class: TrustedScriptURL, method: "createScriptURL" },
  };

  // "Get Trusted Type policy value": the policy's callback for `kind` on `input`, or null
  // when it returns null / undefined. A missing callback throws when `throwIfMissing`.
  function policyValue(policy, kind, input, args, throwIfMissing) {
    const options = policies.get(policy);
    const callback = options[KINDS[kind].method];
    if (typeof callback !== "function") {
      if (throwIfMissing) throw new TypeError("Policy " + options.name + "'s TrustedTypePolicyOptions did not specify a '" + KINDS[kind].method + "' member.");
      return null;
    }
    const result = callback.call(undefined, input, ...args);
    return result === null || result === undefined ? null : String(result);
  }

  getters(TrustedTypePolicy.prototype, {
    name() {
      if (!policies.has(this)) throw new TypeError("Illegal invocation");
      return policies.get(this).name;
    },
  });
  define(TrustedTypePolicy.prototype, {
    createHTML(input, ...args) { return create(this, "TrustedHTML", input, args); },
    createScript(input, ...args) { return create(this, "TrustedScript", input, args); },
    createScriptURL(input, ...args) { return create(this, "TrustedScriptURL", input, args); },
  });
  function create(policy, kind, input, args) {
    if (!policies.has(policy)) throw new TypeError("Illegal invocation");
    const value = policyValue(policy, kind, String(input), args, true);
    return brand(KINDS[kind].Class, value === null ? "" : value);
  }

  let defaultPolicy = null;
  const emptyHTML = brand(TrustedHTML, "");
  const emptyScript = brand(TrustedScript, "");
  const HTML_NS = "http://www.w3.org/1999/xhtml";
  const SVG_NS = "http://www.w3.org/2000/svg";

  define(TrustedTypePolicyFactory.prototype, {
    createPolicy(name, options) {
      name = String(name);
      // The host checks `trusted-types` (allowed names, duplicates) and reports.
      if (H.trustedTypes("policy", name) !== "true") {
        throw new TypeError("Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': Policy \"" + name + "\" disallowed.");
      }
      if (name === "default" && defaultPolicy !== null) {
        throw new TypeError("Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': Policy \"default\" already exists.");
      }
      const copy = { name };
      if (options !== null && options !== undefined) {
        for (const member of ["createHTML", "createScript", "createScriptURL"]) {
          const callback = options[member];
          if (callback !== undefined && callback !== null) {
            if (typeof callback !== "function") throw new TypeError("Failed to execute 'createPolicy': member " + member + " is not a function.");
            copy[member] = callback;
          }
        }
      }
      const policy = Object.create(TrustedTypePolicy.prototype);
      policies.set(policy, copy);
      if (name === "default") defaultPolicy = policy;
      return policy;
    },
    isHTML(value) { return dataOf(value, TrustedHTML) !== undefined; },
    isScript(value) { return dataOf(value, TrustedScript) !== undefined; },
    isScriptURL(value) { return dataOf(value, TrustedScriptURL) !== undefined; },
    // The Trusted Type an attribute or property needs ("Get Trusted Type data for attribute").
    getAttributeType(tagName, attribute, elementNs, attrNs) {
      const tag = String(tagName).toLowerCase();
      const name = String(attribute).toLowerCase();
      const ns = elementNs === undefined || elementNs === null || elementNs === "" ? HTML_NS : String(elementNs);
      if (attrNs !== undefined && attrNs !== null && attrNs !== "") return null;
      if (name.startsWith("on")) return "TrustedScript";
      if (ns === HTML_NS) {
        if (tag === "iframe" && name === "srcdoc") return "TrustedHTML";
        if (tag === "script" && name === "src") return "TrustedScriptURL";
      }
      if (ns === SVG_NS && tag === "script" && name === "href") return "TrustedScriptURL";
      return null;
    },
    getPropertyType(tagName, property, elementNs) {
      const tag = String(tagName).toLowerCase();
      const name = String(property);
      const ns = elementNs === undefined || elementNs === null || elementNs === "" ? HTML_NS : String(elementNs);
      if (name === "innerHTML" || name === "outerHTML") return "TrustedHTML";
      if (ns === HTML_NS) {
        if (tag === "iframe" && name === "srcdoc") return "TrustedHTML";
        if (tag === "script" && (name === "innerText" || name === "textContent" || name === "text")) return "TrustedScript";
        if (tag === "script" && name === "src") return "TrustedScriptURL";
      }
      return null;
    },
  });
  getters(TrustedTypePolicyFactory.prototype, {
    emptyHTML() { return emptyHTML; },
    emptyScript() { return emptyScript; },
    defaultPolicy() { return defaultPolicy; },
  });

  // "Get Trusted Type compliant string": `input` as the data of a `kind` value, through the
  // default policy for a plain string, or the plain string after a violation when no
  // policy turns it into one (blocked, a TypeError, when the requirement is enforced).
  function comply(kind, input, sink) {
    const data = dataOf(input, KINDS[kind].Class);
    if (data !== undefined) return data;
    const text = String(input);
    if (defaultPolicy !== null) {
      const value = policyValue(defaultPolicy, kind, text, [kind, sink], false);
      if (value !== null) return value;
    }
    if (H.trustedTypes("sink", sink, text) === "true") {
      throw new TypeError("Failed to set '" + sink + "': This document requires '" + kind + "' assignment.");
    }
    return text;
  }

  // [`comply`] for markup in parts: as a whole, unless every part is a TrustedHTML.
  function complyParts(parts, sink) {
    const data = parts.map((part) => dataOf(part, TrustedHTML));
    if (!data.includes(undefined)) return data.join("");
    return comply("TrustedHTML", parts.map((part, i) => data[i] === undefined ? String(part) : data[i]).join(""), sink);
  }

  // The page script position compiling a string, for the violation report.
  function scriptPosition() {
    for (const line of String(new NativeError().stack || "").split("\n").slice(1)) {
      const m = /\(?([^\s()]+):(\d+):(\d+)\)?\s*$/.exec(line);
      // Page scripts have URLs; the platform's own code (`bmux:`, `eval`) does not.
      if (m && m[1].includes("://")) return m;
    }
    return null;
  }

  // HostEnsureCanCompileStrings and HostGetCodeForEval: the code to compile (undefined:
  // `eval` returns its argument as it is), or an EvalError.
  function compileStrings(code, kind, args) {
    let text;
    let isTrusted = false;
    if (kind === "function") {
      text = code;
      isTrusted = args.length > 0 && args.every((a) => dataOf(a, TrustedScript) !== undefined);
    } else {
      const data = dataOf(code, TrustedScript);
      if (data !== undefined) { text = data; isTrusted = true; }
      else if (typeof code === "string") text = code;
      else return undefined;
    }
    if (isTTRequired() && !isTrusted) {
      try { text = comply("TrustedScript", text, kind === "function" ? "Function" : "eval"); }
      catch (e) { throw new EvalError(e.message); }
    }
    // Only a violation needs the calling script's position (and the report).
    if (isCspActive() && H.trustedTypes("eval") === "true") {
      const at = scriptPosition();
      if (!(at ? H.allowsEval(true, at[1], Number(at[2]), Number(at[3])) : H.allowsEval(true))) {
        throw new EvalError(REFUSED_EVAL);
      }
    }
    return text;
  }

  // Engines without a compile hook: once a policy refuses strings or requires Trusted Types,
  // wrap `eval` and the function constructors to ask `compileStrings` (indirect `eval`
  // semantics then; report-only `'unsafe-eval'` is not seen).
  let guarded = false;
  function guard() {
    if (guarded || (!isTTRequired() && H.allowsEval(false))) return;
    guarded = true;
    const wrap = (name, original) => {
      const fn = { [name]: function (...args) {
        const params = args.slice(0, -1).map(String).join(",");
        const body = args.length ? String(args[args.length - 1]) : "";
        compileStrings("function anonymous(" + params + "\n) {\n" + body + "\n}", "function", args);
        return Reflect.construct(original, args, new.target || original);
      } }[name];
      Object.defineProperty(fn, "prototype", { value: original.prototype });
      Object.defineProperty(original.prototype, "constructor", { value: fn, writable: true, configurable: true });
      return fn;
    };
    G.eval = { eval(x) {
      const code = compileStrings(x, "indirect", []);
      return code === undefined ? x : internalEval(code);
    } }.eval;
    G.Function = wrap("Function", NativeFunction);
    for (const sample of [async function () {}, function* () {}, async function* () {}]) {
      const ctor = Object.getPrototypeOf(sample).constructor;
      if (ctor && ctor !== NativeFunction) wrap(ctor.name, ctor);
    }
  }

  // An attribute value under Trusted Types (event handlers, `script src`, `iframe srcdoc`);
  // other attributes take any string.
  function trustedAttribute(tag, ns, name, value) {
    const kind = factory.getAttributeType(tag, name, ns);
    return kind ? comply(kind, value, "Element setAttribute") : value;
  }

  return { constructViolationEvent, comply, complyParts, compileStrings, guard, trustedAttribute };
})
