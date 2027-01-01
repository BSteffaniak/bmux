// Popovers and dialogs for scripts (HTML sections 4.11.4 and 6.12): compiled by prelude.js on
// first use. What is shown over the page, and in what order, the document keeps (`H.*`); what
// the user does to them, the document does itself.
(function (H, env) {
  "use strict";
  const { G, ID, Element, Event, DOMException, wrap, fire, later, focusElement, focused } = env;

  class ToggleEvent extends Event {
    constructor(type, init) {
      super(type, init);
      init = init || {};
      Object.defineProperties(this, {
        oldState: { value: init.oldState === undefined ? "" : String(init.oldState), enumerable: true },
        newState: { value: init.newState === undefined ? "" : String(init.newState), enumerable: true },
        source: { value: init.source || null, enumerable: true },
      });
    }
  }
  class CommandEvent extends Event {
    constructor(type, init) {
      super(type, init);
      init = init || {};
      Object.defineProperties(this, {
        command: { value: init.command === undefined ? "" : String(init.command), enumerable: true },
        source: { value: init.source || null, enumerable: true },
      });
    }
  }
  const state = (open) => open ? "open" : "closed";
  const wrong = (message, name) => new DOMException(message, name);
  const change = (type, open, source) => new ToggleEvent(type, {
    oldState: state(!open), newState: state(open), source, cancelable: open && type === "beforetoggle",
  });

  // `toggle` comes once for all that happened before it does.
  const waiting = new WeakMap(); // element -> { from, to }
  function tellToggle(el, open, source) {
    const earlier = waiting.get(el);
    if (earlier) { earlier.to = open; return; }
    const entry = { from: !open, to: open };
    waiting.set(el, entry);
    later(() => {
      if (waiting.get(el) !== entry) return;
      waiting.delete(el);
      fire(el, new ToggleEvent("toggle", { oldState: state(entry.from), newState: state(entry.to), source }));
    }, 0);
  }

  // The document tells of a later change itself: what waits is out of date.
  const forgetToggle = (el) => { waiting.delete(el); };

  const has = (el, node) => { for (let at = node; at; at = at.parentNode || at.host) if (at === el) return true; return false; };
  const shown = (el) => H.topLayerKind(el[ID]);

  function open(el, kind, source) {
    const before = focused();
    H.enterTopLayer(el[ID], kind, source ? source[ID] : -1, before ? before[ID] : -1);
  }
  // The focus goes to what in `el` asks for it.
  function focusIn(el, otherwise) {
    const inside = H.topLayerFocus(el[ID]);
    if (inside >= 0) focusElement(wrap(inside));
    else if (otherwise) focusElement(el);
  }
  function closeOthers(el, source) {
    for (const id of H.popoversToClose(el[ID], source ? source[ID] : -1)) hide(wrap(id), false);
  }

  // What `el` may show as now. Throws when it is no popover, or cannot show.
  function popoverOf(el) {
    const kind = H.popoverKind(el[ID]);
    if (!kind) throw wrong("Not supported on elements that do not have a valid value for the 'popover' attribute.", "NotSupportedError");
    if (!H.connected(el[ID])) throw wrong("Invalid on disconnected popover elements.", "InvalidStateError");
    if (shown(el) === "modal") throw wrong("The dialog is already open as modal.", "InvalidStateError");
    return kind;
  }
  function show(el, source) {
    popoverOf(el);
    if (shown(el) || !fire(el, change("beforetoggle", true, source))) return;
    const kind = popoverOf(el);
    if (shown(el)) return;
    if (kind !== "manual") closeOthers(el, source);
    open(el, kind, source);
    focusIn(el, false);
    tellToggle(el, true, source);
  }
  function hide(el, refocus) {
    const kind = shown(el);
    if (!kind || kind === "modal") return;
    for (const id of H.popoversOver(el[ID])) hide(wrap(id), false);
    fire(el, change("beforetoggle", false, null));
    const before = H.leaveTopLayer(el[ID]);
    if (before >= 0 && refocus && has(el, focused())) focusElement(wrap(before));
    tellToggle(el, false, null);
  }
  function toggle(el, options) {
    const force = options !== null && typeof options === "object" ? options.force : options;
    const source = options !== null && typeof options === "object" ? options.source : undefined;
    popoverOf(el);
    if (shown(el) && (force === undefined || !force)) hide(el, true);
    else if (!shown(el) && (force === undefined || force)) show(el, source || null);
    return !!shown(el);
  }

  // ---------- dialogs ----------
  const focusedBefore = new WeakMap(); // a dialog shown without being modal -> what had the focus
  function showDialog(el, modal) {
    if (el.open) {
      if (modal === (shown(el) === "modal")) return;
      throw wrong(modal ? "The element already has an 'open' attribute, and therefore cannot be opened modally." : "The dialog is already open as modal, and therefore cannot be opened as non-modal.", "InvalidStateError");
    }
    if (modal && !H.connected(el[ID])) throw wrong("The element is not in a Document.", "InvalidStateError");
    if (modal && shown(el)) throw wrong("The dialog is already open as a popover.", "InvalidStateError");
    if (!fire(el, change("beforetoggle", true, null)) || el.open || (modal && !H.connected(el[ID]))) return;
    el.setAttribute("open", "");
    closeOthers(el, null);
    if (modal) open(el, "modal", null);
    else focusedBefore.set(el, focused());
    focusIn(el, true);
    tellToggle(el, true, null);
  }
  function close(el, value) {
    if (!el.open) return;
    fire(el, change("beforetoggle", false, null));
    if (!el.open) return;
    el.removeAttribute("open");
    const left = H.leaveTopLayer(el[ID]);
    if (value !== undefined) H.setDialogValue(el[ID], String(value));
    const before = left >= 0 ? wrap(left) : left === -1 || !has(el, focused()) ? null : focusedBefore.get(el) || null;
    focusedBefore.delete(el);
    if (before && before.isConnected) focusElement(before);
    tellToggle(el, false, null);
    later(() => fire(el, new Event("close")), 0);
  }
  function requestClose(el, value) {
    if (el.open && fire(el, new Event("cancel", { cancelable: true }))) close(el, value);
  }

  // `popoverTargetElement` and `commandForElement`: the element the attribute names.
  function target(el, attribute) {
    const id = el.getAttribute(attribute);
    return id ? el.getRootNode().getElementById(id) : null;
  }
  function setTarget(el, attribute, to) {
    if (to === null || to === undefined) { el.removeAttribute(attribute); return; }
    if (!(to instanceof Element)) throw new TypeError("Failed to convert value to 'Element'.");
    el.setAttribute(attribute, to.id);
  }

  return { ToggleEvent, CommandEvent, tellToggle, forgetToggle, show, hide, toggle, showDialog, close, requestClose, target, setTarget };
})
