// `Range` and `StaticRange` (see `ranges` in the prelude). The host has the two ends of a range,
// and moves them when the tree or the text changes, as the DOM standard says.
(function (H, env) {
  "use strict";
  const { G, ID, Node, Document, DocumentFragment, DocumentType, DOMException, DOMRect, wrap, trusted, insertNode, removeNode, hasData, isXml, parseXmlInside, parseFragment, replaceData } = env;
  const XHTML = "http://www.w3.org/1999/xhtml";
  const fail = (name, message) => { throw new DOMException(message, name); };

  const length = (id) => {
    const kind = H.kind(id);
    return kind === 10 ? 0 : hasData(kind) ? H.text(id).length : H.children(id).length;
  };
  const rootOf = (id) => {
    for (let parent = H.parent(id); parent >= 0; parent = H.parent(id)) id = parent;
    return id;
  };
  // Whether `ancestor` is `id` or has it inside.
  const holds = (ancestor, id) => {
    for (; id >= 0; id = H.parent(id)) if (id === ancestor) return true;
    return false;
  };
  const childAt = (id, offset) => H.children(id)[offset] ?? -1;
  // The child of `ancestor` that is `id` or has it inside.
  const childToward = (ancestor, id) => {
    for (let parent = H.parent(id); parent !== ancestor; parent = H.parent(id)) id = parent;
    return id;
  };
  const common = (a, b) => {
    const seen = new Set();
    for (; a >= 0; a = H.parent(a)) seen.add(a);
    while (!seen.has(b)) b = H.parent(b);
    return b;
  };
  // Where a point is to another in the same tree: -1 before, 0 at, 1 after.
  const compare = (a, offsetA, b, offsetB) => {
    if (a === b) return Math.sign(offsetA - offsetB);
    const ancestor = common(a, b);
    if (ancestor === a) return H.index(childToward(a, b)) < offsetA ? 1 : -1;
    if (ancestor === b) return H.index(childToward(b, a)) < offsetB ? -1 : 1;
    return H.index(childToward(ancestor, a)) < H.index(childToward(ancestor, b)) ? -1 : 1;
  };
  const idOf = (node, what) => {
    if (!(node instanceof Node)) throw new TypeError(`Failed to execute '${what}' on 'Range': parameter 1 is not of type 'Node'.`);
    return node[ID];
  };
  const parentOf = (id) => {
    const parent = H.parent(id);
    if (parent < 0) fail("InvalidNodeTypeError", "the given Node has no parent.");
    return parent;
  };

  // "Ensure pre-insertion validity" of `node` into `parent` before `child` (or null).
  function checkInsertion(parent, node, child) {
    const wrong = (message) => fail("HierarchyRequestError", message);
    const type = node.nodeType, into = parent.nodeType;
    if (into !== 1 && into !== 9 && into !== 11) wrong("This node type does not take children.");
    for (let id = parent[ID]; id >= 0; id = H.owner(id)) if (id === node[ID]) wrong("The new child element contains the parent.");
    if (child !== null && child.parentNode !== parent) fail("NotFoundError", "The node before which the new node is to be inserted is not a child of this node.");
    if (type === 9 || (type === 11 && env.isShadowRoot(node))) wrong("This node cannot be inserted.");
    if ((type === 3 && into === 9) || (type === 10 && into !== 9)) wrong("This node cannot be inserted here.");
    if (into !== 9) return;
    const kinds = H.children(parent[ID]).map((id) => H.kind(id)), place = child === null ? kinds.length : H.index(child[ID]);
    const hasElement = kinds.includes(1), isBeforeDoctype = kinds.indexOf(10, place) >= 0;
    if (type === 10) {
      if (kinds.includes(10) || (child === null ? hasElement : kinds.lastIndexOf(1, place - 1) >= 0 && place > 0)) wrong("The document cannot have this document type here.");
      return;
    }
    const kindsInside = type === 11 ? H.children(node[ID]).map((id) => H.kind(id)) : [type];
    if (type === 11 && (kindsInside.includes(3) || kindsInside.filter((kind) => kind === 1).length > 1)) wrong("The document cannot have these children.");
    if (kindsInside.includes(1) && (hasElement || isBeforeDoctype)) wrong("The document has an element already.");
  }

  // The nodes between two points that are inside of it whole, and whose parents are not, in
  // tree order.
  function wholeNodes(start, startOffset, end, endOffset) {
    const nodes = [], ancestor = common(start, end);
    let from, to = -1;
    if (start === ancestor) from = hasData(H.kind(start)) ? -1 : childAt(start, startOffset);
    else {
      if (!hasData(H.kind(start))) for (const child of H.children(start).slice(startOffset)) nodes.push(child);
      let at = start;
      for (; H.parent(at) !== ancestor; at = H.parent(at)) for (let next = H.next(at); next >= 0; next = H.next(next)) nodes.push(next);
      from = H.next(at);
    }
    if (end === ancestor) to = hasData(H.kind(end)) ? -1 : childAt(end, endOffset);
    else to = childToward(ancestor, end);
    for (; from >= 0 && from !== to; from = H.next(from)) nodes.push(from);
    if (end !== ancestor) {
      const path = [];
      for (let at = end; at !== ancestor; at = H.parent(at)) path.push(at);
      for (let i = path.length - 1; i > 0; i--) for (let child = H.first(path[i]); child !== path[i - 1]; child = H.next(child)) nodes.push(child);
      if (!hasData(H.kind(end))) for (const child of H.children(end).slice(0, endOffset)) nodes.push(child);
    }
    return nodes;
  }
  // Where a range is once what is in it is gone.
  function placeAfter(start, startOffset, end) {
    if (holds(start, end)) return [start, startOffset];
    let at = start;
    while (!holds(H.parent(at), end)) at = H.parent(at);
    return [H.parent(at), 1 + H.index(at)];
  }
  // What is between two points in a new fragment: moved there, or copied ("extract" and "clone
  // the contents of a range"). Without calls of itself: trees can be deeper than the stack.
  function contents(start, startOffset, end, endOffset, isCopy) {
    const fragment = wrap(H.documentOf(start)).createDocumentFragment();
    const part = (id, from, to, into) => {
      const node = wrap(id), copy = node.cloneNode(false);
      copy.data = node.data.slice(from, to);
      into.appendChild(copy);
      if (!isCopy) replaceData(node, from, to - from, "");
    };
    if (start === end && startOffset === endOffset) return fragment;
    if (start === end && hasData(H.kind(start))) { part(start, startOffset, endOffset, fragment); return fragment; }
    const ancestor = common(start, end);
    // From the child of `ancestor` down to a node: those that are only in part inside.
    const down = (id) => {
      const path = [];
      for (; id !== ancestor; id = H.parent(id)) path.push(id);
      return path.reverse();
    };
    const first = down(start), last = down(end);
    // What is whole inside, below `ancestor` itself.
    const stop = last.length === 0 ? childAt(end, endOffset) : last[0], whole = [];
    for (let at = first.length === 0 ? childAt(start, startOffset) : H.next(first[0]); at >= 0 && at !== stop; at = H.next(at)) whole.push(wrap(at));
    if (whole.some((node) => node instanceof DocumentType)) fail("HierarchyRequestError", "A document type cannot be in a fragment.");
    const add = (node, into) => into.appendChild(isCopy ? node.cloneNode(true) : node);
    const siblings = (from, to) => {
      const nodes = [];
      for (; from >= 0 && from !== to; from = H.next(from)) nodes.push(wrap(from));
      return nodes;
    };
    let into = fragment;
    // (For each, what follows its copy: that is added once what is further down is there.)
    const later = [];
    first.forEach((id, i) => {
      if (hasData(H.kind(id))) { part(id, startOffset, H.text(id).length, into); return; }
      const copy = wrap(id).cloneNode(false), below = first[i + 1];
      const rest = below === undefined ? siblings(childAt(id, startOffset), -1) : siblings(H.next(below), -1);
      into.appendChild(copy);
      later.push([copy, rest]);
      into = copy;
    });
    while (later.length > 0) { const [copy, rest] = later.pop(); for (const node of rest) add(node, copy); }
    for (const node of whole) add(node, fragment);
    into = fragment;
    last.forEach((id, i) => {
      if (hasData(H.kind(id))) { part(id, 0, endOffset, into); return; }
      const copy = wrap(id).cloneNode(false), below = last[i + 1];
      into.appendChild(copy);
      for (const node of siblings(H.first(id), below === undefined ? childAt(id, endOffset) : below)) add(node, copy);
      into = copy;
    });
    return fragment;
  }

  class AbstractRange {
    constructor(token) { if (token !== making) throw new TypeError("Illegal constructor"); }
    get startContainer() { return wrap(this._at()[0]); }
    get startOffset() { return this._at()[1]; }
    get endContainer() { return wrap(this._at()[2]); }
    get endOffset() { return this._at()[3]; }
    get collapsed() { const [start, startOffset, end, endOffset] = this._at(); return start === end && startOffset === endOffset; }
  }
  const making = Symbol("making");

  const places = new WeakMap(); // Range -> its number at the host
  const dropped = new FinalizationRegistry((place) => H.dropRange(place));
  // The two ends, as ids and offsets.
  const ends = (range) => {
    const found = H.rangeAt(places.get(range));
    // (The nodes it was at are gone, with all that was around them.)
    return found.length > 0 ? found : [G.document[ID], 0, G.document[ID], 0];
  };
  // (A range keeps the trees that it was put in.)
  const kept = new WeakMap();
  const set = (range, start, startOffset, end, endOffset) => {
    H.setRange(places.get(range), start, startOffset, end, endOffset);
    kept.set(range, [wrap(start), wrap(end)]);
  };
  class Range extends AbstractRange {
    constructor(document) {
      super(making);
      const place = H.range((document instanceof Document ? document : G.document)[ID]);
      places.set(this, place);
      dropped.register(this, place);
      Object.defineProperty(this, "_at", { value: () => ends(this) });
    }
    get commonAncestorContainer() { const [start, , end] = ends(this); return wrap(common(start, end)); }
    #end(id, offset, isStart) {
      if (H.kind(id) === 10) fail("InvalidNodeTypeError", "A document type cannot be the end of a range.");
      if (offset > length(id)) fail("IndexSizeError", `The offset ${offset} is larger than the node's length (${length(id)}).`);
      let [start, startOffset, end, endOffset] = ends(this);
      const isElsewhere = rootOf(start) !== rootOf(id);
      if (isStart) {
        [start, startOffset] = [id, offset];
        if (isElsewhere || compare(start, startOffset, end, endOffset) > 0) [end, endOffset] = [id, offset];
      } else {
        [end, endOffset] = [id, offset];
        if (isElsewhere || compare(start, startOffset, end, endOffset) > 0) [start, startOffset] = [id, offset];
      }
      set(this, start, startOffset, end, endOffset);
    }
    setStart(node, offset) { this.#end(idOf(node, "setStart"), offset >>> 0, true); }
    setEnd(node, offset) { this.#end(idOf(node, "setEnd"), offset >>> 0, false); }
    setStartBefore(node) { const id = idOf(node, "setStartBefore"); this.#end(parentOf(id), H.index(id), true); }
    setStartAfter(node) { const id = idOf(node, "setStartAfter"); this.#end(parentOf(id), H.index(id) + 1, true); }
    setEndBefore(node) { const id = idOf(node, "setEndBefore"); this.#end(parentOf(id), H.index(id), false); }
    setEndAfter(node) { const id = idOf(node, "setEndAfter"); this.#end(parentOf(id), H.index(id) + 1, false); }
    collapse(toStart = false) {
      const [start, startOffset, end, endOffset] = ends(this);
      if (toStart) set(this, start, startOffset, start, startOffset);
      else set(this, end, endOffset, end, endOffset);
    }
    selectNode(node) {
      const id = idOf(node, "selectNode"), parent = parentOf(id), index = H.index(id);
      set(this, parent, index, parent, index + 1);
    }
    selectNodeContents(node) {
      const id = idOf(node, "selectNodeContents");
      if (H.kind(id) === 10) fail("InvalidNodeTypeError", "A document type has no contents.");
      set(this, id, 0, id, length(id));
    }
    compareBoundaryPoints(how, other) {
      how = Number(how) & 0xffff;
      if (!(other instanceof Range)) throw new TypeError("Failed to execute 'compareBoundaryPoints' on 'Range': parameter 2 is not of type 'Range'.");
      if (how > 3) fail("NotSupportedError", "The comparison method is not one of START_TO_START, START_TO_END, END_TO_END and END_TO_START.");
      const a = ends(this), b = ends(other);
      if (rootOf(a[0]) !== rootOf(b[0])) fail("WrongDocumentError", "The two ranges are in different trees.");
      const mine = how === 0 || how === 3 ? 0 : 2, its = how === 0 || how === 1 ? 0 : 2;
      return compare(a[mine], a[mine + 1], b[its], b[its + 1]);
    }
    comparePoint(node, offset) {
      const id = idOf(node, "comparePoint"), [start, startOffset, end, endOffset] = ends(this);
      offset >>>= 0;
      if (rootOf(id) !== rootOf(start)) fail("WrongDocumentError", "The node is in a different tree.");
      if (H.kind(id) === 10) fail("InvalidNodeTypeError", "A document type has no points.");
      if (offset > length(id)) fail("IndexSizeError", "The offset is larger than the node's length.");
      if (compare(id, offset, start, startOffset) < 0) return -1;
      return compare(id, offset, end, endOffset) > 0 ? 1 : 0;
    }
    isPointInRange(node, offset) {
      if (rootOf(idOf(node, "isPointInRange")) !== rootOf(ends(this)[0])) return false;
      return this.comparePoint(node, offset) === 0;
    }
    intersectsNode(node) {
      const id = idOf(node, "intersectsNode"), [start, startOffset, end, endOffset] = ends(this);
      if (rootOf(id) !== rootOf(start)) return false;
      const parent = H.parent(id);
      if (parent < 0) return true;
      const index = H.index(id);
      return compare(parent, index, end, endOffset) < 0 && compare(parent, index + 1, start, startOffset) > 0;
    }
    cloneRange() {
      const range = new Range();
      set(range, ...ends(this));
      return range;
    }
    deleteContents() {
      const [start, startOffset, end, endOffset] = ends(this);
      if (start === end && startOffset === endOffset) return;
      if (start === end && hasData(H.kind(start))) { replaceData(wrap(start), startOffset, endOffset - startOffset, ""); return; }
      const nodes = wholeNodes(start, startOffset, end, endOffset).map(wrap);
      const [place, offset] = placeAfter(start, startOffset, end);
      if (hasData(H.kind(start))) replaceData(wrap(start), startOffset, H.text(start).length - startOffset, "");
      for (const node of nodes) removeNode(node);
      if (hasData(H.kind(end))) replaceData(wrap(end), 0, endOffset, "");
      set(this, place, offset, place, offset);
    }
    extractContents() {
      const [start, startOffset, end, endOffset] = ends(this);
      if (start === end && startOffset === endOffset) return wrap(H.documentOf(start)).createDocumentFragment();
      const [place, offset] = start === end ? [start, startOffset] : placeAfter(start, startOffset, end);
      const fragment = contents(start, startOffset, end, endOffset, false);
      set(this, place, offset, place, offset);
      return fragment;
    }
    cloneContents() { return contents(...ends(this), true); }
    insertNode(node) {
      idOf(node, "insertNode");
      const [start, startOffset, end, endOffset] = ends(this), kind = H.kind(start), at = wrap(start);
      const isText = kind === 3 || kind === 4;
      if (kind === 7 || kind === 8 || (isText && H.parent(start) < 0) || at === node) fail("HierarchyRequestError", "The range starts in a node that takes no children.");
      let before = isText ? at : wrap(childAt(start, startOffset));
      const parent = before === null ? at : before.parentNode;
      checkInsertion(parent, node, before);
      if (isText) before = at.splitText(startOffset);
      if (node === before) before = before.nextSibling;
      if (node.parentNode !== null) removeNode(node);
      let offset = before === null ? H.children(parent[ID]).length : H.index(before[ID]);
      offset += node instanceof DocumentFragment ? H.children(node[ID]).length : 1;
      insertNode(parent, node, before);
      if (start === end && startOffset === endOffset) {
        const now = ends(this);
        set(this, now[0], now[1], parent[ID], offset);
      }
    }
    surroundContents(parent) {
      idOf(parent, "surroundContents");
      const [start, , end] = ends(this), ancestor = common(start, end);
      const isCut = (id) => {
        while (id !== ancestor) { if (H.kind(id) !== 3 && H.kind(id) !== 4) return true; id = H.parent(id); }
        return false;
      };
      if (isCut(start) || isCut(end)) fail("InvalidStateError", "The range has parts of nodes that are no text.");
      if (parent instanceof Document || parent instanceof DocumentType || parent instanceof DocumentFragment) fail("InvalidNodeTypeError", "This node cannot surround others.");
      const fragment = this.extractContents();
      while (H.first(parent[ID]) >= 0) removeNode(parent.firstChild);
      this.insertNode(parent);
      checkInsertion(parent, fragment, null);
      parent.appendChild(fragment);
      this.selectNode(parent);
    }
    createContextualFragment(html) {
      if (arguments.length === 0) throw new TypeError("Failed to execute 'createContextualFragment' on 'Range': 1 argument required, but only 0 present.");
      html = trusted("TrustedHTML", html, "Range createContextualFragment");
      let id = ends(this)[0];
      const document = wrap(H.documentOf(id));
      if (hasData(H.kind(id))) id = H.parent(id);
      if (id < 0 || H.kind(id) !== 1 || H.tag(id) === "bmux-fragment") id = -1;
      if (isXml(document[ID])) return parseXmlInside(id < 0 ? document.createElementNS(XHTML, "body") : wrap(id), html);
      const isRoot = id >= 0 && H.tag(id) === "html" && H.ns(id) === XHTML;
      // (Its scripts run once they are in the document.)
      return parseFragment(id < 0 || isRoot ? document.createElement("body") : wrap(id), html, true);
    }
    detach() {}
    toString() {
      const [start, startOffset, end, endOffset] = ends(this), isText = (id) => H.kind(id) === 3 || H.kind(id) === 4;
      if (start === end && isText(start)) return H.text(start).slice(startOffset, endOffset);
      const out = [];
      if (isText(start)) out.push(H.text(start).slice(startOffset));
      for (const id of wholeNodes(start, startOffset, end, endOffset)) {
        if (isText(id)) { out.push(H.text(id)); continue; }
        const next = H.children(id).reverse();
        while (next.length > 0) {
          const at = next.pop();
          if (isText(at)) out.push(H.text(at));
          else for (const child of H.children(at).reverse()) next.push(child);
        }
      }
      if (isText(end)) out.push(H.text(end).slice(0, endOffset));
      return out.join("");
    }
    getBoundingClientRect() { return new DOMRect(); }
    getClientRects() { return []; }
  }
  for (const [name, value] of Object.entries({ START_TO_START: 0, START_TO_END: 1, END_TO_END: 2, END_TO_START: 3 })) {
    for (const target of [Range, Range.prototype]) Object.defineProperty(target, name, { value, enumerable: true });
  }

  class StaticRange extends AbstractRange {
    constructor(init) {
      super(making);
      if (init === null || typeof init !== "object") throw new TypeError("Failed to construct 'StaticRange': 1 argument required.");
      const { startContainer: start, startOffset, endContainer: end, endOffset } = init;
      for (const [node, offset] of [[start, startOffset], [end, endOffset]]) {
        if (!(node instanceof Node) || offset === undefined) throw new TypeError("Failed to construct 'StaticRange': a node and an offset are required for each end.");
        if (node instanceof DocumentType) fail("InvalidNodeTypeError", "A document type cannot be the end of a range.");
      }
      const at = [start[ID], startOffset >>> 0, end[ID], endOffset >>> 0];
      // (It keeps its nodes.)
      Object.defineProperty(this, "_at", { value: () => (start, end, at) });
    }
  }
  for (const Class of [AbstractRange, Range, StaticRange]) {
    Object.defineProperty(Class.prototype, Symbol.toStringTag, { value: Class.name, configurable: true });
  }
  return { AbstractRange, Range, StaticRange };
})
