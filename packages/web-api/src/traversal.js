// `TreeWalker`, `NodeIterator` and `NodeFilter` (DOM section 6): compiled by prelude.js on
// first use. They go by the ids of nodes, so that only those a filter or the page sees get a
// wrapper.
(function (H, env) {
  "use strict";
  const { ID, Node, wrap, DOMException } = env;
  const ACCEPT = 1, REJECT = 2, SKIP = 3;

  function NodeFilter() { throw new TypeError("Illegal constructor"); }
  for (const [name, value] of Object.entries({
    FILTER_ACCEPT: ACCEPT, FILTER_REJECT: REJECT, FILTER_SKIP: SKIP, SHOW_ALL: 0xffffffff, SHOW_ELEMENT: 0x1,
    SHOW_ATTRIBUTE: 0x2, SHOW_TEXT: 0x4, SHOW_CDATA_SECTION: 0x8, SHOW_ENTITY_REFERENCE: 0x10, SHOW_ENTITY: 0x20,
    SHOW_PROCESSING_INSTRUCTION: 0x40, SHOW_COMMENT: 0x80, SHOW_DOCUMENT: 0x100, SHOW_DOCUMENT_TYPE: 0x200,
    SHOW_DOCUMENT_FRAGMENT: 0x400, SHOW_NOTATION: 0x800,
  })) Object.defineProperty(NodeFilter, name, { value, enumerable: true });
  delete NodeFilter.prototype.constructor;
  Object.defineProperty(NodeFilter.prototype, "constructor", { value: NodeFilter, writable: true, configurable: true });

  // The arguments of `createTreeWalker` and `createNodeIterator`.
  function checked(kind, given, root, show, filter) {
    if (given === 0 || !(root instanceof Node)) throw new TypeError(`Failed to execute 'create${kind}' on 'Document': parameter 1 is not of type 'Node'.`);
    show = show === undefined ? 0xffffffff : show >>> 0;
    if (filter === undefined) filter = null;
    if (filter !== null && typeof filter !== "object" && typeof filter !== "function") throw new TypeError(`Failed to execute 'create${kind}' on 'Document': parameter 3 is not of type 'Object'.`);
    return [root, show, filter];
  }
  // What `filter` says of a node, by its id ("to filter a node").
  function tester(root, show, filter) {
    const rootId = root[ID];
    let active = false;
    return (id) => {
      if (active) throw new DOMException("The filter is running already.", "InvalidStateError");
      const type = id === rootId ? root.nodeType : H.kind(id);
      if ((show & (1 << (type - 1))) === 0) return SKIP;
      if (filter === null) return ACCEPT;
      active = true;
      try {
        if (typeof filter === "function") return filter.call(undefined, wrap(id)) & 0xffff;
        const { acceptNode } = filter;
        if (typeof acceptNode !== "function") throw new TypeError("The filter has no method 'acceptNode'.");
        return acceptNode.call(filter, wrap(id)) & 0xffff;
      } finally { active = false; }
    };
  }

  const making = Symbol("making");
  class TreeWalker {
    #root; #rootId; #show; #filter; #test; #current;
    constructor(token, root, show, filter) {
      if (token !== making) throw new TypeError("Illegal constructor");
      this.#root = this.#current = root;
      this.#rootId = root[ID];
      this.#show = show;
      this.#filter = filter;
      this.#test = tester(root, show, filter);
    }
    get root() { return this.#root; }
    get whatToShow() { return this.#show; }
    get filter() { return this.#filter; }
    get currentNode() { return this.#current; }
    set currentNode(node) {
      if (!(node instanceof Node)) throw new TypeError("Failed to set the 'currentNode' property on 'TreeWalker': Failed to convert value to 'Node'.");
      this.#current = node;
    }
    parentNode() {
      let id = this.#current[ID];
      while (id !== this.#rootId) {
        id = H.parent(id);
        if (id < 0) break;
        if (this.#test(id) === ACCEPT) return this.#current = wrap(id);
      }
      return null;
    }
    firstChild() { return this.#child(H.first, H.next); }
    lastChild() { return this.#child(H.last, H.previous); }
    #child(first, next) {
      const start = this.#current[ID];
      let id = first(start);
      while (id >= 0) {
        const result = this.#test(id);
        if (result === ACCEPT) return this.#current = wrap(id);
        if (result === SKIP) {
          const child = first(id);
          if (child >= 0) { id = child; continue; }
        }
        for (;;) {
          const sibling = next(id);
          if (sibling >= 0) { id = sibling; break; }
          id = H.parent(id);
          if (id < 0 || id === this.#rootId || id === start) return null;
        }
      }
      return null;
    }
    nextSibling() { return this.#sibling(H.next, H.first); }
    previousSibling() { return this.#sibling(H.previous, H.last); }
    #sibling(next, first) {
      let id = this.#current[ID];
      if (id === this.#rootId) return null;
      for (;;) {
        let sibling = next(id);
        while (sibling >= 0) {
          id = sibling;
          const result = this.#test(id);
          if (result === ACCEPT) return this.#current = wrap(id);
          sibling = result === REJECT ? -1 : first(id);
          if (sibling < 0) sibling = next(id);
        }
        id = H.parent(id);
        if (id < 0 || id === this.#rootId || this.#test(id) === ACCEPT) return null;
      }
    }
    previousNode() {
      let id = this.#current[ID];
      while (id !== this.#rootId) {
        for (let sibling = H.previous(id); sibling >= 0; sibling = H.previous(id)) {
          id = sibling;
          let result = this.#test(id);
          for (let child; result !== REJECT && (child = H.last(id)) >= 0;) result = this.#test(id = child);
          if (result === ACCEPT) return this.#current = wrap(id);
        }
        if (id === this.#rootId) return null;
        id = H.parent(id);
        if (id < 0) return null;
        if (this.#test(id) === ACCEPT) return this.#current = wrap(id);
      }
      return null;
    }
    nextNode() {
      let id = this.#current[ID], result = ACCEPT;
      for (;;) {
        for (let child; result !== REJECT && (child = H.first(id)) >= 0;) {
          result = this.#test(id = child);
          if (result === ACCEPT) return this.#current = wrap(id);
        }
        let sibling = -1;
        for (let at = id; sibling < 0; at = H.parent(at)) {
          if (at < 0 || at === this.#rootId) return null;
          sibling = H.next(at);
        }
        result = this.#test(id = sibling);
        if (result === ACCEPT) return this.#current = wrap(id);
      }
    }
  }

  // The host has the place of an iterator, and moves it when nodes are removed.
  const dropped = new FinalizationRegistry((place) => H.dropIterator(place));
  const placeAt = (iterator, root) => {
    const place = H.iterator(root[ID]);
    dropped.register(iterator, place);
    return place;
  };
  class NodeIterator {
    #root; #show; #filter; #test; #place; #candidate = -1;
    constructor(token, root, show, filter) {
      if (token !== making) throw new TypeError("Illegal constructor");
      this.#root = root;
      this.#show = show;
      this.#filter = filter;
      this.#test = tester(root, show, filter);
      this.#place = placeAt(this, root);
    }
    get root() { return this.#root; }
    get whatToShow() { return this.#show; }
    get filter() { return this.#filter; }
    get referenceNode() { return wrap(H.iteratorAt(this.#place)[0]); }
    get pointerBeforeReferenceNode() { return H.iteratorAt(this.#place)[1] === 1; }
    nextNode() { return this.#go(true); }
    previousNode() { return this.#go(false); }
    #go(isNext) {
      const root = this.#root[ID];
      let [id, before] = H.iteratorAt(this.#place);
      for (;;) {
        if (isNext) {
          if (before) before = 0;
          else {
            let next = H.first(id);
            for (let at = id; next < 0; at = H.parent(at)) {
              if (at < 0 || at === root) return null;
              next = H.next(at);
            }
            id = next;
          }
        } else if (!before) before = 1;
        else {
          if (id === root) return null;
          let previous = H.previous(id);
          if (previous < 0) previous = H.parent(id);
          else for (let last; (last = H.last(previous)) >= 0;) previous = last;
          if (previous < 0) return null;
          id = previous;
        }
        if (this.#filter === null) {
          if (this.#test(id) !== ACCEPT) continue;
          H.moveIterator(this.#place, id, before);
          return wrap(id);
        }
        // The filter may remove nodes: where it is now moves with them, as the reference does.
        if (this.#candidate < 0) this.#candidate = placeAt(this, this.#root);
        H.moveIterator(this.#candidate, id, before);
        const node = wrap(id), result = this.#test(id);
        [id, before] = H.iteratorAt(this.#candidate);
        if (result !== ACCEPT) continue;
        H.moveIterator(this.#place, id, before);
        return node;
      }
    }
    detach() {}
  }

  for (const Class of [TreeWalker, NodeIterator]) {
    Object.defineProperty(Class.prototype, Symbol.toStringTag, { value: Class.name, configurable: true });
  }
  return {
    NodeFilter, TreeWalker, NodeIterator,
    createTreeWalker: (given, ...args) => new TreeWalker(making, ...checked("TreeWalker", given, ...args)),
    createNodeIterator: (given, ...args) => new NodeIterator(making, ...checked("NodeIterator", given, ...args)),
  };
})
