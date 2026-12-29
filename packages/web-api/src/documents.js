// Inert documents: `DOMParser`, `XMLSerializer`, `document.implementation`, the parser of XML and
// what looks up namespaces (see `documents` in the prelude).
(function (H, env) {
  "use strict";
  const { ID, XHTML, Node, Document, DocumentType, DOMException, wrap, trusted, contentsOf, pageUrl, noted, about, isXml, qualifiedName, started } = env;
  const XML = "http://www.w3.org/XML/1998/namespace";
  const XMLNS = "http://www.w3.org/2000/xmlns/";
  const PARSER_ERROR = "http://www.mozilla.org/newlayout/xml/parsererror.xml";
  const START = ":A-Z_a-z\\xC0-\\xD6\\xD8-\\xF6\\xF8-\\u02FF\\u0370-\\u037D\\u037F-\\u1FFF\\u200C\\u200D\\u2070-\\u218F\\u2C00-\\u2FEF\\u3001-\\uD7FF\\uF900-\\uFDCF\\uFDF0-\\uFFFD\\u{10000}-\\u{EFFFF}";
  const NAME = `[${START}][${START}\\-.0-9\\xB7\\u0300-\\u036F\\u203F-\\u2040]*`;
  const WHOLE_NAME = new RegExp(`^${NAME}$`, "u");

  // ---------- making nodes ----------
  // What is wrong with the name of an element as `createElementNS` takes it, if anything.
  function nameError(namespace, name) {
    const parts = name.split(":");
    if (!WHOLE_NAME.test(name) || parts.length > 2 || parts.includes("")) return "InvalidCharacterError";
    const prefix = parts.length === 2 ? parts[0] : "", isDeclaration = name === "xmlns" || prefix === "xmlns";
    if ((prefix !== "" && namespace === "") || (prefix === "xml" && namespace !== XML) || isDeclaration !== (namespace === XMLNS)) return "NamespaceError";
    return null;
  }
  function checkName(namespace, name) {
    const error = nameError(namespace, name);
    if (error) throw new DOMException(`'${name}' is not a valid name here.`, error);
  }
  function madeIn(document, id) {
    H.adopt(id, document[ID]);
    return wrap(id);
  }
  function createElement(document, name) {
    if (name === "" || /[\s\0/>]/.test(name)) throw new DOMException(`'${name}' is not a valid name.`, "InvalidCharacterError");
    const { type } = about(document[ID]);
    if (type === "text/html") return madeIn(document, H.create(name.toLowerCase()));
    return madeIn(document, H.createNS(type === "application/xhtml+xml" ? XHTML : "", name));
  }
  function createElementNS(document, namespace, name) {
    checkName(namespace, name);
    return madeIn(document, H.createNS(namespace, name));
  }
  function createNode(document, type, name, data) {
    const id = H.createNode(document, type, name, data, "");
    if (id < 0) throw new DOMException("The name or the data is not valid.", "InvalidCharacterError");
    return wrap(id);
  }

  // ---------- document.implementation ----------
  const making = Symbol("making");
  const implementations = new WeakMap();
  function implementationOf(document) {
    let made = implementations.get(document);
    if (made === undefined) implementations.set(document, made = new DOMImplementation(making, document));
    return made;
  }
  class XMLDocument extends Document {}
  class DOMImplementation {
    #document;
    constructor(token, document) {
      if (token !== making) throw new TypeError("Illegal constructor");
      this.#document = document;
    }
    createDocumentType(name, publicId, systemId) {
      if (arguments.length < 3) throw new TypeError("Failed to execute 'createDocumentType' on 'DOMImplementation': 3 arguments required.");
      name = String(name);
      const id = /[\s\0>]/.test(name) ? -1 : H.createNode(this.#document[ID], 10, name, String(publicId), String(systemId));
      if (id < 0) throw new DOMException(`'${name}' is not a valid name.`, "InvalidCharacterError");
      return wrap(id);
    }
    createDocument(namespace, name, doctype = null) {
      if (arguments.length < 2) throw new TypeError("Failed to execute 'createDocument' on 'DOMImplementation': 2 arguments required.");
      if (doctype !== null && !(doctype instanceof DocumentType)) throw new TypeError("Failed to execute 'createDocument' on 'DOMImplementation': parameter 3 is not of type 'DocumentType'.");
      namespace = namespace === null || namespace === undefined ? "" : String(namespace);
      name = name === null ? "" : String(name);
      if (name !== "") checkName(namespace, name);
      const type = namespace === XHTML ? "application/xhtml+xml" : namespace === "http://www.w3.org/2000/svg" ? "image/svg+xml" : "application/xml";
      const document = wrap(noted(H.newDocument(false), { type, url: "about:blank", isXmlDocument: true }));
      if (doctype !== null) document.appendChild(doctype);
      if (name !== "") document.appendChild(createElementNS(document, namespace, name));
      return document;
    }
    createHTMLDocument(title) {
      const document = noted(H.newDocument(true), { type: "text/html", url: "about:blank" });
      const add = (parent, node) => { H.insert(parent, node, -1); return node; };
      add(document, H.createNode(document, 10, "html", "", ""));
      const root = add(document, H.create("html")), head = add(root, H.create("head"));
      if (title !== undefined) add(add(head, H.create("title")), H.createText(String(title)));
      add(root, H.create("body"));
      return wrap(document);
    }
    hasFeature() { return true; }
  }

  // ---------- XML ----------
  class NotWellFormed extends Error {}
  const ENTITIES = { amp: "&", lt: "<", gt: ">", quot: '"', apos: "'" };
  const at = (source) => new RegExp(source, "uy");
  const DECLARATION = /^<\?xml\s+version\s*=\s*(?:"1\.[0-9]+"|'1\.[0-9]+')(?:\s+encoding\s*=\s*(?:"[A-Za-z][\w.\-]*"|'[A-Za-z][\w.\-]*'))?(?:\s+standalone\s*=\s*(?:"(?:yes|no)"|'(?:yes|no)'))?\s*\?>/;
  const MOST_EXPANDED = 10_000_000; // characters from entities
  const NOT_A_CHARACTER = /[^\t\n\r\x20-\uD7FF\uE000-\uFFFD\u{10000}-\u{10FFFF}]/u;

  // Adds the nodes of `text` to the node with the id `into`: a document, or an element whose
  // `content` it is, with the prefixes of `scope`. Takes XML 1.0 with namespaces, except for
  // an external DTD, and entities that hold markup or other entities (what else the internal
  // subset declares is read over).
  function parseInto(into, text, scope, isContent) {
    const document = H.documentOf(into);
    let place = 0, hasRoot = false, hasDoctype = false, expanded = 0;
    const entities = new Map(); // of the internal subset
    const fail = (message) => {
      const before = text.slice(0, place).split("\n");
      throw new NotWellFormed(`error on line ${before.length} at column ${before[before.length - 1].length + 1}: ${message}`);
    };
    const take = (pattern) => {
      pattern.lastIndex = place;
      const found = pattern.exec(text);
      if (found !== null) place = pattern.lastIndex;
      return found;
    };
    const until = (end, what) => {
      const found = text.indexOf(end, place);
      if (found < 0) fail(`${what} does not end`);
      const inside = text.slice(place, found);
      place = found + end.length;
      return inside;
    };
    const decode = (value) => value.indexOf("&") < 0 ? value : value.replace(/&([^;&<\s]*;?)/g, (_, reference) => {
      if (!reference.endsWith(";") || reference === ";") fail("'&' without the name of an entity");
      const name = reference.slice(0, -1);
      if (Object.hasOwn(ENTITIES, name)) return ENTITIES[name];
      const own = entities.get(name);
      if (own !== undefined) {
        if ((expanded += own.length) > MOST_EXPANDED) fail("the entities are too long");
        return own;
      }
      const number = /^#(?:x([0-9a-fA-F]+)|([0-9]+))$/.exec(name);
      if (number === null) fail(`Entity '${name}' not defined`);
      const code = number[1] === undefined ? parseInt(number[2], 10) : parseInt(number[1], 16);
      const character = code <= 0x10ffff ? String.fromCodePoint(code) : "";
      if (character === "" || NOT_A_CHARACTER.test(character)) fail(`'&${name};' is no character`);
      return character;
    });
    const wrong = NOT_A_CHARACTER.exec(text);
    if (wrong !== null) { place = wrong.index; fail("not a character of XML"); }

    const SPACE = /[ \t\n]*/y, TEXT = /[^<]+/y;
    const OPEN = at(`<(${NAME})`), CLOSE = at(`</(${NAME})[ \\t\\n]*>`), PI = at(`<\\?(${NAME})`);
    const ATTRIBUTE = at(`[ \\t\\n]+(${NAME})[ \\t\\n]*=[ \\t\\n]*(?:"([^"<]*)"|'([^'<]*)')`);
    const END = /[ \t\n]*(\/?)>/y;
    const DOCTYPE = at(`<!DOCTYPE[ \\t\\n]+(${NAME})(?:[ \\t\\n]+(?:PUBLIC[ \\t\\n]+(?:"([^"]*)"|'([^']*)')[ \\t\\n]+|SYSTEM[ \\t\\n]+)(?:"([^"]*)"|'([^']*)'))?[ \\t\\n]*`);
    const ENTITY = at(`<!ENTITY[ \\t\\n]+(${NAME})[ \\t\\n]+(?:"([^"%<]*)"|'([^'%<]*)')[ \\t\\n]*>`);
    const insert = (id) => H.insert(open.length > 0 ? open[open.length - 1].id : into, id, -1);
    const open = []; // the elements that `place` is in, the innermost last
    const outside = () => open.length === 0 && !isContent;

    const element = (name) => {
      const attributes = [], keys = new Set();
      let declared = null;
      for (let found; (found = take(ATTRIBUTE)) !== null;) {
        const value = decode((found[2] ?? found[3]).replace(/[\t\n]/g, " "));
        const key = found[1];
        if (keys.has(key)) fail(`Attribute ${key} redefined`);
        keys.add(key);
        attributes.push({ key, value });
        if (key === "xmlns:") fail("'xmlns:' without a prefix");
        const prefix = key === "xmlns" ? "" : key.startsWith("xmlns:") ? key.slice(6) : null;
        if (prefix === null) continue;
        const isWrong = prefix === "xmlns" || value === XMLNS || (prefix === "xml") !== (value === XML) || (prefix !== "" && value === "");
        if (isWrong) fail(`xmlns:${prefix}: '${value}' cannot be declared`);
        declared ??= new Map(scope);
        declared.set(prefix, value);
      }
      const end = take(END);
      if (end === null) fail(`the tag of ${name} is not right`);
      const outer = scope;
      if (declared !== null) scope = declared;
      const split = (key) => {
        const parts = key.split(":");
        if (parts.length > 2 || parts.includes("")) fail(`'${key}' is not a name with a namespace`);
        const prefix = parts.length === 2 ? parts[0] : "";
        const namespace = prefix === "" ? "" : scope.get(prefix);
        if (namespace === undefined) fail(`Namespace prefix ${prefix} is not defined`);
        return [namespace, parts[parts.length - 1]];
      };
      const [prefixed] = split(name);
      const id = H.createNS(name.includes(":") ? prefixed : scope.get("") ?? "", name);
      const names = new Set();
      for (const { key, value } of attributes) {
        const isDeclaration = key === "xmlns" || key.startsWith("xmlns:");
        const [namespace, local] = isDeclaration ? [XMLNS, key] : split(key);
        if (names.size !== names.add(namespace + " " + local).size - 1) fail(`Attribute ${key} redefined`);
        H.setAttrNS(id, namespace, key, value);
      }
      insert(id);
      if (end[1] === "/") scope = outer;
      else open.push({ id: H.contents(id) < 0 ? id : H.contents(id), name, outer });
    };

    if (!isContent) {
      if (text.startsWith("\uFEFF")) place = 1;
      const declaration = DECLARATION.exec(text.slice(place, place + 200));
      if (declaration !== null) place += declaration[0].length;
    }
    while (place < text.length) {
      const characters = take(TEXT);
      if (characters !== null) {
        if (outside()) {
          if (/[^ \t\n]/.test(characters[0])) { place -= characters[0].length; fail(hasRoot ? "Extra content at the end of the document" : "Start tag expected, '<' not found"); }
          continue;
        }
        if (characters[0].includes("]]>")) fail("']]>' in text");
        insert(H.createText(decode(characters[0])));
        continue;
      }
      if (text.startsWith("<!--", place)) {
        place += 4;
        const inside = until("--", "the comment");
        if (text[place++] !== ">") fail("'--' in a comment");
        insert(H.createComment(inside));
      } else if (text.startsWith("<![CDATA[", place)) {
        if (outside()) fail("CDATA outside of the root element");
        place += 9;
        insert(H.createNode(document, 4, "", until("]]>", "the CDATA section"), ""));
      } else if (text.startsWith("<?", place)) {
        const target = take(PI);
        if (target === null || target[1].toLowerCase() === "xml" || target[1].includes(":")) fail("the target of the processing instruction is not right");
        const inside = until("?>", "the processing instruction");
        if (inside !== "" && !/^[ \t\n]/.test(inside)) fail("no space after the target of the processing instruction");
        insert(H.createNode(document, 7, target[1], inside.replace(/^[ \t\n]+/, ""), ""));
      } else if (text.startsWith("<!DOCTYPE", place)) {
        const found = take(DOCTYPE);
        if (found === null || hasDoctype || hasRoot || !outside()) fail("the document type is not right");
        hasDoctype = true;
        if (text[place] === "[") {
          place++;
          while (text[place] !== "]") {
            if (take(/[^\]"'<%]+|%[^;\]]*;/y) !== null) continue;
            const entity = take(ENTITY);
            if (entity !== null) {
              // (The first declaration counts.)
              const value = entity[2] ?? entity[3];
              if (!entities.has(entity[1]) && !/&(?!#)/.test(value)) entities.set(entity[1], decode(value));
            } else if (text.startsWith("<!--", place)) { place += 4; until("-->", "the comment"); }
            else if (text.startsWith("<?", place)) until("?>", "the processing instruction");
            else if (text[place] === '"' || text[place] === "'") until(text[place++], "the string");
            else if (text[place] === "<") place++;
            else fail("the document type does not end");
          }
          place++;
          take(SPACE);
        }
        if (text[place++] !== ">") fail("the document type does not end");
        insert(H.createNode(document, 10, found[1], found[2] ?? found[3] ?? "", found[4] ?? found[5] ?? ""));
      } else if (text.startsWith("</", place)) {
        const found = take(CLOSE), last = open.pop();
        if (last === undefined) fail("an end tag without its start tag");
        if (found === null || found[1] !== last.name) fail(`Opening and ending tag mismatch: ${last.name}`);
        scope = last.outer;
      } else {
        const found = take(OPEN);
        if (found === null) fail("a name is expected after '<'");
        if (outside()) {
          if (hasRoot) { place -= found[0].length; fail("Extra content at the end of the document"); }
          hasRoot = true;
        }
        element(found[1]);
      }
    }
    if (open.length > 0) fail(`the element ${open[open.length - 1].name} does not end`);
    if (!isContent && !hasRoot) fail("Document is empty");
  }

  const FIRST_SCOPE = () => new Map([["xml", XML], ["", ""]]);
  const lines = (text) => text.includes("\r") ? text.replace(/\r\n?/g, "\n") : text;

  const TYPES = new Set(["text/html", "text/xml", "application/xml", "application/xhtml+xml", "image/svg+xml"]);
  class DOMParser {
    parseFromString(text, type) {
      if (arguments.length < 2) throw new TypeError("Failed to execute 'parseFromString' on 'DOMParser': 2 arguments required.");
      text = trusted("TrustedHTML", text, "DOMParser parseFromString").toWellFormed();
      type = String(type);
      if (!TYPES.has(type)) throw new TypeError(`Failed to execute 'parseFromString' on 'DOMParser': The provided value '${type}' is not a valid enum value of type SupportedType.`);
      const url = pageUrl();
      if (type === "text/html") {
        const document = H.parseDocument(text, false);
        if (document < 0) throw new DOMException("The page has no memory left for the document.", "QuotaExceededError");
        started(document);
        return wrap(noted(document, { type, url }));
      }
      const id = noted(H.newDocument(false), { type, url });
      try {
        parseInto(id, lines(text), FIRST_SCOPE(), false);
      } catch (error) {
        if (!(error instanceof NotWellFormed)) throw error;
        for (const child of H.children(id)) { H.remove(child); H.release(child); }
        const root = H.createNS(PARSER_ERROR, "parsererror");
        H.insert(root, H.createText(`This page contains the following errors: ${error.message}`), -1);
        H.insert(id, root, -1);
      }
      started(id);
      return wrap(id);
    }
  }

  // ---------- namespaces ----------
  const ofElement = (id) => {
    if (H.kind(id) === 9) return H.children(id).find((child) => H.kind(child) === 1) ?? -1;
    while (id >= 0 && H.kind(id) !== 1) id = H.kind(id) === 10 || H.kind(id) === 11 ? -1 : H.parent(id);
    return id;
  };
  // The namespace that `prefix` ("" for none) stands for at a node ("locate a namespace").
  function lookupNamespace(id, prefix) {
    id = ofElement(id);
    if (id < 0) return "";
    if (prefix === "xml") return XML;
    if (prefix === "xmlns") return XMLNS;
    for (; id >= 0 && H.kind(id) === 1; id = H.parent(id)) {
      if (H.ns(id) && H.names(id)[0] === prefix) return H.ns(id);
      const attributes = H.attributes(id), name = prefix === "" ? "xmlns" : "xmlns:" + prefix;
      for (let i = 0; i < attributes.length; i += 3) if (attributes[i] === name && attributes[i + 1] === XMLNS) return attributes[i + 2];
    }
    return "";
  }
  function lookupPrefix(id, namespace) {
    for (id = ofElement(id); id >= 0 && H.kind(id) === 1; id = H.parent(id)) {
      const prefix = H.names(id)[0];
      if (prefix !== "" && H.ns(id) === namespace) return prefix;
      const attributes = H.attributes(id);
      for (let i = 0; i < attributes.length; i += 3) if (attributes[i].startsWith("xmlns:") && attributes[i + 1] === XMLNS && attributes[i + 2] === namespace) return attributes[i].slice(6);
    }
    return null;
  }

  // ---------- writing XML ----------
  const escapeText = (text) => text.replace(/[&<>]/g, (c) => c === "&" ? "&amp;" : c === "<" ? "&lt;" : "&gt;");
  const escapeValue = (text) => escapeText(text).replace(/["\t\n\r]/g, (c) => c === '"' ? "&quot;" : c === "\t" ? "&#x9;" : c === "\n" ? "&#xA;" : "&#xD;");
  const VOID = new Set(["area", "base", "basefont", "bgsound", "br", "col", "embed", "frame", "hr", "img", "input", "keygen", "link", "meta", "param", "source", "track", "wbr"]);

  // The XML serialization of a node ("produce an XML serialization"), with a list of what is
  // still to be written: trees can be deeper than the stack.
  function serializeXml(root) {
    const out = [];
    let made = 1; // "generate a prefix"
    const next = [{ id: root, namespace: "", prefixes: new Map([[XML, ["xml"]]]) }];
    const inside = (id, namespace, prefixes) => {
      const children = H.children(id);
      for (let i = children.length - 1; i >= 0; i--) next.push({ id: children[i], namespace, prefixes });
    };
    const preferred = (prefixes, namespace, prefix) => {
      const list = prefixes.get(namespace);
      return list === undefined ? null : list.includes(prefix) ? prefix : list[list.length - 1];
    };
    const element = (id, inherited, prefixes) => {
      const namespace = H.ns(id) ?? "", isHtml = namespace === XHTML;
      const [prefix, local] = H.names(id);
      const all = H.attributes(id), attributes = [];
      const declared = new Map(); // what this element declares: prefix -> namespace
      let standard = null; // the default namespace it declares
      let isCopy = false;
      const add = (key, value) => {
        if (!isCopy) { prefixes = new Map(prefixes); isCopy = true; }
        prefixes.set(value, (prefixes.get(value) ?? []).concat(key));
      };
      for (let i = 0; i < all.length; i += 3) {
        let name = all[i], its = all[i + 1];
        // (`setAttribute("xmlns", …)` gives no namespace, but is meant so.)
        if (name === "xmlns" && its === "") its = XMLNS;
        const colon = its === "" ? -1 : name.indexOf(":");
        const attribute = { namespace: its, prefix: colon < 0 ? "" : name.slice(0, colon), local: name.slice(colon + 1), value: all[i + 2] };
        attributes.push(attribute);
        if (its !== XMLNS) continue;
        if (attribute.prefix === "") { standard = attribute.value; continue; }
        if (attribute.value === XML || prefixes.get(attribute.value)?.includes(attribute.local)) continue;
        add(attribute.local, attribute.value);
        declared.set(attribute.local, attribute.value);
      }
      out.push("<");
      let name = local, isDefaultLeftOut = false, from = inherited;
      if (inherited === namespace) {
        isDefaultLeftOut = standard !== null;
        if (namespace === XML) name = "xml:" + local;
        out.push(name);
      } else {
        const candidate = prefix === "xmlns" ? "xmlns" : namespace === "" ? null : preferred(prefixes, namespace, prefix);
        if (candidate !== null) {
          name = candidate + ":" + local;
          if (standard !== null && standard !== XML) from = standard;
          out.push(name);
        } else if (prefix !== "") {
          const key = declared.has(prefix) ? "ns" + made++ : prefix;
          add(key, namespace);
          declared.set(key, namespace);
          name = key + ":" + local;
          out.push(name, " xmlns:", key, '="', escapeValue(namespace), '"');
          if (standard !== null) from = standard;
        } else {
          from = namespace;
          out.push(name);
          if (standard === null || standard !== namespace) {
            isDefaultLeftOut = true;
            out.push(' xmlns="', escapeValue(namespace), '"');
          }
        }
      }
      for (const attribute of attributes) {
        let candidate = attribute.prefix === "" ? null : attribute.prefix;
        if (attribute.namespace === XMLNS) {
          if (attribute.value === XML || (candidate === null && isDefaultLeftOut)) continue;
          if (candidate !== null && declared.get(attribute.local) !== attribute.value && prefixes.get(attribute.value)?.includes(attribute.local)) continue;
        } else if (attribute.namespace !== "") {
          candidate = preferred(prefixes, attribute.namespace, attribute.prefix);
          if (candidate === null) {
            // (As browsers do, a prefix that is free here is kept: `xlink:href` stays readable.)
            const isTaken = attribute.prefix === "" || declared.has(attribute.prefix) || [...prefixes.values()].some((list) => list.includes(attribute.prefix));
            candidate = isTaken ? "ns" + made++ : attribute.prefix;
            add(candidate, attribute.namespace);
            declared.set(candidate, attribute.namespace);
            out.push(" xmlns:", candidate, '="', escapeValue(attribute.namespace), '"');
          }
        }
        out.push(" ", candidate === null ? "" : candidate + ":", attribute.local, '="', escapeValue(attribute.value), '"');
      }
      const contents = H.contents(id), holder = contents < 0 ? id : contents;
      if (H.children(holder).length === 0 && (!isHtml || VOID.has(local))) { out.push(isHtml ? " />" : "/>"); return; }
      out.push(">");
      next.push("</" + name + ">");
      inside(holder, from, prefixes);
    };
    while (next.length > 0) {
      const at = next.pop();
      if (typeof at === "string") { out.push(at); continue; }
      const { id, namespace, prefixes } = at, kind = H.kind(id);
      if (kind === 1 && H.tag(id) !== "bmux-fragment") element(id, namespace, prefixes);
      else if (kind === 3) out.push(escapeText(H.text(id)));
      else if (kind === 4) out.push("<![CDATA[", H.text(id), "]]>");
      else if (kind === 7) out.push("<?", H.names(id)[0], " ", H.text(id), "?>");
      else if (kind === 8) out.push("<!--", H.text(id), "-->");
      else if (kind === 10) {
        const [name, publicId, systemId] = H.names(id);
        out.push("<!DOCTYPE ", name, publicId ? ` PUBLIC "${publicId}"` : systemId ? " SYSTEM" : "", systemId ? ` "${systemId}"` : "", ">");
      } else inside(id, namespace, prefixes);
    }
    return out.join("");
  }
  class XMLSerializer {
    serializeToString(node) {
      if (!(node instanceof Node)) throw new TypeError("Failed to execute 'serializeToString' on 'XMLSerializer': parameter 1 is not of type 'Node'.");
      return serializeXml(node[ID]);
    }
  }

  for (const Class of [XMLDocument, DOMImplementation, DOMParser, XMLSerializer]) {
    Object.defineProperty(Class.prototype, Symbol.toStringTag, { value: Class.name, configurable: true });
  }
  return {
    DOMImplementation, DOMParser, XMLDocument, XMLSerializer, implementationOf, createElement, createElementNS, createNode,
    lookupNamespace, lookupPrefix,
    parseHTMLUnsafe(html) {
      const document = H.parseDocument(trusted("TrustedHTML", html, "Document parseHTMLUnsafe"), true);
      if (document < 0) throw new DOMException("The page has no memory left for the document.", "QuotaExceededError");
      started(document);
      return wrap(noted(document, { type: "text/html", url: "about:blank" }));
    },
    serialize: (node) => serializeXml(node[ID]),
    serializeInside: (node) => H.children(contentsOf(node)[ID]).map(serializeXml).join(""),
    // `innerHTML` of an element of XML: a fragment, or a `SyntaxError`.
    parseInside(element, text, runs = false) {
      const fragment = element.ownerDocument.createDocumentFragment(), scope = FIRST_SCOPE();
      const chain = [];
      for (let id = element[ID]; id >= 0 && H.kind(id) === 1; id = H.parent(id)) chain.push(id);
      for (const id of chain.reverse()) {
        const attributes = H.attributes(id);
        for (let i = 0; i < attributes.length; i += 3) if (attributes[i + 1] === XMLNS) scope.set(attributes[i] === "xmlns" ? "" : attributes[i].slice(6), attributes[i + 2]);
        const [prefix] = H.names(id);
        if (H.ns(id) || prefix === "") scope.set(prefix, H.ns(id));
      }
      try {
        parseInto(fragment[ID], lines(text), scope, true);
      } catch (error) {
        if (error instanceof NotWellFormed) throw new DOMException(error.message, "SyntaxError");
        throw error;
      }
      if (!runs) started(fragment[ID]);
      return fragment;
    },
  };
})
