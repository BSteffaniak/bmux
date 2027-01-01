// XPath 1.0: `document.evaluate`, `XPathEvaluator` and its results (see `xpath` in the prelude).
// An expression becomes functions of the node, its place and their number. Every one has a type:
// "nodes", "string", "number" or "boolean". Nodes are ids, attributes are objects.
(function (H, env) {
  "use strict";
  const { ID, XHTML, Node, DOMException, wrap, hasData, isXml, reportError } = env;
  const fail = (name, message) => { throw new DOMException(message, name); };
  const lowered = (text) => text.replace(/[A-Z]+/g, (letters) => letters.toLowerCase());
  const isAttribute = (node) => typeof node === "object";

  // ---------- the tree ----------
  // What is kept while an expression is evaluated: scripts do not run meanwhile.
  let order = null, attributes = new Map();
  const attributesOf = (id) => {
    let list = attributes.get(id);
    if (list === undefined) {
      list = H.kind(id) === 1 ? Array.from(wrap(id).attributes).filter((at) => at.name !== "xmlns" && !at.name.startsWith("xmlns:")) : [];
      attributes.set(id, list);
    }
    return list;
  };
  const isNode = (id) => H.kind(id) !== 10;
  const children = (id) => H.children(id).filter(isNode);
  const parentOf = (node) => (isAttribute(node) ? node.ownerElement[ID] : H.parent(node));
  // All below a node, in tree order.
  const below = (id) => {
    const out = [], next = children(id).reverse();
    while (next.length > 0) {
      const at = next.pop();
      out.push(at);
      const inside = children(at);
      for (let i = inside.length - 1; i >= 0; i--) next.push(inside[i]);
    }
    return out;
  };
  const above = (node) => {
    const out = [];
    for (let id = parentOf(node); id >= 0; id = H.parent(id)) out.push(id);
    return out;
  };
  const beside = (id, step) => {
    const out = [];
    for (id = H[step](id); id >= 0; id = H[step](id)) if (isNode(id)) out.push(id);
    return out;
  };
  const AXES = {
    child: (node) => (isAttribute(node) ? [] : children(node)),
    descendant: (node) => (isAttribute(node) ? [] : below(node)),
    "descendant-or-self": (node) => (isAttribute(node) ? [node] : [node].concat(below(node))),
    self: (node) => [node],
    parent: (node) => above(node).slice(0, 1),
    ancestor: above,
    "ancestor-or-self": (node) => [node].concat(above(node)),
    attribute: (node) => (isAttribute(node) ? [] : attributesOf(node)),
    namespace: () => [],
    "following-sibling": (node) => (isAttribute(node) ? [] : beside(node, "next")),
    "preceding-sibling": (node) => (isAttribute(node) ? [] : beside(node, "previous")),
    following: (node) => {
      const out = isAttribute(node) ? below(parentOf(node)) : [];
      for (let id = isAttribute(node) ? parentOf(node) : node; id >= 0; id = H.parent(id)) {
        for (const next of beside(id, "next")) { out.push(next); for (const inside of below(next)) out.push(inside); }
      }
      return out;
    },
    preceding: (node) => {
      const out = [];
      for (let id = isAttribute(node) ? parentOf(node) : node; id >= 0; id = H.parent(id)) {
        for (const before of beside(id, "previous")) { for (const inside of below(before).reverse()) out.push(inside); out.push(before); }
      }
      return out;
    },
  };
  const BACKWARDS = new Set(["parent", "ancestor", "ancestor-or-self", "preceding", "preceding-sibling"]);
  // Nodes in tree order, each once.
  const sorted = (nodes) => {
    nodes = [...new Set(nodes)];
    if (nodes.length < 2) return nodes;
    if (order === null) {
      let root = isAttribute(nodes[0]) ? parentOf(nodes[0]) : nodes[0];
      for (let id = root; id >= 0; id = H.parent(id)) root = id;
      order = new Map([[root, 0]]);
      for (const id of below(root)) order.set(id, order.size);
    }
    const place = (node) => order.get(isAttribute(node) ? parentOf(node) : node);
    const rank = (node) => (isAttribute(node) ? 1 + attributesOf(parentOf(node)).indexOf(node) : 0);
    return nodes.sort((a, b) => place(a) - place(b) || rank(a) - rank(b));
  };

  // ---------- values ----------
  const textOf = (node) => {
    if (isAttribute(node)) return node.value;
    if (hasData(H.kind(node))) return H.text(node);
    return below(node).filter((id) => H.kind(id) === 3 || H.kind(id) === 4).map((id) => H.text(id)).join("");
  };
  const numberOf = (text) => (/^[ \t\r\n]*-?(\d+(\.\d*)?|\.\d+)[ \t\r\n]*$/.test(text) ? Number(text) : NaN);
  // (Without an exponent, unlike JavaScript.)
  const writeNumber = (number) => {
    const text = String(number), parts = /^(-?)(\d)(?:\.(\d+))?e([+-]\d+)$/.exec(text);
    if (parts === null) return text;
    const digits = parts[2] + (parts[3] || ""), exponent = Number(parts[4]);
    if (exponent < 0) return `${parts[1]}0.${"0".repeat(-exponent - 1)}${digits}`;
    return parts[1] + digits.padEnd(exponent + 1, "0");
  };
  const toText = (value) => {
    if (typeof value === "string") return value;
    if (typeof value === "number") return writeNumber(value);
    if (typeof value === "boolean") return String(value);
    return value.length > 0 ? textOf(value[0]) : "";
  };
  const toNumber = (value) => (typeof value === "number" ? value : typeof value === "boolean" ? Number(value) : numberOf(toText(value)));
  const toBoolean = (value) => (typeof value === "object" ? value.length > 0 : Boolean(value));

  const COMPARE = {
    "=": (a, b) => a === b, "!=": (a, b) => a !== b,
    "<": (a, b) => a < b, "<=": (a, b) => a <= b, ">": (a, b) => a > b, ">=": (a, b) => a >= b,
  };
  function compare(sign, a, b) {
    const test = COMPARE[sign], isEquality = sign === "=" || sign === "!=";
    const isA = typeof a === "object", isB = typeof b === "object";
    if (isA && isB) {
      const others = b.map(textOf);
      if (isEquality) {
        // (Quick with many: `=` needs one in common, `!=` two that differ.)
        const all = new Set(others);
        return a.some((node) => { const text = textOf(node); return sign === "=" ? all.has(text) : all.size > 1 || (all.size === 1 && !all.has(text)); });
      }
      const numbers = others.map(numberOf);
      return a.some((node) => { const number = numberOf(textOf(node)); return numbers.some((other) => test(number, other)); });
    }
    if (isA || isB) {
      const other = isA ? b : a;
      if (typeof other === "boolean") [a, b] = [toBoolean(a), toBoolean(b)];
      else {
        const read = isEquality && typeof other === "string" ? textOf : (node) => numberOf(textOf(node));
        const value = isEquality ? other : toNumber(other);
        return (isA ? a : b).some((node) => (isA ? test(read(node), value) : test(value, read(node))));
      }
    }
    if (!isEquality) return test(toNumber(a), toNumber(b));
    if (typeof a === "boolean" || typeof b === "boolean") return test(toBoolean(a), toBoolean(b));
    if (typeof a === "number" || typeof b === "number") return test(toNumber(a), toNumber(b));
    return test(a, b);
  }

  // ---------- functions ----------
  const round = (number) => Math.floor(number + 0.5);
  const nameOf = (node) => {
    if (isAttribute(node)) return [node.namespaceURI || "", node.localName, node.name];
    if (H.kind(node) === 7) { const name = H.names(node)[0]; return ["", name, name]; }
    if (H.kind(node) !== 1) return ["", "", ""];
    const [prefix, local] = H.names(node);
    return [H.ns(node), local, prefix ? `${prefix}:${local}` : local];
  };
  const naming = (part) => (at, nodes) => (nodes.length > 0 ? nameOf(nodes[0])[part] : "");
  // name: [the type of the result, the fewest and the most arguments, what they become, and the
  // function of the context and them]. "self" is for one that may be left out.
  const FUNCTIONS = {
    last: ["number", 0, 0, "", (at) => at.size],
    position: ["number", 0, 0, "", (at) => at.place],
    count: ["number", 1, 1, "nodes", (at, nodes) => nodes.length],
    id: ["nodes", 1, 1, "any", (at, value) => {
      const names = (typeof value === "object" ? value.map(textOf) : [toText(value)]).join(" ").split(/[ \t\r\n]+/);
      const document = wrap(H.documentOf(isAttribute(at.node) ? parentOf(at.node) : at.node));
      return sorted(names.map((name) => name && document.getElementById(name)).filter(Boolean).map((element) => element[ID]));
    }],
    "local-name": ["string", 0, 1, "nodes", naming(1)],
    "namespace-uri": ["string", 0, 1, "nodes", naming(0)],
    name: ["string", 0, 1, "nodes", naming(2)],
    string: ["string", 0, 1, "string", (at, text) => text],
    concat: ["string", 2, Infinity, "string", (at, ...texts) => texts.join("")],
    "starts-with": ["boolean", 2, 2, "string", (at, text, start) => text.startsWith(start)],
    contains: ["boolean", 2, 2, "string", (at, text, part) => text.includes(part)],
    "substring-before": ["string", 2, 2, "string", (at, text, part) => text.slice(0, Math.max(0, text.indexOf(part)))],
    "substring-after": ["string", 2, 2, "string", (at, text, part) => (text.includes(part) ? text.slice(text.indexOf(part) + part.length) : "")],
    substring: ["string", 2, 3, "any", (at, text, from, length) => {
      text = toText(text);
      const start = round(toNumber(from)), end = length === undefined ? Infinity : start + round(toNumber(length));
      // (Nothing for a NaN.)
      return start < end ? text.slice(Math.max(0, start - 1), Math.max(0, end - 1)) : "";
    }],
    "string-length": ["number", 0, 1, "string", (at, text) => text.length],
    "normalize-space": ["string", 0, 1, "string", (at, text) => text.replace(/[ \t\r\n]+/g, " ").replace(/^ | $/g, "")],
    translate: ["string", 3, 3, "string", (at, text, from, to) => {
      const changes = new Map();
      for (let i = 0; i < from.length; i++) if (!changes.has(from[i])) changes.set(from[i], to[i] || "");
      return Array.from({ length: text.length }, (_, i) => changes.get(text[i]) ?? text[i]).join("");
    }],
    boolean: ["boolean", 1, 1, "boolean", (at, value) => value],
    not: ["boolean", 1, 1, "boolean", (at, value) => !value],
    true: ["boolean", 0, 0, "", () => true],
    false: ["boolean", 0, 0, "", () => false],
    lang: ["boolean", 1, 1, "string", (at, wanted) => {
      for (const id of AXES["ancestor-or-self"](at.node)) {
        if (isAttribute(id) || H.kind(id) !== 1) continue;
        const lang = attributesOf(id).find((at) => at.localName === "lang" && at.namespaceURI === "http://www.w3.org/XML/1998/namespace");
        if (lang !== undefined) return `${lowered(lang.value)}-`.startsWith(`${lowered(wanted)}-`);
      }
      return false;
    }],
    number: ["number", 0, 1, "number", (at, number) => number],
    sum: ["number", 1, 1, "nodes", (at, nodes) => nodes.reduce((sum, node) => sum + numberOf(textOf(node)), 0)],
    floor: ["number", 1, 1, "number", (at, number) => Math.floor(number)],
    ceiling: ["number", 1, 1, "number", (at, number) => Math.ceil(number)],
    round: ["number", 1, 1, "number", (at, number) => round(number)],
  };
  const CONVERT = { string: toText, number: toNumber, boolean: toBoolean };

  // ---------- parsing ----------
  const NAME = "[\\p{L}_][\\p{L}\\p{M}\\p{N}_.\\-\\u00b7]*";
  const TOKEN = new RegExp(`[ \\t\\r\\n]*(?:(\\d+(?:\\.\\d*)?|\\.\\d+)|("[^"]*"|'[^']*')|(//|::|\\.\\.|!=|<=|>=|[()\\[\\]@,/|+\\-=<>.*$])|(${NAME}(?::(?!:)(?:${NAME}|\\*))?))`, "yu");
  const SIGNS = new Set(["@", "::", "(", "[", ",", "/", "//", "|", "+", "-", "=", "!=", "<", "<=", ">", ">=", "and", "or", "div", "mod", "times"]);
  const LEVELS = [["or"], ["and"], ["=", "!="], ["<", "<=", ">", ">="], ["+", "-"], ["times", "div", "mod"]];
  const NODE_TYPES = new Set(["node", "text", "comment", "processing-instruction"]);
  const JOIN = {
    "+": (a, b) => a + b, "-": (a, b) => a - b, times: (a, b) => a * b, div: (a, b) => a / b, mod: (a, b) => a % b,
  };

  // [kind, text] of each token: kinds are "number", "text", "sign", "name" and "end".
  function tokens(source) {
    const out = [];
    let at = 0;
    for (;;) {
      TOKEN.lastIndex = at;
      const found = TOKEN.exec(source);
      if (found === null) break;
      at = TOKEN.lastIndex;
      const [, number, text, sign, name] = found, last = out.at(-1);
      // After a value, a star multiplies and these names are operators.
      const isAfterValue = last !== undefined && !(last[0] === "sign" && SIGNS.has(last[1]));
      if (number !== undefined) out.push(["number", Number(number)]);
      else if (text !== undefined) out.push(["text", text.slice(1, -1)]);
      else if (sign !== undefined) out.push(["sign", sign === "*" && isAfterValue ? "times" : sign]);
      else if (isAfterValue && last[1] !== "$" && /^(and|or|div|mod)$/.test(name)) out.push(["sign", name]);
      else out.push(["name", name]);
    }
    if (/[^ \t\r\n]/.test(source.slice(at))) fail("SyntaxError", `The string '${source}' is not a valid XPath expression.`);
    out.push(["end", ""]);
    return out;
  }

  function parse(source, resolver) {
    const all = tokens(source);
    let next = 0;
    // Whether the predicate that is read asks for a node's place.
    let isPlaced = false;
    const wrong = () => fail("SyntaxError", `The string '${source}' is not a valid XPath expression.`);
    const is = (sign) => all[next][0] === "sign" && all[next][1] === sign;
    const take = (sign) => { if (!is(sign)) return false; next++; return true; };
    const need = (sign) => { if (!take(sign)) wrong(); };
    const isCall = (at) => all[at][0] === "name" && all[at + 1][0] === "sign" && all[at + 1][1] === "(";
    const namespace = (prefix) => {
      let url = null;
      // (What goes wrong in it is reported, and is no answer.)
      try {
        if (typeof resolver === "function") url = resolver(prefix);
        else if (resolver !== null && resolver !== undefined) {
          const lookup = resolver.lookupNamespaceURI;
          if (typeof lookup !== "function") throw new TypeError("The resolver has no function 'lookupNamespaceURI'.");
          url = Reflect.apply(lookup, resolver, [prefix]);
        }
        if (url !== null && url !== undefined) return `${url}`;
      } catch (error) { reportError(error); }
      return fail("NamespaceError", `The prefix '${prefix}' has no namespace.`);
    };

    function binary(level) {
      if (level === LEVELS.length) return negative();
      let left = binary(level + 1);
      for (;;) {
        const sign = all[next][1];
        if (all[next][0] !== "sign" || !LEVELS[level].includes(sign)) return left;
        next++;
        const a = left.run, b = binary(level + 1).run;
        if (sign === "or") left = { type: "boolean", run: (at) => toBoolean(a(at)) || toBoolean(b(at)) };
        else if (sign === "and") left = { type: "boolean", run: (at) => toBoolean(a(at)) && toBoolean(b(at)) };
        else if (level < 4) left = { type: "boolean", run: (at) => compare(sign, a(at), b(at)) };
        else { const join = JOIN[sign]; left = { type: "number", run: (at) => join(toNumber(a(at)), toNumber(b(at))) }; }
      }
    }
    function negative() {
      let count = 0;
      while (take("-")) count++;
      const value = union();
      if (count === 0) return value;
      const factor = count % 2 === 0 ? 1 : -1;
      return { type: "number", run: (at) => factor * toNumber(value.run(at)) };
    }
    function union() {
      const first = path();
      if (!is("|")) return first;
      const parts = [first];
      while (take("|")) parts.push(path());
      if (parts.some((part) => part.type !== "nodes")) wrong();
      return { type: "nodes", run: (at) => sorted(parts.flatMap((part) => part.run(at))) };
    }
    function path() {
      const [kind, text] = all[next];
      const isFilter = kind === "number" || kind === "text" || is("(") || is("$") || (isCall(next) && !NODE_TYPES.has(text));
      let start;
      if (isFilter) {
        start = primary();
        if (is("[")) {
          if (start.type !== "nodes") wrong();
          const nodes = start.run, keep = predicates().keep;
          start = { type: "nodes", run: (at) => keep(nodes(at)) };
        }
        if (!is("/") && !is("//")) return start;
        if (start.type !== "nodes") wrong();
      } else if (is("/") || is("//")) {
        start = { type: "nodes", run: (at) => {
          let id = isAttribute(at.node) ? parentOf(at.node) : at.node;
          for (let parent = H.parent(id); parent >= 0; parent = H.parent(id)) id = parent;
          return [id];
        } };
        if (is("/") && !isStep(next + 1)) { next++; return start; }
      } else start = null;
      const steps = [];
      if (start === null) steps.push(step(false));
      while (is("/") || is("//")) { const isDeep = all[next++][1] === "//"; steps.push(step(isDeep)); }
      const run = (at) => steps.reduce((nodes, walk) => walk(nodes), start === null ? [at.node] : start.run(at));
      return { type: "nodes", run };
    }
    const isStep = (at) => all[at][0] === "name" || (all[at][0] === "sign" && ["@", ".", "..", "*"].includes(all[at][1]));
    // A step: from nodes to those it leads to. `isDeep` after `//`.
    function step(isDeep) {
      let axis = "child", test, rest = { keep: (nodes) => nodes, isPlaced: false };
      if (take(".")) { axis = "self"; test = () => true; }
      else if (take("..")) { axis = "parent"; test = () => true; }
      else {
        if (take("@")) axis = "attribute";
        else if (all[next][0] === "name" && all[next + 1][1] === "::" && all[next + 1][0] === "sign") {
          axis = all[next][1];
          if (!Object.hasOwn(AXES, axis)) wrong();
          next += 2;
        }
        test = nodeTest(axis);
        if (is("[")) rest = predicates();
      }
      let before = isDeep ? AXES["descendant-or-self"] : null;
      if (isDeep && axis === "child" && !rest.isPlaced) { axis = "descendant"; before = null; }
      const walk = AXES[axis], isBackwards = BACKWARDS.has(axis);
      const one = (node) => rest.keep(walk(node).filter(test));
      return (nodes) => {
        if (before !== null) nodes = nodes.length === 1 ? before(nodes[0]) : sorted(nodes.flatMap(before));
        if (nodes.length === 1) return isBackwards ? one(nodes[0]).reverse() : one(nodes[0]);
        const out = [];
        for (const node of nodes) for (const found of one(node)) out.push(found);
        return sorted(out);
      };
    }
    function nodeTest(axis) {
      const [kind, text] = all[next++];
      const isMain = axis === "attribute" ? isAttribute : (node) => !isAttribute(node) && H.kind(node) === 1;
      if (kind === "sign" && text === "*") return isMain;
      if (kind !== "name") wrong();
      if (is("(")) {
        if (!NODE_TYPES.has(text)) wrong();
        next++;
        const wanted = text === "processing-instruction" && all[next][0] === "text" ? all[next++][1] : null;
        need(")");
        const kinds = { text: [3, 4], comment: [8], "processing-instruction": [7] }[text];
        if (kinds === undefined) return () => true;
        return (node) => !isAttribute(node) && kinds.includes(H.kind(node)) && (wanted === null || H.names(node)[0] === wanted);
      }
      const colon = text.indexOf(":"), local = text.slice(colon + 1), lower = lowered(local);
      const url = colon < 0 ? "" : namespace(text.slice(0, colon));
      return (node) => {
        if (!isMain(node)) return false;
        const id = isAttribute(node) ? parentOf(node) : node, [ns, name] = nameOf(node);
        // Names without a prefix are those of HTML in its documents, in any case.
        if (colon < 0 && H.ns(id) === XHTML && !isXml(H.documentOf(id))) return (isAttribute(node) ? ns === "" : true) && name === lower;
        return ns === url && (local === "*" || name === local);
      };
    }
    // The predicates here: `keep` leaves of nodes, in the order of their axis, those for which all hold.
    function predicates() {
      const tests = [];
      const outer = isPlaced;
      isPlaced = false;
      while (take("[")) {
        const { type, run } = binary(0);
        need("]");
        if (type === "number") isPlaced = true;
        tests.push(type === "number" ? (at) => run(at) === at.place : (at) => toBoolean(run(at)));
      }
      const found = isPlaced;
      isPlaced = outer;
      const keep = (nodes) => {
        for (const test of tests) { const size = nodes.length; nodes = nodes.filter((node, i) => test({ node, place: i + 1, size })); }
        return nodes;
      };
      return { keep, isPlaced: found };
    }
    function primary() {
      const [kind, text] = all[next++];
      if (kind === "number") return { type: "number", run: () => text };
      if (kind === "text") return { type: "string", run: () => text };
      if (kind === "sign" && text === "(") { const inside = binary(0); need(")"); return inside; }
      // (Nobody can give a variable a value.)
      if (kind !== "name" || !Object.hasOwn(FUNCTIONS, text)) wrong();
      const [type, fewest, most, wanted, apply] = FUNCTIONS[text], given = [];
      if (text === "last" || text === "position") isPlaced = true;
      need("(");
      if (!take(")")) {
        do given.push(binary(0)); while (take(","));
        need(")");
      }
      if (given.length < fewest || given.length > most) wrong();
      if (wanted === "nodes" && given.some((value) => value.type !== "nodes")) wrong();
      const convert = CONVERT[wanted] || ((value) => value);
      // Without its only argument, a function is of the node.
      if (given.length === 0 && most === 1) return { type, run: (at) => apply(at, convert([at.node])) };
      return { type, run: (at) => apply(at, ...given.map((value) => convert(value.run(at)))) };
    }

    const whole = binary(0);
    if (all[next][0] !== "end") wrong();
    return whole;
  }

  // ---------- the interfaces ----------
  const making = Symbol("making");
  class XPathResult {
    #type; #value; #next = 0;
    constructor(token, type, value) {
      if (token !== making) throw new TypeError("Illegal constructor");
      this.#type = type;
      this.#value = value;
    }
    #as(name, isRight) {
      if (!isRight) throw new TypeError(`Failed to read '${name}': the result type is not one with it.`);
      return this.#value;
    }
    get resultType() { return this.#type; }
    get numberValue() { return this.#as("numberValue", this.#type === 1); }
    get stringValue() { return this.#as("stringValue", this.#type === 2); }
    get booleanValue() { return this.#as("booleanValue", this.#type === 3); }
    get singleNodeValue() { return this.#as("singleNodeValue", this.#type > 7)[0] ?? null; }
    get snapshotLength() { return this.#as("snapshotLength", this.#type === 6 || this.#type === 7).length; }
    get invalidIteratorState() { return false; }
    iterateNext() { return this.#as("iterateNext", this.#type === 4 || this.#type === 5)[this.#next++] ?? null; }
    snapshotItem(index) { return this.#as("snapshotItem", this.#type === 6 || this.#type === 7)[index >>> 0] ?? null; }
  }
  const TYPES = ["ANY_TYPE", "NUMBER_TYPE", "STRING_TYPE", "BOOLEAN_TYPE", "UNORDERED_NODE_ITERATOR_TYPE", "ORDERED_NODE_ITERATOR_TYPE",
    "UNORDERED_NODE_SNAPSHOT_TYPE", "ORDERED_NODE_SNAPSHOT_TYPE", "ANY_UNORDERED_NODE_TYPE", "FIRST_ORDERED_NODE_TYPE"];
  TYPES.forEach((name, value) => {
    for (const target of [XPathResult, XPathResult.prototype]) Object.defineProperty(target, name, { value, enumerable: true });
  });

  function evaluate(parsed, node, type) {
    const isOfElement = node?.nodeType === 2 && node.ownerElement instanceof Node;
    if (!isOfElement && !(node instanceof Node)) throw new TypeError("Failed to evaluate an XPath expression: the context is not of type 'Node'.");
    const start = isOfElement ? attributesOf(node.ownerElement[ID]).find((at) => at.name === node.name) ?? node : node[ID];
    const kind = isOfElement ? 2 : H.kind(start);
    if (kind === 10 || kind === 11) fail("NotSupportedError", "The node provided is not one an XPath expression can start at.");
    type = Number(type) & 0xffff;
    if (type > 9) fail("NotSupportedError", "This type of result is not known.");
    let value;
    try { value = parsed.run({ node: start, place: 1, size: 1 }); } finally { order = null; attributes = new Map(); }
    if (type === 0) type = { number: 1, string: 2, boolean: 3, nodes: 4 }[parsed.type];
    if (type > 3) {
      if (parsed.type !== "nodes") throw new TypeError("The result is not a node set, and can therefore not be converted to the desired type.");
      if (type > 7) value = value.slice(0, 1);
      return new XPathResult(making, type, value.map((node) => (isAttribute(node) ? node : wrap(node))));
    }
    return new XPathResult(making, type, [toNumber, toText, toBoolean][type - 1](value));
  }
  class XPathExpression {
    #parsed;
    constructor(token, parsed) {
      if (token !== making) throw new TypeError("Illegal constructor");
      this.#parsed = parsed;
    }
    evaluate(node, type = 0) { return evaluate(this.#parsed, node, type); }
  }
  const create = (source, resolver) => new XPathExpression(making, parse(String(source), resolver));
  // These are functions of documents, too.
  const functions = {
    createExpression(expression, resolver = null) {
      if (arguments.length === 0) throw new TypeError("Failed to execute 'createExpression': 1 argument required, but only 0 present.");
      return create(expression, resolver);
    },
    createNSResolver(node) { return node; },
    evaluate(expression, node, resolver = null, type = 0) {
      if (arguments.length < 2) throw new TypeError(`Failed to execute 'evaluate': 2 arguments required, but only ${arguments.length} present.`);
      return create(expression, resolver).evaluate(node, type);
    },
  };
  class XPathEvaluator {}
  for (const name of Object.keys(functions)) {
    Object.defineProperty(XPathEvaluator.prototype, name, { value: functions[name], writable: true, enumerable: true, configurable: true });
  }
  for (const Class of [XPathResult, XPathExpression, XPathEvaluator]) {
    Object.defineProperty(Class.prototype, Symbol.toStringTag, { value: Class.name, configurable: true });
  }
  return { XPathResult, XPathExpression, XPathEvaluator, functions };
})
